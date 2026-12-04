// Copyright (c) vladkens | MIT License | https://github.com/vladkens/wavo-app

//! macOS 14.4+: a Core Audio process tap of every app but Wavo, in a private aggregate device of
//! its own, which an IOProc of Wavo's reads. Not cpal's loopback: it follows one output device and
//! records Wavo too.
//!
//! Checked in a macOS 27.2 VM: an aggregate of the tap alone runs at the tap's rate with no output
//! as its clock, and the global tap follows a new default output by itself, so a switch is no
//! seam. Nothing calls back until something plays; from then on a callback comes every 512
//! frames, zeros too, and a cycle Core Audio drops (a busy VM dropped 21 in 35 s) is a jump of
//! the input's sample time, silence in the track. Started before the person answered macOS's
//! prompt, the aggregate shows the prompt itself, its start waits 30 s and its stop waits for the
//! answer: the tap opens only once allowed, which the [Tee](crate::audio::Tee)'s retries find.

use std::ffi::{CStr, c_void};
use std::mem::MaybeUninit;
use std::ptr::{self, NonNull};
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{Arc, Weak};
use std::thread;
use std::time::Duration;

use anyhow::{Context, Result, bail};
use nimbo::permissions::{self, Access};
use nimbo::t;
use objc2::rc::Retained;
use objc2::runtime::AnyObject;
use objc2::{AllocAnyThread, available};
use objc2_core_audio::{
  AudioDeviceCreateIOProcID, AudioDeviceDestroyIOProcID, AudioDeviceIOProcID, AudioDeviceStart,
  AudioDeviceStop, AudioHardwareCreateAggregateDevice, AudioHardwareCreateProcessTap,
  AudioHardwareDestroyAggregateDevice, AudioHardwareDestroyProcessTap, AudioObjectGetPropertyData,
  AudioObjectID, AudioObjectPropertyAddress, AudioObjectPropertySelector, CATapDescription,
  CATapMuteBehavior, kAudioAggregateDeviceIsPrivateKey, kAudioAggregateDeviceNameKey,
  kAudioAggregateDeviceTapAutoStartKey, kAudioAggregateDeviceTapListKey,
  kAudioAggregateDeviceUIDKey, kAudioDevicePropertyDeviceIsAlive,
  kAudioDevicePropertyNominalSampleRate, kAudioHardwarePropertyTranslatePIDToProcessObject,
  kAudioObjectPropertyElementMain, kAudioObjectPropertyScopeGlobal, kAudioObjectSystemObject,
  kAudioSubTapDriftCompensationKey, kAudioSubTapUIDKey, kAudioTapPropertyFormat,
  kAudioTapPropertyUID,
};
use objc2_core_audio_types::{
  AudioBufferList, AudioStreamBasicDescription, AudioTimeStamp, AudioTimeStampFlags,
};
use objc2_core_foundation::{CFDictionary, CFRetained, CFString};
use objc2_foundation::{NSArray, NSDictionary, NSNumber, NSString, NSUUID, ns_string};
use tracing::info;

use crate::audio::{Capture, Feeder, FirstSound, Outlet};

/// How often the tap's format and the aggregate are checked.
const CHECK: Duration = Duration::from_secs(2);
/// A jump of the input's sample time up to this is frames Core Audio dropped; a longer one is
/// left to the track, which fills a gap by the clock.
const MAX_SKIP: Duration = Duration::from_secs(1);

pub(super) fn open(seconds: usize, first: Arc<FirstSound>) -> Result<(Capture, Outlet)> {
  if !available!(macos = 14.4) {
    bail!("{}", t!("system audio needs macOS 14.4"));
  }

  match permissions::system_audio() {
    Access::Granted => {}
    Access::Denied => bail!("{}", t!("Wavo isn't allowed to record it")),
    Access::Restricted => bail!("{}", t!("a policy on this Mac doesn't allow it")),
    _ => bail!("{}", t!("Wavo isn't allowed to record it yet")),
  }

  let tap = Tap::new()?;
  let aggregate = Aggregate::new(&tap)?;
  let format: AudioStreamBasicDescription = property(tap.0, kAudioTapPropertyFormat)?;
  let rate: f64 = property(aggregate.0, kAudioDevicePropertyNominalSampleRate)?;
  let opened = (rate as u32, format.mChannelsPerFrame as usize);
  let (ids, device) = ((tap.0, aggregate.0), t!("All apps but Wavo").to_string());
  let max_skip = rate * MAX_SKIP.as_secs_f64();
  let (capture, outlet) = Capture::fed(device, opened, seconds, first, |feeder| {
    Stream::start(tap, aggregate, Io { feeder, next: None, max_skip })
  })?;

  info!("system audio: a tap of all apps but Wavo at {} Hz, {} channels", opened.0, opened.1);
  let moved = capture.moved();
  let watcher = thread::Builder::new().name("system-audio".into());
  watcher.spawn(move || watch(ids, opened, &moved))?;
  Ok((capture, outlet))
}

/// Until the capture is gone, tells it when the aggregate is gone (coreaudiod restarted) or its
/// rate or the tap's channels changed (a headset's call mode): the tap opens again.
fn watch(
  (tap, aggregate): (AudioObjectID, AudioObjectID),
  opened: (u32, usize),
  moved: &Weak<AtomicBool>,
) {
  loop {
    thread::sleep(CHECK);
    let Some(flag) = moved.upgrade() else { return };
    let alive = property::<u32>(aggregate, kAudioDevicePropertyDeviceIsAlive).is_ok_and(|a| a != 0);
    let rate = property::<f64>(aggregate, kAudioDevicePropertyNominalSampleRate);
    let format = property::<AudioStreamBasicDescription>(tap, kAudioTapPropertyFormat);
    let now = rate.ok().zip(format.ok()).map(|(r, f)| (r as u32, f.mChannelsPerFrame as usize));
    if !alive || now != Some(opened) {
      info!("system audio: the tap is {now:?} now, was {opened:?} (alive: {alive})");
      flag.store(true, Ordering::Release);
      return;
    }
  }
}

/// A private mono tap of every process but Wavo's, unmuted; destroyed when dropped.
struct Tap(AudioObjectID);

impl Tap {
  fn new() -> Result<Self> {
    let pid = std::process::id() as i32;
    let me: AudioObjectID = qualified(kAudioHardwarePropertyTranslatePIDToProcessObject, &pid)?;
    // Wavo is not among Core Audio's processes before its first sound: nothing to leave out.
    let me: Vec<_> = (me != 0).then(|| NSNumber::new_u32(me)).into_iter().collect();
    let exclude = NSArray::from_retained_slice(&me);
    // SAFETY: an array of process objects, as the initializer takes.
    let description = unsafe {
      CATapDescription::initMonoGlobalTapButExcludeProcesses(CATapDescription::alloc(), &exclude)
    };
    // SAFETY: plain setters of a description not used elsewhere.
    unsafe {
      description.setName(ns_string!("Wavo"));
      description.setPrivate(true);
      description.setMuteBehavior(CATapMuteBehavior::Unmuted);
    }

    let mut id = 0;
    // SAFETY: a description and a place for the tap's id.
    check(unsafe { AudioHardwareCreateProcessTap(Some(&description), &mut id) }, "the tap")?;
    Ok(Self(id))
  }

  fn uid(&self) -> Result<String> {
    let uid: *const CFString = property(self.0, kAudioTapPropertyUID)?;
    let uid = NonNull::new(uid.cast_mut()).context("the tap has no UID")?;
    // SAFETY: Core Audio gives the string retained, the caller to release it.
    Ok(unsafe { CFRetained::from_raw(uid) }.to_string())
  }
}

impl Drop for Tap {
  fn drop(&mut self) {
    // SAFETY: the tap made in `new`.
    unsafe { AudioHardwareDestroyProcessTap(self.0) };
  }
}

/// A private aggregate device of the tap alone, which starts the tap with it; destroyed when
/// dropped. A leaked one would stay until coreaudiod restarts.
struct Aggregate(AudioObjectID);

impl Aggregate {
  fn new(tap: &Tap) -> Result<Self> {
    let tap_keys = [key(kAudioSubTapUIDKey), key(kAudioSubTapDriftCompensationKey)];
    let tap_values: [&AnyObject; 2] = [&NSString::from_str(&tap.uid()?), &NSNumber::new_bool(true)];
    let tap_entry = NSDictionary::from_slices(&tap_keys.each_ref().map(|k| &**k), &tap_values);
    let taps = NSArray::from_retained_slice(&[tap_entry]);
    let (name, uid, yes) =
      (ns_string!("Wavo"), NSUUID::new().UUIDString(), NSNumber::new_bool(true));
    let keys = [
      kAudioAggregateDeviceNameKey,
      kAudioAggregateDeviceUIDKey,
      kAudioAggregateDeviceIsPrivateKey,
      kAudioAggregateDeviceTapAutoStartKey,
      kAudioAggregateDeviceTapListKey,
    ]
    .map(key);
    let values: [&AnyObject; 5] = [name, &uid, &yes, &yes, &taps];
    let description: Retained<NSDictionary<NSString, AnyObject>> =
      NSDictionary::from_slices(&keys.each_ref().map(|k| &**k), &values);
    // SAFETY: NSDictionary is toll-free bridged to CFDictionary.
    let description = unsafe { &*Retained::as_ptr(&description).cast::<CFDictionary>() };
    let mut id = 0;
    // SAFETY: the description and a place for the device's id.
    let made = unsafe { AudioHardwareCreateAggregateDevice(description, NonNull::from(&mut id)) };
    check(made, "the aggregate device")?;
    Ok(Self(id))
  }
}

impl Drop for Aggregate {
  fn drop(&mut self) {
    // SAFETY: the device made in `new`.
    unsafe { AudioHardwareDestroyAggregateDevice(self.0) };
  }
}

/// What the IOProc keeps: where the samples go, and the input's sample time it expects next.
struct Io {
  feeder: Feeder,
  next: Option<f64>,
  /// [MAX_SKIP] in frames.
  max_skip: f64,
}

/// The IOProc running on the aggregate; when dropped it stops and goes first, then the
/// aggregate, then the tap (the fields' order).
struct Stream {
  proc_id: AudioDeviceIOProcID,
  /// The IOProc's alone while it runs; freed after it.
  io: NonNull<Io>,
  aggregate: Aggregate,
  _tap: Tap,
}

// SAFETY: the Io is Send (its Feeder is), and only the IOProc touches it until the stream frees it.
unsafe impl Send for Stream {}

impl Stream {
  fn start(tap: Tap, aggregate: Aggregate, io: Io) -> Result<Self> {
    let io = NonNull::from(Box::leak(Box::new(io)));
    let mut stream = Stream { proc_id: None, io, aggregate, _tap: tap };
    let (device, data) = (stream.aggregate.0, stream.io.as_ptr().cast());
    let id = NonNull::from(&mut stream.proc_id);
    // SAFETY: the IOProc's data is the Io, which outlives it (Drop).
    check(unsafe { AudioDeviceCreateIOProcID(device, Some(io_proc), data, id) }, "the IOProc")?;
    // SAFETY: the IOProc made above, on its device.
    check(unsafe { AudioDeviceStart(device, stream.proc_id) }, "the start")?;
    Ok(stream)
  }
}

impl Drop for Stream {
  fn drop(&mut self) {
    if self.proc_id.is_some() {
      // SAFETY: the IOProc made in `start`; once stopped and destroyed it is never called again.
      unsafe {
        AudioDeviceStop(self.aggregate.0, self.proc_id);
        AudioDeviceDestroyIOProcID(self.aggregate.0, self.proc_id);
      }
    }

    // SAFETY: made by `Box::leak` in `start`, and the IOProc that used it is gone.
    drop(unsafe { Box::from_raw(self.io.as_ptr()) });
  }
}

/// The tap's samples into the capture, on Core Audio's I/O thread: no locks, no allocation. The
/// tap is the aggregate's one input stream: one buffer, its channels interleaved. Frames the
/// input's sample time skipped go before them as silence.
unsafe extern "C-unwind" fn io_proc(
  _: AudioObjectID,
  _: NonNull<AudioTimeStamp>,
  input: NonNull<AudioBufferList>,
  time: NonNull<AudioTimeStamp>,
  _: NonNull<AudioBufferList>,
  _: NonNull<AudioTimeStamp>,
  data: *mut c_void,
) -> i32 {
  // SAFETY: `data` is the stream's Io, used by this IOProc alone; the list and the time are Core
  // Audio's for this call.
  let (io, list, time) = unsafe { (&mut *data.cast::<Io>(), input.as_ref(), time.as_ref()) };
  if list.mNumberBuffers == 0 {
    return 0;
  }

  let buffer = list.mBuffers[0];
  if buffer.mData.is_null() {
    return 0;
  }

  let len = buffer.mDataByteSize as usize / size_of::<f32>();
  let frames = len / buffer.mNumberChannels.max(1) as usize;
  if time.mFlags.contains(AudioTimeStampFlags::SampleTimeValid) {
    let skipped = io.next.map_or(0.0, |next| time.mSampleTime - next);
    if (1.0..=io.max_skip).contains(&skipped) {
      io.feeder.skipped(skipped.round() as u64);
    }

    io.next = Some(time.mSampleTime + frames as f64);
  }

  // SAFETY: the buffer holds that many 32-bit floats, the tap's format.
  io.feeder.put(unsafe { std::slice::from_raw_parts(buffer.mData.cast::<f32>(), len) });
  0
}

fn key(key: &CStr) -> Retained<NSString> {
  NSString::from_str(&key.to_string_lossy())
}

fn check(status: i32, what: &str) -> Result<()> {
  if status != 0 {
    bail!("{what}: {}", os_status(status));
  }

  Ok(())
}

/// An OSStatus as Core Audio's four letters ('!obj') where it is one, else its number.
fn os_status(status: i32) -> String {
  let bytes = status.to_be_bytes();
  match bytes.iter().all(|b| b.is_ascii_graphic()) {
    true => format!("'{}'", String::from_utf8_lossy(&bytes)),
    false => status.to_string(),
  }
}

/// A global property of the object: its value, as long as the type is.
fn property<T: Copy>(object: AudioObjectID, selector: AudioObjectPropertySelector) -> Result<T> {
  read(object, selector, None)
}

/// A property of the system object with a qualifier, such as a process's object by its pid.
fn qualified<T: Copy>(selector: AudioObjectPropertySelector, qualifier: &i32) -> Result<T> {
  read(kAudioObjectSystemObject as AudioObjectID, selector, Some(qualifier))
}

fn read<T: Copy>(
  object: AudioObjectID,
  selector: AudioObjectPropertySelector,
  qualifier: Option<&i32>,
) -> Result<T> {
  let address = AudioObjectPropertyAddress {
    mSelector: selector,
    mScope: kAudioObjectPropertyScopeGlobal,
    mElement: kAudioObjectPropertyElementMain,
  };
  let (qualifier_size, qualifier) = match qualifier {
    Some(q) => (size_of::<i32>() as u32, ptr::from_ref(q).cast()),
    None => (0, ptr::null()),
  };
  let mut value = MaybeUninit::<T>::uninit();
  let mut size = size_of::<T>() as u32;
  // SAFETY: the address, a qualifier of the size told, and room for a T.
  let status = unsafe {
    AudioObjectGetPropertyData(
      object,
      NonNull::from(&address),
      qualifier_size,
      qualifier,
      NonNull::from(&mut size),
      NonNull::from(&mut value).cast(),
    )
  };
  check(status, &format!("property {}", os_status(selector as i32)))?;
  if size as usize != size_of::<T>() {
    bail!("property {}: {size} bytes", os_status(selector as i32));
  }

  // SAFETY: Core Audio wrote a whole T, the plain data its property is.
  Ok(unsafe { value.assume_init() })
}
