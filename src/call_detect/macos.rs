// Copyright (c) vladkens | MIT License | https://github.com/vladkens/wavo-app

//! macOS: Core Audio's process objects, each with its pid, bundle id and whether it records and
//! plays, read with no permission and no microphone opened. A listener on a process's own
//! properties doesn't fire on macOS 26–27, so each input's "running somewhere" wakes the reader,
//! which then reads the list every [POLL] while an input runs and [END] after, or while a call is
//! on: its app may play with the microphone let go, muted. Nothing is read while no app records and
//! no call is on.

use std::ffi::{OsString, c_void};
use std::os::unix::ffi::OsStringExt;
use std::path::{Path, PathBuf};
use std::ptr::{self, NonNull};
use std::thread;
use std::time::Instant;

use anyhow::{Result, bail};
use crossbeam_channel::{Receiver, Sender, bounded};
use objc2::available;
use objc2_core_audio::{
  AudioObjectAddPropertyListener, AudioObjectGetPropertyData, AudioObjectGetPropertyDataSize,
  AudioObjectID, AudioObjectPropertyAddress, AudioObjectPropertyScope, AudioObjectPropertySelector,
  AudioObjectRemovePropertyListener, kAudioDevicePropertyDeviceIsRunningSomewhere,
  kAudioDevicePropertyStreams, kAudioHardwarePropertyDevices,
  kAudioHardwarePropertyProcessObjectList, kAudioObjectPropertyElementMain,
  kAudioObjectPropertyScopeGlobal, kAudioObjectPropertyScopeInput, kAudioObjectSystemObject,
  kAudioProcessPropertyBundleID, kAudioProcessPropertyIsRunningInput,
  kAudioProcessPropertyIsRunningOutput, kAudioProcessPropertyPID,
};
use objc2_core_foundation::{CFRetained, CFString};
use tracing::warn;

use super::{END, POLL, Sample, by_app, outermost_app};
use crate::system_audio::macos::{check, property};
use crate::{DEV, RELEASE};

const SYSTEM: AudioObjectID = kAudioObjectSystemObject as AudioObjectID;
const RUNNING: AudioObjectPropertySelector = kAudioDevicePropertyDeviceIsRunningSomewhere;

/// On a thread of its own for the app's life: `send` gets the apps that record or play, at each
/// look, and tells whether a call is on.
pub fn watch(send: impl Fn(Instant, Vec<Sample>) -> bool + Send + 'static) -> Result<()> {
  // The process objects and their properties came with the 14.2 SDK, as the process tap.
  if !available!(macos = 14.2) {
    bail!("needs macOS 14.2");
  }

  let (wake, woken) = bounded(1);
  thread::Builder::new().name("calls".into()).spawn(move || run(&send, wake, &woken))?;
  Ok(())
}

fn run(send: &impl Fn(Instant, Vec<Sample>) -> bool, wake: Sender<()>, woken: &Receiver<()>) {
  // The listeners' data for the app's life.
  let wake: *mut c_void = Box::into_raw(Box::new(wake)).cast();
  listen(SYSTEM, kAudioHardwarePropertyDevices, wake, true);
  let (mut devices, mut ran, mut call) = (Vec::new(), None, false);
  loop {
    // An app may record from any input, not only the default one.
    let now_devices = inputs();
    for &d in devices.iter().filter(|d| !now_devices.contains(d)) {
      listen(d, RUNNING, wake, false);
    }

    for &d in now_devices.iter().filter(|d| !devices.contains(d)) {
      listen(d, RUNNING, wake, true);
    }

    devices = now_devices;
    let now = Instant::now();
    if devices.iter().any(|&d| property::<u32>(d, RUNNING).is_ok_and(|r| r != 0)) {
      ran = Some(now);
    }

    if call || ran.is_some_and(|t| now.duration_since(t) <= END + POLL) {
      call = send(now, processes());
      thread::sleep(POLL);
      while woken.try_recv().is_ok() {}
    } else {
      let _ = woken.recv();
    }
  }
}

/// Adds or removes the listener that wakes the reader; a device gone has none to remove.
fn listen(
  object: AudioObjectID,
  selector: AudioObjectPropertySelector,
  wake: *mut c_void,
  on: bool,
) {
  let address = address(selector, kAudioObjectPropertyScopeGlobal);
  // SAFETY: the address, and the listener with its channel, which lives as long as the app.
  let status = unsafe {
    match on {
      true => AudioObjectAddPropertyListener(object, NonNull::from(&address), Some(woke), wake),
      false => AudioObjectRemovePropertyListener(object, NonNull::from(&address), Some(woke), wake),
    }
  };
  if let Err(e) = check(status, "the listener")
    && on
  {
    warn!("calls: {e}");
  }
}

/// On Core Audio's thread: the reader looks again, a burst of calls once.
unsafe extern "C-unwind" fn woke(
  _: AudioObjectID,
  _: u32,
  _: NonNull<AudioObjectPropertyAddress>,
  data: *mut c_void,
) -> i32 {
  // SAFETY: the run's channel, never freed.
  let wake = unsafe { &*data.cast::<Sender<()>>() };
  let _ = wake.try_send(());
  0
}

/// The apps that record or play now, but Wavo (this process, Wavo and Wavo Dev): each helper's
/// sound is its outermost `.app`'s.
fn processes() -> Vec<Sample> {
  let ids =
    match list(SYSTEM, kAudioHardwarePropertyProcessObjectList, kAudioObjectPropertyScopeGlobal) {
      Ok(ids) => ids,
      Err(e) => {
        warn!("calls: the processes: {e}");
        return Vec::new();
      }
    };

  let me = std::process::id() as i32;
  let mut apps: Vec<Sample> = Vec::new();
  for id in ids {
    let running = |selector| property::<u32>(id, selector).is_ok_and(|r| r != 0);
    let input = running(kAudioProcessPropertyIsRunningInput);
    let output = running(kAudioProcessPropertyIsRunningOutput);
    if !(input || output) {
      continue;
    }

    let Ok(pid) = property::<i32>(id, kAudioProcessPropertyPID) else { continue };
    let bundle = bundle_id(id);
    if pid == me || [RELEASE.id(), DEV.id()].contains(&bundle.as_str()) {
      continue;
    }

    let exe = exe(pid);
    if exe.as_deref().is_some_and(settings_pane) {
      continue;
    }

    let app = exe.and_then(|p| outermost_app(&p)).map(|p| p.display().to_string());
    let app = app.unwrap_or(if bundle.is_empty() { format!("pid {pid}") } else { bundle });
    apps.push(Sample { app, input, output });
  }

  by_app(apps)
}

/// A page of System Settings: Sound's input level meter records, its alert sounds play.
fn settings_pane(exe: &Path) -> bool {
  exe.starts_with("/System/Library/ExtensionKit/Extensions")
}

/// The devices with an input stream: microphones, virtual and aggregate inputs.
fn inputs() -> Vec<AudioObjectID> {
  let devices = list(SYSTEM, kAudioHardwarePropertyDevices, kAudioObjectPropertyScopeGlobal);
  let devices = devices.inspect_err(|e| warn!("calls: the devices: {e}")).unwrap_or_default();
  let input = |d: &AudioObjectID| {
    list(*d, kAudioDevicePropertyStreams, kAudioObjectPropertyScopeInput)
      .is_ok_and(|s| !s.is_empty())
  };
  devices.into_iter().filter(input).collect()
}

/// A property that is a list of objects in that scope: processes, devices, streams.
fn list(
  object: AudioObjectID,
  selector: AudioObjectPropertySelector,
  scope: AudioObjectPropertyScope,
) -> Result<Vec<AudioObjectID>> {
  let address = address(selector, scope);
  let mut size = 0;
  // SAFETY: the address and a place for the size.
  let status = unsafe {
    AudioObjectGetPropertyDataSize(
      object,
      NonNull::from(&address),
      0,
      ptr::null(),
      NonNull::from(&mut size),
    )
  };
  check(status, "the size")?;
  let mut ids = vec![0 as AudioObjectID; size as usize / size_of::<AudioObjectID>()];
  let mut size = (ids.len() * size_of::<AudioObjectID>()) as u32;
  let data = NonNull::from(ids.as_mut_slice()).cast();
  // SAFETY: room for `size` bytes of ids.
  let status = unsafe {
    AudioObjectGetPropertyData(
      object,
      NonNull::from(&address),
      0,
      ptr::null(),
      NonNull::from(&mut size),
      data,
    )
  };
  check(status, "the list")?;
  ids.truncate(size as usize / size_of::<AudioObjectID>());
  Ok(ids)
}

/// A process's bundle id, empty when it has none.
fn bundle_id(id: AudioObjectID) -> String {
  let Ok(s) = property::<*const CFString>(id, kAudioProcessPropertyBundleID) else {
    return String::new();
  };
  // SAFETY: Core Audio gives the string retained, the caller to release it.
  NonNull::new(s.cast_mut())
    .map_or_else(String::new, |s| unsafe { CFRetained::from_raw(s) }.to_string())
}

/// A process's executable.
fn exe(pid: i32) -> Option<PathBuf> {
  let mut path = vec![0u8; libc::PROC_PIDPATHINFO_MAXSIZE as usize];
  // SAFETY: a buffer of the size told.
  let len = unsafe { libc::proc_pidpath(pid, path.as_mut_ptr().cast(), path.len() as u32) };
  if len <= 0 {
    return None;
  }

  path.truncate(len as usize);
  Some(PathBuf::from(OsString::from_vec(path)))
}

fn address(
  selector: AudioObjectPropertySelector,
  scope: AudioObjectPropertyScope,
) -> AudioObjectPropertyAddress {
  AudioObjectPropertyAddress {
    mSelector: selector,
    mScope: scope,
    mElement: kAudioObjectPropertyElementMain,
  }
}

#[cfg(test)]
mod tests {
  use std::sync::{Arc, Mutex};
  use std::time::Duration;

  use super::*;
  use crate::call_detect::Calls;

  #[test]
  fn a_settings_pane_is_no_call() {
    let sound = "/System/Library/ExtensionKit/Extensions/Sound-Settings.appex/Contents/MacOS/\
      Sound-Settings";
    assert!(settings_pane(Path::new(sound)));
    // Safari's calls record there.
    let webkit = "/System/Library/Frameworks/WebKit.framework/Versions/A/XPCServices/\
      com.apple.WebKit.GPU.xpc/Contents/MacOS/com.apple.WebKit.GPU";
    assert!(!settings_pane(Path::new(webkit)));
  }

  /// This Mac's processes as the detector sees them: the list once, then what the reader sends for
  /// 10 s, each look through the rule (both settings on, no meeting). Reading opens no microphone.
  #[test]
  #[ignore = "reads this Mac's audio processes"]
  fn reads_this_macs_processes() {
    for d in inputs() {
      println!("input {d}: running somewhere {:?}", property::<u32>(d, RUNNING));
    }

    let global = kAudioObjectPropertyScopeGlobal;
    for id in list(SYSTEM, kAudioHardwarePropertyProcessObjectList, global).unwrap() {
      let pid = property::<i32>(id, kAudioProcessPropertyPID).unwrap_or(0);
      let running = |selector| property::<u32>(id, selector).unwrap_or(0);
      let (input, output) = (
        running(kAudioProcessPropertyIsRunningInput),
        running(kAudioProcessPropertyIsRunningOutput),
      );
      let app = exe(pid).and_then(|p| outermost_app(&p));
      println!("  pid {pid} {} in={input} out={output} {app:?}", bundle_id(id));
    }

    println!("recording or playing, Wavo left out:");
    for s in processes() {
      println!("  {s:?}");
    }

    let calls = Arc::new(Mutex::new(Calls::default()));
    let seen = calls.clone();
    watch(move |now, samples| {
      let mut calls = seen.lock().unwrap();
      let call = calls.step(now, &samples, false, &[]);
      println!("look: {samples:?} → {call:?}");
      calls.on
    })
    .unwrap();
    thread::sleep(Duration::from_secs(10));
    println!("calls: {:?}", calls.lock().unwrap());
  }
}
