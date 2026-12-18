// Copyright (c) vladkens | MIT License | https://github.com/vladkens/wavo-app

//! Audio: input devices, capture (cpal, or a WAV file standing in for the microphone) into an
//! `rtrb` ring, the recorder's thread (downmix, resampling to 16 kHz, level, VAD, the WAV file),
//! WAV files and playback.

use std::fs::{self, File};
use std::io::{BufWriter, Read, Seek, SeekFrom, Write};
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicBool, AtomicU32, AtomicU64, Ordering};
use std::sync::{Arc, Mutex, OnceLock, Weak};
use std::thread::{self, JoinHandle};
use std::time::{Duration, Instant};
use std::{fmt, mem};

use anyhow::{Context, Result, anyhow, bail, ensure};
use cpal::traits::{DeviceTrait, HostTrait, StreamTrait};
use cpal::{FromSample, Sample, SampleFormat, SizedSample};
use crossbeam_channel::{Receiver, Sender, bounded};
use earshot::Detector;
use hound::{WavReader, WavSpec, WavWriter};
pub use nimbo::hardware::Transport;
use nimbo::{Localized, t};
use rtrb::{Consumer, Producer, RingBuffer};
use rubato::audioadapter_buffers::direct::InterleavedSlice;
use rubato::{Fft, FixedSync, Indexing, Resampler};
use serde::{Deserialize, Serialize};
use tracing::{debug, info, warn};

/// The engine's sample rate: every model takes 16 kHz mono.
pub const SAMPLE_RATE: u32 = 16_000;

// MARK: Devices

/// A chosen microphone. The ID (CoreAudio's device UID) is matched first: it survives a rename and
/// tells two devices of the same name apart; the name matches when the ID does not.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct Choice {
  pub id: Option<String>,
  pub name: String,
}

/// The microphone that records. Stored as `"automatic"`, `null` (the system default, as files
/// written before Automatic have it) or a [Choice].
#[derive(Debug, Clone, PartialEq, Eq, Default, Serialize, Deserialize)]
#[serde(from = "Option<Stored>", into = "Option<Stored>")]
pub enum Microphone {
  /// The best one there: USB, built-in, wired, Bluetooth ([automatic]).
  #[default]
  Automatic,
  /// The system's input, whatever it is.
  System,
  Device(Choice),
}

#[derive(Clone, Serialize, Deserialize)]
#[serde(untagged)]
enum Stored {
  Device(Choice),
  Word(Word),
}

#[derive(Clone, Serialize, Deserialize)]
#[serde(rename_all = "lowercase")]
enum Word {
  Automatic,
}

impl From<Option<Stored>> for Microphone {
  fn from(stored: Option<Stored>) -> Self {
    match stored {
      None => Self::System,
      Some(Stored::Word(Word::Automatic)) => Self::Automatic,
      Some(Stored::Device(choice)) => Self::Device(choice),
    }
  }
}

impl From<Microphone> for Option<Stored> {
  fn from(mic: Microphone) -> Self {
    match mic {
      Microphone::Automatic => Some(Stored::Word(Word::Automatic)),
      Microphone::System => None,
      Microphone::Device(choice) => Some(Stored::Device(choice)),
    }
  }
}

/// An input device as the settings list it.
#[derive(Debug, Clone)]
pub struct Device {
  pub id: Option<String>,
  pub name: String,
  pub default: bool,
  pub transport: Transport,
}

/// A cpal input, or the tests' stand-in for one.
struct Input<D = cpal::Device> {
  id: Option<String>,
  name: String,
  transport: Transport,
  device: D,
}

impl Input {
  fn new(device: cpal::Device) -> Option<Self> {
    let description = device.description().ok()?; // `None`: unplugged while listed
    let id = device.id().ok();
    let transport = transport(id.as_ref().map(|id| id.id()), &description);
    let name = description.name().to_owned();
    Some(Self { id: id.map(|id| id.to_string()), name, transport, device })
  }
}

impl<D> Input<D> {
  /// `choice` by its ID, by its name only when it has none: before any listing, which a stale ID
  /// needs ([open_input]).
  fn is(&self, choice: &Choice) -> bool {
    match &choice.id {
      Some(id) => self.id.as_ref() == Some(id),
      None => self.name == choice.name,
    }
  }
}

fn inputs(host: &cpal::Host) -> Vec<Input> {
  host.input_devices().map(|ds| ds.filter_map(Input::new).collect()).unwrap_or_default()
}

/// ALSA's cards, index and ID, from `/proc/asound/cards` (` 0 [PCH  ]: HDA-Intel - HDA Intel PCH`);
/// none off Linux.
fn card_ids() -> Vec<(String, String)> {
  let text = fs::read_to_string("/proc/asound/cards").unwrap_or_default();
  let card = |line: &str| {
    let (index, rest) = line.trim_start().split_once(' ')?;
    let id = rest.trim_start().strip_prefix('[')?.split(']').next()?.trim();
    index.bytes().all(|b| b.is_ascii_digit()).then(|| (index.to_owned(), id.to_owned()))
  };
  text.lines().filter_map(card).collect()
}

/// The inputs the settings list: ALSA's (Linux) one per capture device ([cards]), other systems'
/// all.
fn listed<D>(all: Vec<Input<D>>) -> Vec<Input<D>> {
  // cpal's ALSA IDs are `alsa:<PCM>`.
  let pcms: Vec<&str> = all.iter().filter_map(|x| x.id.as_deref()?.strip_prefix("alsa:")).collect();
  if pcms.len() != all.len() {
    return all;
  }

  let keep = cards(&pcms, &card_ids());
  let all = all.into_iter().enumerate();
  all.filter(|(i, _)| keep.contains(i)).map(|(_, x)| x).collect()
}

/// A card's PCMs, the best first: its default (with conversions, shared with other apps where the
/// card allows), its front, its plug.
const CARD_PCMS: [&str; 3] = ["sysdefault", "front", "plughw"];

/// ALSA lists every PCM it has, by name (`pcms`): virtual ones (`null` records silence; `default`,
/// which the System Default item is, and `pipewire` and `pulse`, which it goes through; `jack`,
/// `oss`, the rate converters) and each card's device 3 to 5 times (`sysdefault:`, `front:`,
/// `dsnoop:`, `hw:`, `plughw:`, and cpal's own `hw:` and `plughw:` by card index). The ones listed,
/// by index: one per card's capture device, the first of [CARD_PCMS] it has (a laptop's built-in
/// microphones are often a card's device 6 or 7, beside its jack's 0: only `plughw:` has those).
fn cards(pcms: &[&str], ids: &[(String, String)]) -> Vec<usize> {
  /// `sysdefault:CARD=PCH` (its device 0), `plughw:CARD=PCH,DEV=6`, `plughw:0,6`: the card, the
  /// device and the rank.
  fn device(pcm: &str) -> Option<(&str, &str, usize)> {
    let (kind, args) = pcm.split_once(':')?;
    let rank = CARD_PCMS.iter().position(|&k| k == kind)?;
    let mut args = args.split(',');
    let card = args.next()?;
    let dev = args.next().map_or("0", |d| d.strip_prefix("DEV=").unwrap_or(d));
    Some((card.strip_prefix("CARD=").unwrap_or(card), dev, rank))
  }

  // cpal lists each card by index too: the same card as its ID by `ids`; without them, one ALSA
  // lists by ID unless it lists none.
  let index = |card: &str| card.bytes().all(|b| b.is_ascii_digit());
  let named = pcms.iter().filter_map(|p| device(p)).any(|(c, _, _)| !index(c));
  let id = |card| ids.iter().find(|(i, _)| i == card).map_or(card, |(_, id)| id.as_str());
  let mut best: Vec<((&str, &str), usize, usize)> = Vec::new();
  for (i, pcm) in pcms.iter().enumerate() {
    let Some((card, dev, rank)) = device(pcm) else { continue };
    let card = id(card);
    if ids.is_empty() && named && index(card) {
      continue;
    }

    match best.iter_mut().find(|b| b.0 == (card, dev)) {
      Some(b) if rank < b.1 => (b.1, b.2) = (rank, i),
      Some(_) => {}
      None => best.push(((card, dev), rank, i)),
    }
  }

  let mut keep: Vec<usize> = best.into_iter().map(|b| b.2).collect();
  keep.sort_unstable();
  keep
}

/// The host of the microphone and the speakers: ALSA on Linux by its name, as cpal's default is
/// PulseAudio where a dependency turns on its `pulseaudio` feature; the default elsewhere.
pub fn host() -> cpal::Host {
  #[cfg(target_os = "linux")]
  if let Ok(host) = cpal::host_from_id(cpal::HostId::Alsa) {
    return host;
  }

  cpal::default_host()
}

/// Input devices in system order, the system default marked. ALSA's `default` is no device and is
/// not listed: on Linux the System Default item names none.
pub fn devices() -> Vec<Device> {
  let host = host();
  let default = host.default_input_device().and_then(|d| d.id().ok()).map(|id| id.to_string());
  as_devices(&listed(inputs(&host)), default.as_deref())
}

/// The default by its ID: on Windows cpal's default device is a handle of its own that follows
/// the system's, equal to no listed one, though its ID is the endpoint's.
fn as_devices<D>(inputs: &[Input<D>], default: Option<&str>) -> Vec<Device> {
  let device = |x: &Input<D>| Device {
    id: x.id.clone(),
    name: x.name.clone(),
    default: default.is_some() && x.id.as_deref() == default,
    transport: x.transport,
  };
  inputs.iter().map(device).collect()
}

/// The transport as the OS tells it ([nimbo::hardware::transport]), else as cpal does: Linux's
/// all, Windows' besides Bluetooth and USB.
fn transport(id: Option<&str>, description: &cpal::DeviceDescription) -> Transport {
  use cpal::{DeviceType, InterfaceType};

  let by_os = id.map_or(Transport::Unknown, nimbo::hardware::transport);
  if by_os != Transport::Unknown {
    return by_os;
  }

  match (description.interface_type(), description.device_type()) {
    (InterfaceType::Bluetooth, _) => Transport::Bluetooth,
    (InterfaceType::BuiltIn, _) => Transport::BuiltIn,
    (InterfaceType::Usb, _) => Transport::Usb,
    (InterfaceType::Virtual | InterfaceType::Aggregate, _) | (_, DeviceType::Virtual) => {
      Transport::Virtual
    }
    _ => Transport::Unknown,
  }
}

/// What records: [Microphone::Automatic]'s pick ([automatic]), or any setting's ([in_use]).
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Auto {
  /// The listed device at this index.
  Device(usize),
  /// The system default as it is: none of the listed is it (ALSA's), none is listed, or Automatic
  /// takes none of the listed (only virtual ones, or a closed lid's) and the default isn't the
  /// closed lid's.
  System,
  /// No microphone Automatic takes: the system's input is a closed lid's, which hears nothing, and
  /// there is no other but virtual ones; for the system's input ([in_use]), there is no input at
  /// all.
  Nothing,
}

/// The system's input is there with none listed: ALSA's `default` (Linux), which cpal always has
/// and PipeWire or PulseAudio pass any microphone to. Elsewhere the default is a listed one, and
/// with none listed there is no input.
const UNLISTED_DEFAULT: bool = cfg!(target_os = "linux");

/// A USB microphone first, then the built-in one (not under a closed lid: Apple's laptops cut it
/// off), a wired or other one, and a Bluetooth one only when nothing else is there (recording
/// turns those headphones to their call profile: worse sound, the first moments lost); a virtual
/// one never, but with none of those the system's input as it is (a virtual one may pass a real
/// microphone on), unless it is the closed lid's. Within a rank the system's input, else the first
/// listed. With no listed default (ALSA's is no device, and Linux tells no transport) the system's
/// as it is.
pub fn automatic(devices: &[Device], lid_closed: bool) -> Auto {
  if !devices.iter().any(|d| d.default) {
    return Auto::System;
  }

  let cut_off = |d: &Device| d.default && lid_closed && d.transport == Transport::BuiltIn;
  match best(devices, lid_closed) {
    Some(i) => Auto::Device(i),
    None if devices.iter().any(cut_off) => Auto::Nothing,
    None => Auto::System,
  }
}

/// The best of `devices` by [automatic]'s order, the default first within a rank.
fn best(devices: &[Device], lid_closed: bool) -> Option<usize> {
  let rank = |d: &Device| match d.transport {
    Transport::Usb => Some(0),
    Transport::BuiltIn if lid_closed => None,
    Transport::BuiltIn => Some(1),
    Transport::Bluetooth => Some(3),
    Transport::Virtual => None,
    // Other, Unknown and kinds nimbo may add.
    _ => Some(2),
  };
  let ranked = devices.iter().enumerate().filter_map(|(i, d)| Some((rank(d)?, !d.default, i)));
  ranked.min().map(|(_, _, i)| i)
}

/// Where `choice` is among `devices`: by its ID, else by its name, as [open_device] finds it.
pub fn position(devices: &[Device], choice: &Choice) -> Option<usize> {
  let by_id = devices.iter().position(|d| choice.id.is_some() && d.id == choice.id);
  by_id.or_else(|| devices.iter().position(|d| d.name == choice.name))
}

/// What records for `mic`, as [open_device] picks it: Automatic's by [automatic], the system's
/// input, a chosen one; one that isn't connected gives way to the system's input, as System
/// Default does (Automatic is a mode of its own), and stays chosen for when it is back.
pub fn in_use(devices: &[Device], mic: &Microphone, lid_closed: bool) -> Auto {
  let system = || system_input(devices, UNLISTED_DEFAULT);
  match mic {
    Microphone::Automatic => automatic(devices, lid_closed),
    Microphone::System => system(),
    Microphone::Device(choice) => position(devices, choice).map_or_else(system, Auto::Device),
  }
}

/// The system's input: the listed default, else the system's as it is, but none when nothing is
/// listed and the system has no input apart from them (`unlisted`, [UNLISTED_DEFAULT]).
fn system_input(devices: &[Device], unlisted: bool) -> Auto {
  match devices.iter().position(|d| d.default) {
    Some(i) => Auto::Device(i),
    None if devices.is_empty() && !unlisted => Auto::Nothing,
    None => Auto::System,
  }
}

/// A Mac's lid is closed: its built-in microphone is cut off then; `false` without one, and
/// elsewhere: Windows counts its board's sound, the jack too, as built-in, and Linux lists no
/// default for [automatic] to rank.
pub fn lid_closed() -> bool {
  cfg!(target_os = "macos") && nimbo::hardware::lid_closed() == Some(true)
}

/// The input [Microphone::Automatic] records with, `default` the system's: a USB default without
/// listing every device (none outranks it), else the listed ones by [automatic]; `None` when there
/// is no input at all.
fn automatic_input(host: &cpal::Host, default: Option<Input>) -> Result<Option<Input>> {
  if default.as_ref().is_some_and(|d| d.transport == Transport::Usb) {
    return Ok(default);
  }

  let lid = lid_closed();
  let inputs = listed(inputs(host));
  let devices = as_devices(&inputs, default.as_ref().and_then(|d| d.id.as_deref()));
  match automatic(&devices, lid) {
    Auto::Device(i) => Ok(inputs.into_iter().nth(i)),
    Auto::System => Ok(default),
    Auto::Nothing => bail!("{LID_CLOSED}"),
  }
}

/// Why a chosen microphone, by its name, gave way to the system's input.
/// Automatic's error when only a closed lid's microphone is there.
pub const LID_CLOSED: Localized = t!("no microphone: the lid is closed");
/// None plugged in.
pub const NO_MICROPHONE: Localized = t!("no microphone found");

/// Why the microphone chosen gave way to the default; said in the app's language.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum GaveWay {
  NotConnected(String),
  Failed(String, String),
}

// By hand, not thiserror's: its attribute takes a plain string, not a t!.
impl fmt::Display for GaveWay {
  fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
    let quoted = |name: &str| format!("{name:?}");
    f.write_str(&match self {
      Self::NotConnected(name) => {
        t!("the microphone {name} is not connected", name = quoted(name))
      }
      Self::Failed(name, e) => {
        t!("could not open the microphone {name}: {e}", name = quoted(name), e)
      }
    })
  }
}

impl std::error::Error for GaveWay {}

impl GaveWay {
  /// The recording's warning with `used` in its place; none when it isn't connected, which the
  /// menu and the settings tell with the one that records: only the log keeps that.
  pub fn warning(&self, used: &str) -> Option<String> {
    let text = t!("{why}; using {used}", why = self, used = format!("{used:?}"));
    match self {
      Self::NotConnected(_) => {
        info!("{text}");
        None
      }
      Self::Failed(..) => Some(text),
    }
  }
}

/// Opens `mic` with `open`: its name, what `open` made, and a warning when a chosen device fails
/// and the system's input records instead ([in_use]), as when it is missing ([GaveWay]). The
/// choice stays: once the device is back, the next recording uses it.
fn open_device<T>(
  mic: &Microphone,
  open: impl Fn(&cpal::Device) -> Result<T>,
) -> Result<(String, T, Option<String>)> {
  let host = host();
  // The default first: usually it is the one, and listing every device is slower.
  let default = host.default_input_device().and_then(Input::new);
  // In a chosen one's place the system's input, as System Default: Automatic is a mode of its own.
  let instead = |default| match mic {
    Microphone::Automatic => automatic_input(&host, default),
    Microphone::System | Microphone::Device(_) => Ok(default),
  };
  open_input(mic, default, || inputs(&host), instead, open)
}

/// A device's name and ID, as a microphone setting resolves to it.
type Resolved = (String, Option<String>);

/// The device `mic` resolves to now, without opening it; `None` without one.
fn resolve(mic: &Microphone) -> Option<Resolved> {
  let found = open_device(mic, |d| Ok(Input::new(d.clone()).and_then(|x| x.id)));
  found.ok().map(|(name, id, _)| (name, id))
}

/// [open_device] with the system's `default` input and `all` the inputs, listed only when the
/// default isn't the chosen one; `instead`: what records for the setting, or in a chosen one's
/// place.
fn open_input<D: Clone, T>(
  mic: &Microphone,
  default: Option<Input<D>>,
  all: impl FnOnce() -> Vec<Input<D>>,
  instead: impl FnOnce(Option<Input<D>>) -> Result<Option<Input<D>>>,
  open: impl Fn(&D) -> Result<T>,
) -> Result<(String, T, Option<String>)> {
  let mut gave_way = None;
  if let Microphone::Device(choice) = mic {
    // The chosen one, and whether it is the system's input.
    let (found, system) = match &default {
      Some(d) if d.is(choice) => (Some((d.device.clone(), d.name.clone())), true),
      _ => {
        // By ID among all, an unlisted one too; by name among the listed: ALSA names a card's PCMs
        // after the card, and the one listed is the best.
        let mut all = all();
        let found = match all.iter().position(|x| x.id.is_some() && x.id == choice.id) {
          Some(i) => Some(all.swap_remove(i)),
          None => listed(all).into_iter().find(|x| x.name == choice.name),
        };
        // Found by its name, its ID gone stale, it may be the system's input all the same.
        let same = |(x, d): (&Input<D>, &Input<D>)| x.id.is_some() && x.id == d.id;
        let system = found.as_ref().zip(default.as_ref()).is_some_and(same);
        (found.map(|x| (x.device, x.name)), system)
      }
    };

    let why = match found {
      Some((device, name)) => match open(&device) {
        Ok(value) => return Ok((name, value, None)),
        Err(e) => GaveWay::Failed(choice.name.clone(), format!("{e:#}")),
      },
      None => GaveWay::NotConnected(choice.name.clone()),
    };

    // The one that failed is the system's: none is left to take its place.
    if system {
      bail!("{why}");
    }

    gave_way = Some(why);
  }

  let Some(Input { name, device, .. }) = instead(default)? else {
    match gave_way {
      Some(gave) => bail!("{}", t!("{gave}, and there is no default microphone", gave)),
      None => bail!("{NO_MICROPHONE}"),
    }
  };

  let value = open(&device).map_err(|e| match &gave_way {
    Some(gave) => anyhow!(
      "{}",
      t!(
        "{gave}, and the default microphone {name} failed too: {e}",
        gave,
        name = format!("{name:?}"),
        e = format!("{e:#}")
      )
    ),
    None => anyhow!(
      "{}",
      t!(
        "could not open the microphone {name}: {e}",
        name = format!("{name:?}"),
        e = format!("{e:#}")
      )
    ),
  })?;
  let warning = gave_way.and_then(|w| w.warning(&name));
  Ok((name, value, warning))
}

/// The first device query in a process costs CoreAudio 40–50 ms: done ahead of the first
/// recording, off the caller's thread.
pub fn warm_up() {
  let warm = || {
    let name = host().default_input_device().and_then(Input::new).map(|x| x.name);
    debug!("audio warmed up (default input {name:?})");
  };

  if let Err(e) = thread::Builder::new().name("audio-warm-up".into()).spawn(warm) {
    debug!("audio warm-up: {e}");
  }
}

// MARK: Capture

/// `$f::<T>(…)` with `T` the sample type of `$format`: devices default to any of them (32-bit
/// integers on Intel HDA and many USB microphones). DSD is no PCM.
macro_rules! by_format {
  ($format:expr, $f:ident($($arg:expr),*)) => {
    match $format {
      SampleFormat::I8 => $f::<i8>($($arg),*),
      SampleFormat::I16 => $f::<i16>($($arg),*),
      SampleFormat::I24 => $f::<cpal::I24>($($arg),*),
      SampleFormat::I32 => $f::<i32>($($arg),*),
      SampleFormat::I64 => $f::<i64>($($arg),*),
      SampleFormat::U8 => $f::<u8>($($arg),*),
      SampleFormat::U16 => $f::<u16>($($arg),*),
      SampleFormat::U24 => $f::<cpal::U24>($($arg),*),
      SampleFormat::U32 => $f::<u32>($($arg),*),
      SampleFormat::U64 => $f::<u64>($($arg),*),
      SampleFormat::F32 => $f::<f32>($($arg),*),
      SampleFormat::F64 => $f::<f64>($($arg),*),
      other => Err(anyhow!("unsupported sample format {other}")),
    }
  };
}

/// A dictation's ring holds this much audio; its recorder drains it every [POLL].
const RING_SECONDS: usize = 2;
/// A [Tee]'s ring: its thread may wait on a subscriber's disk.
const TEE_RING_SECONDS: usize = 10;

/// What a recording captures.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum Source {
  /// The chosen microphone.
  Mic(Microphone),
  /// A WAV file played in real time, then silence.
  File(PathBuf),
  /// A [Tee]'s 16 kHz mono: its device is open already.
  Shared(Tee),
  /// What the system plays ([system_audio](crate::system_audio)), or a file in its place, its
  /// digital silence not sent.
  System(Option<PathBuf>),
}

impl Source {
  /// The fake microphone ([fake_mic]) if there is one, else the microphone `choice`.
  pub fn new(fake: Option<PathBuf>, mic: Microphone) -> Self {
    fake.map_or(Self::Mic(mic), Self::File)
  }
}

/// `WAVO_FAKE_MIC=<wav>`: the file replaces the microphone.
pub fn fake_mic() -> Option<PathBuf> {
  std::env::var_os("WAVO_FAKE_MIC").filter(|p| !p.is_empty()).map(PathBuf::from)
}

/// A running capture, its samples in the [Outlet] that comes with it; dropping it closes the
/// microphone.
pub(crate) struct Capture {
  rate: u32,
  channels: usize,
  device: String,
  /// As [Input] has them.
  id: Option<String>,
  transport: Transport,
  warning: Option<String>,
  /// The source's first fatal error: capture has stopped.
  failure: Arc<OnceLock<String>>,
  /// The system's audio comes from another device now (a new default output): a [Tee] opens the
  /// source again.
  moved: Arc<AtomicBool>,
  first: Arc<FirstSound>,
  _feed: Feed,
}

impl Capture {
  /// For whoever tells that the system's audio comes from another device now: gone with the
  /// capture.
  #[cfg_attr(windows, allow(dead_code))]
  pub(crate) fn moved(&self) -> Weak<AtomicBool> {
    Arc::downgrade(&self.moved)
  }

  /// A capture of `device` at `rate` with `channels` whose stream calls back with the samples on a
  /// thread of its own ([system_audio](crate::system_audio)): `open` starts it with the [Feeder]
  /// to put them in, and the stream lives as long as the capture.
  #[cfg_attr(windows, allow(dead_code))]
  pub(crate) fn fed<S: Send + 'static>(
    device: String,
    (rate, channels): (u32, usize),
    seconds: usize,
    first: Arc<FirstSound>,
    open: impl FnOnce(Feeder) -> Result<S>,
  ) -> Result<(Self, Outlet)> {
    let (inlet, outlet) = pipe(rate as usize * seconds, channels);
    let failure = Arc::new(OnceLock::new());
    let stream = open(Feeder { inlet, first: first.clone(), failure: failure.clone() })?;
    let capture = Capture {
      rate,
      channels,
      device,
      id: None,
      transport: Transport::Unknown,
      warning: None,
      failure,
      moved: Arc::default(),
      first,
      _feed: Feed::Own { _stream: Box::new(stream) },
    };
    Ok((capture, outlet))
  }
}

/// Where a [Capture::fed] stream puts its samples.
#[cfg_attr(windows, allow(dead_code))]
pub(crate) struct Feeder {
  inlet: Inlet,
  first: Arc<FirstSound>,
  failure: Arc<OnceLock<String>>,
}

#[cfg_attr(windows, allow(dead_code))]
impl Feeder {
  pub(crate) fn put(&mut self, samples: &[f32]) {
    if !samples.is_empty() {
      self.first.heard();
    }

    self.inlet.put(samples)
  }

  /// The stream skipped `frames` (macOS: I/O cycles Core Audio dropped): silence in their place,
  /// so what comes after stays at its time.
  #[cfg_attr(not(target_os = "macos"), allow(dead_code))]
  pub(crate) fn skipped(&mut self, frames: u64) {
    self.inlet.lose(frames);
  }

  /// The stream has stopped: the capture fails with the first `error` told.
  #[cfg_attr(not(target_os = "linux"), allow(dead_code))]
  pub(crate) fn fail(&self, error: String) {
    let _ = self.failure.set(error);
  }
}

/// When the first samples came, from the start of opening the microphone: set once by the thread
/// that delivers them, without locks.
pub(crate) struct FirstSound {
  opened: Instant,
  /// Microseconds, 0 until then.
  after: AtomicU64,
}

impl FirstSound {
  fn new() -> Arc<Self> {
    Arc::new(Self { opened: Instant::now(), after: AtomicU64::new(0) })
  }

  fn heard(&self) {
    if self.after.load(Ordering::Relaxed) == 0 {
      let us = self.opened.elapsed().as_micros().max(1) as u64;
      self.after.store(us, Ordering::Relaxed);
    }
  }

  fn after(&self) -> Option<Duration> {
    let us = self.after.load(Ordering::Relaxed);
    (us > 0).then(|| Duration::from_micros(us))
  }
}

enum Feed {
  Mic {
    _stream: cpal::Stream,
  },
  File {
    _mic: FakeMic,
  },
  Shared {
    _subscription: Subscription,
  },
  #[cfg_attr(windows, allow(dead_code))]
  Own {
    _stream: Box<dyn Send>,
  },
}

/// Opens `source` with a ring of `seconds`.
fn capture(source: &Source, seconds: usize) -> Result<(Capture, Outlet)> {
  // From here: a chosen device that fails first delays the sound too.
  let first = FirstSound::new();
  let mic = match source {
    Source::File(path) => return fake_capture(path, seconds, first, false),
    Source::System(Some(path)) => return fake_capture(path, seconds, first, true),
    Source::System(None) => return crate::system_audio::open(seconds, first),
    Source::Shared(tee) => return tee.capture(first),
    Source::Mic(mic) => mic,
  };

  let (device, (mut capture, outlet), warning) =
    open_device(mic, |device| open_stream(device, seconds, first.clone()))?;
  (capture.device, capture.warning) = (device, warning);
  Ok((capture, outlet))
}

fn open_stream(
  device: &cpal::Device,
  seconds: usize,
  first: Arc<FirstSound>,
) -> Result<(Capture, Outlet)> {
  let supported = device.default_input_config().context("input format")?;
  let (mut capture, outlet) = start_stream(device, supported, seconds, first)?;
  // Once it starts, out of its way.
  let input = Input::new(device.clone());
  (capture.id, capture.transport) =
    input.map_or((None, Transport::Unknown), |x| (x.id, x.transport));
  Ok((capture, outlet))
}

/// What the output `device` plays, through WASAPI's loopback: cpal makes an input stream on an
/// output device one (Windows).
#[cfg(windows)]
pub(crate) fn open_loopback(
  device: &cpal::Device,
  seconds: usize,
  first: Arc<FirstSound>,
) -> Result<(Capture, Outlet)> {
  let supported = device.default_output_config().context("output format")?;
  let (mut capture, outlet) = start_stream(device, supported, seconds, first)?;
  capture.device = device.description().map(|d| d.name().to_owned()).unwrap_or_default();
  let Capture { device, rate, channels, .. } = &capture;
  info!("system audio: the loopback of {device} at {rate} Hz, {channels} channels");
  Ok((capture, outlet))
}

/// An input stream of `device` in the format given, started.
fn start_stream(
  device: &cpal::Device,
  supported: cpal::SupportedStreamConfig,
  seconds: usize,
  first: Arc<FirstSound>,
) -> Result<(Capture, Outlet)> {
  let config = supported.config();
  let (rate, channels) = (config.sample_rate, config.channels as usize);
  let (inlet, outlet) = pipe(rate as usize * seconds, channels);
  let failure = Arc::new(OnceLock::new());
  let format = supported.sample_format();
  let stream = by_format!(format, build(device, config, inlet, failure.clone(), first.clone()))?;
  stream.play().context("start the input stream")?;
  let (device, id, transport, warning) = (String::new(), None, Transport::Unknown, None);
  let (moved, feed) = (Arc::default(), Feed::Mic { _stream: stream });
  let capture =
    Capture { rate, channels, device, id, transport, warning, failure, moved, first, _feed: feed };
  Ok((capture, outlet))
}

/// The callback runs on the audio thread: it only converts samples into the ring, no locks and no
/// allocation.
fn build<T: SizedSample>(
  device: &cpal::Device,
  config: cpal::StreamConfig,
  mut inlet: Inlet,
  failure: Arc<OnceLock<String>>,
  first: Arc<FirstSound>,
) -> Result<cpal::Stream>
where
  f32: FromSample<T>,
{
  let stream = device.build_input_stream(
    config,
    move |samples: &[T], _: &cpal::InputCallbackInfo| {
      if !samples.is_empty() {
        first.heard();
      }

      inlet.put(samples)
    },
    move |e: cpal::Error| match e.kind() {
      // A glitch, a refused real-time priority, a route cpal follows: capture goes on.
      cpal::ErrorKind::Xrun | cpal::ErrorKind::DeviceChanged | cpal::ErrorKind::RealtimeDenied => {
        debug!("input: {e}")
      }
      _ => _ = failure.set(e.to_string()),
    },
    None,
  )?;
  Ok(stream)
}

/// A ring of `frames` whole frames of `channels` from a capture to its reader, and a small one of
/// the frames that did not fit.
fn pipe(frames: usize, channels: usize) -> (Inlet, Outlet) {
  let (ring, from) = RingBuffer::new(frames * channels);
  let (lost, lost_from) = RingBuffer::new(64);
  let inlet = Inlet { ring, lost, channels, kept: 0, unsent: (0, 0) };
  let outlet = Outlet { ring: from, lost: lost_from, channels, read: 0, silence: 0 };
  (inlet, outlet)
}

/// The capture's end: whole frames into the ring; the ones that don't fit are lost, and their
/// count and place go to the reader, which puts silence there.
struct Inlet {
  ring: Producer<f32>,
  /// (frames kept before it, frames lost).
  lost: Producer<(u64, u64)>,
  channels: usize,
  kept: u64,
  /// A loss the small ring had no room for yet.
  unsent: (u64, u64),
}

impl Inlet {
  fn put<T: Sample>(&mut self, samples: &[T])
  where
    f32: FromSample<T>,
  {
    let frames = samples.len() / self.channels;
    let n = frames.min(self.ring.slots() / self.channels);
    if let Ok(chunk) = self.ring.write_chunk_uninit(n * self.channels) {
      chunk.fill_from_iter(samples.iter().map(|s| s.to_sample::<f32>()));
    }

    self.kept += n as u64;
    self.lose((frames - n) as u64);
  }

  /// `frames` lost after the ones kept so far: the reader puts silence in their place.
  fn lose(&mut self, frames: u64) {
    if frames > 0 {
      // With the small ring full too, the losses are told as one, at the first one's place.
      if self.unsent.1 == 0 {
        self.unsent.0 = self.kept;
      }

      self.unsent.1 += frames;
    }

    if self.unsent.1 > 0 && self.lost.push(self.unsent).is_ok() {
      self.unsent = (0, 0);
    }
  }
}

/// The reader's end of a [pipe].
pub(crate) struct Outlet {
  ring: Consumer<f32>,
  lost: Consumer<(u64, u64)>,
  channels: usize,
  /// Frames read, without the silence.
  read: u64,
  /// Frames of silence put in place of lost ones.
  silence: u64,
}

impl Outlet {
  /// Appends what came, interleaved, with silence where frames were lost.
  fn drain(&mut self, out: &mut Vec<f32>) {
    // A loss is told after the frames before it are in the ring.
    let mut ready = (self.ring.slots() / self.channels) as u64;
    while let Ok(&(at, frames)) = self.lost.peek() {
      let before = at.saturating_sub(self.read);
      if before > ready {
        break;
      }

      self.take(before, out);
      out.resize(out.len() + frames as usize * self.channels, 0.0);
      self.silence += frames;
      ready -= before;
      self.lost.pop().unwrap();
    }

    self.take(ready, out);
  }

  fn take(&mut self, frames: u64, out: &mut Vec<f32>) {
    let chunk = self.ring.read_chunk(frames as usize * self.channels).unwrap();
    let (a, b) = chunk.as_slices();
    out.extend_from_slice(a);
    out.extend_from_slice(b);
    chunk.commit_all();
    self.read += frames;
  }
}

/// A thread that feeds the file's samples (16 kHz mono) at their real pace, then silence.
/// `sparse`, it sends nothing for digital silence, as the system's audio does while nothing plays.
struct FakeMic {
  stop: Arc<AtomicBool>,
  thread: Option<JoinHandle<()>>,
}

impl Drop for FakeMic {
  fn drop(&mut self) {
    self.stop.store(true, Ordering::Relaxed);
    let _ = self.thread.take().unwrap().join();
  }
}

fn fake_capture(
  path: &Path,
  seconds: usize,
  first: Arc<FirstSound>,
  sparse: bool,
) -> Result<(Capture, Outlet)> {
  let pcm = read_wav(path).context(if sparse { "WAVO_FAKE_SYSTEM" } else { "WAVO_FAKE_MIC" })?;
  let (mut inlet, outlet) = pipe(SAMPLE_RATE as usize * seconds, 1);
  let stop = Arc::new(AtomicBool::new(false));
  let (flag, heard) = (stop.clone(), first.clone());
  let thread = thread::Builder::new().name("fake-mic".into()).spawn(move || {
    let (started, mut sent) = (Instant::now(), 0);
    while !flag.load(Ordering::Relaxed) {
      let due = (started.elapsed().as_secs_f64() * f64::from(SAMPLE_RATE)) as usize;
      let block: Vec<f32> = (sent..due).map(|i| pcm.get(i).copied().unwrap_or(0.0)).collect();
      let silent = sparse && block.iter().all(|&s| s == 0.0);
      if !block.is_empty() && !silent {
        heard.heard();
        inlet.put(&block);
      }

      sent = due;
      thread::sleep(POLL);
    }
  })?;

  let name = path.file_name().unwrap_or_default().to_string_lossy();
  let capture = Capture {
    rate: SAMPLE_RATE,
    channels: 1,
    device: format!("{} ({name})", if sparse { "fake system audio" } else { "fake mic" }),
    id: None,
    transport: Transport::Virtual,
    warning: None,
    failure: Arc::default(),
    moved: Arc::default(),
    first,
    _feed: Feed::File { _mic: FakeMic { stop, thread: Some(thread) } },
  };
  Ok((capture, outlet))
}

// MARK: Tee

/// A source that failed or would not open is tried again after this.
const RETRY: Duration = Duration::from_secs(1);

/// A [Tee]'s 16 kHz mono, as it comes.
pub struct Block<'a> {
  pub pcm: &'a [f32],
  /// When its last sample came, as near as the reader can tell: when it was read, less what the
  /// resampler still holds.
  pub end: Instant,
  /// The opening of the source it came from, from 1: a new one is a seam.
  pub stream: u64,
  /// That stream's device.
  pub device: &'a str,
}

/// What a [Tee] has open, or why nothing.
#[derive(Debug, Clone, Default)]
pub struct Opened {
  pub device: String,
  pub id: Option<String>,
  pub transport: Transport,
  /// The device's own.
  pub rate: u32,
  pub warning: Option<String>,
  /// Why nothing is open: the source failed or would not open, and is tried again.
  pub error: Option<String>,
  /// Openings so far.
  pub streams: u64,
  /// When the one open now started.
  pub since: Option<Instant>,
  /// Audio lost on the way (a stalled reader), silence in its place.
  pub dropped: Duration,
}

type Subscriber = Box<dyn FnMut(&Block) + Send>;

/// One capture shared by its subscribers (a meeting's track, a dictation during it): its thread
/// downmixes and resamples the source to 16 kHz mono and hands each block to them all, and opens
/// it again when it fails. A clone is another handle; the last one dropped closes the source.
#[derive(Clone)]
pub struct Tee(Arc<Handle>);

struct Handle {
  shared: Arc<Shared>,
  thread: Option<JoinHandle<()>>,
}

struct Shared {
  source: Mutex<Source>,
  /// [Tee::reopen] asked to look at the source again.
  reopen: AtomicBool,
  /// [Tee::restart] asked to open it again.
  restart: AtomicBool,
  stop: AtomicBool,
  subscribers: Mutex<Vec<(u64, Subscriber)>>,
  next: AtomicU64,
  opened: Mutex<Opened>,
  /// The open capture's.
  failure: Mutex<Arc<OnceLock<String>>>,
  moved: Mutex<Arc<AtomicBool>>,
}

/// The source open in a [Tee]'s thread.
struct Open {
  source: Source,
  capture: Capture,
  outlet: Outlet,
  resample: Resample,
  stream: u64,
  /// Frames read and samples made: what the resampler holds is their difference in time.
  read: u64,
  made: u64,
  /// When it was last read with something in it.
  at: Instant,
  /// When it opened.
  began: Instant,
  /// The chosen microphone that failed to open, the system's input recording in its place.
  failed: Option<Resolved>,
}

impl Tee {
  /// Opens `source`, a microphone or a file, at once: when it can't, its thread tries again.
  pub fn start(source: Source) -> Result<Self> {
    let shared = Arc::new(Shared {
      source: Mutex::new(source),
      reopen: AtomicBool::new(false),
      restart: AtomicBool::new(false),
      stop: AtomicBool::new(false),
      subscribers: Mutex::default(),
      next: AtomicU64::new(0),
      opened: Mutex::default(),
      failure: Mutex::default(),
      moved: Mutex::default(),
    });
    let open = shared.open();
    let worker = shared.clone();
    let thread = thread::Builder::new().name("tee".into()).spawn(move || worker.run(open))?;
    Ok(Self(Arc::new(Handle { shared, thread: Some(thread) })))
  }

  pub fn opened(&self) -> Opened {
    self.0.shared.opened.lock().unwrap().clone()
  }

  /// `f` gets every block from now on, on the Tee's thread, until the subscription is dropped.
  pub fn subscribe(&self, f: impl FnMut(&Block) + Send + 'static) -> Subscription {
    let id = self.0.shared.next.fetch_add(1, Ordering::Relaxed);
    self.0.shared.subscribers.lock().unwrap().push((id, Box::new(f)));
    Subscription { tee: self.clone(), id }
  }

  /// The source is `source` from now on: opened again when it is another device or file than the
  /// one open (a setting edited, a device plugged in), or when none is open.
  pub fn reopen(&self, source: Source) {
    *self.0.shared.source.lock().unwrap() = source;
    self.0.shared.reopen.store(true, Ordering::Release);
    self.0.thread.as_ref().unwrap().thread().unpark();
  }

  /// Opens the source again, whatever it is: the streams after a sleep.
  pub fn restart(&self) {
    self.0.shared.restart.store(true, Ordering::Release);
    self.0.thread.as_ref().unwrap().thread().unpark();
  }

  /// A dictation's capture: 16 kHz mono from now on, its first samples with the next block. Fails
  /// as opening the device would while nothing is open.
  fn capture(&self, first: Arc<FirstSound>) -> Result<(Capture, Outlet)> {
    let opened = self.opened();
    if let Some(e) = opened.error {
      bail!("{e}");
    }

    let (mut inlet, outlet) = pipe(SAMPLE_RATE as usize * RING_SECONDS, 1);
    let heard = first.clone();
    let subscription = self.subscribe(move |block| {
      heard.heard();
      inlet.put(block.pcm);
    });
    let capture = Capture {
      rate: SAMPLE_RATE,
      channels: 1,
      device: opened.device,
      id: opened.id,
      transport: opened.transport,
      warning: None,
      failure: Arc::default(),
      moved: Arc::default(),
      first,
      _feed: Feed::Shared { _subscription: subscription },
    };
    Ok((capture, outlet))
  }

  /// A test's device failing.
  #[cfg(test)]
  pub(crate) fn fail(&self, error: &str) {
    let _ = self.0.shared.failure.lock().unwrap().set(error.into());
  }

  /// A test's system audio moving to another device.
  #[cfg(test)]
  fn move_on(&self) {
    self.0.shared.moved.lock().unwrap().store(true, Ordering::Release);
  }
}

impl fmt::Debug for Tee {
  fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
    write!(f, "Tee({})", self.opened().device)
  }
}

impl PartialEq for Tee {
  fn eq(&self, other: &Self) -> bool {
    Arc::ptr_eq(&self.0, &other.0)
  }
}

impl Eq for Tee {}

impl Drop for Handle {
  fn drop(&mut self) {
    self.shared.stop.store(true, Ordering::Release);
    let thread = self.thread.take().unwrap();
    thread.thread().unpark();
    let _ = thread.join();
  }
}

impl Shared {
  fn open(&self) -> Option<Open> {
    let source = self.source.lock().unwrap().clone();
    let got = capture(&source, TEE_RING_SECONDS)
      .and_then(|(c, outlet)| Ok((Resample::new(c.rate, SAMPLE_RATE)?, c, outlet)));
    let mut opened = self.opened.lock().unwrap();
    let (resample, capture, outlet) = match got {
      Ok(got) => got,
      Err(e) => {
        let e = format!("{e:#}");
        if opened.error.as_ref() != Some(&e) {
          warn!("tee: {e}");
        }

        opened.error = Some(e);
        return None;
      }
    };

    opened.streams += 1;
    info!("tee: {} at {} Hz, stream {}", capture.device, capture.rate, opened.streams);
    *self.failure.lock().unwrap() = capture.failure.clone();
    *self.moved.lock().unwrap() = capture.moved.clone();
    let Capture { device, id, transport, rate, warning, .. } = &capture;
    (opened.device, opened.id, opened.transport) = (device.clone(), id.clone(), *transport);
    (opened.rate, opened.warning, opened.error) = (*rate, warning.clone(), None);
    opened.since = Some(Instant::now());
    // A microphone's warning: the chosen one failed, and the system's records in its place.
    let failed = match (&source, &capture.warning) {
      (Source::Mic(mic), Some(_)) => resolve(mic),
      _ => None,
    };
    let (stream, at) = (opened.streams, Instant::now());
    let (read, made) = (0, 0);
    Some(Open { source, capture, outlet, resample, stream, read, made, at, began: at, failed })
  }

  fn run(&self, mut open: Option<Open>) {
    let (mut buf, mut out) = (Vec::new(), Vec::new());
    let mut retry = Instant::now() + RETRY;
    // A failed source was opened again at once, and none has run [RETRY] since.
    let mut hurried = false;
    while !self.stop.load(Ordering::Acquire) {
      let restart = self.restart.swap(false, Ordering::AcqRel);
      if restart || self.reopen.swap(false, Ordering::AcqRel) && self.changed(open.as_mut()) {
        if let Some(o) = open.take() {
          self.close(o, &mut buf, &mut out);
        }

        retry = Instant::now();
      }

      if open.is_none() && Instant::now() >= retry {
        open = self.open();
        retry = Instant::now() + RETRY;
      }

      if let Some(o) = &mut open {
        let failed = o.capture.failure.get().cloned();
        self.pump(o, &mut buf, &mut out);
        if let Some(e) = failed {
          warn!("tee: {} failed: {e}", o.capture.device);
          // At once the first time: a device gone gives way to the system's. One that fails
          // again before it ran [RETRY] waits that long, not opened again in a loop.
          hurried &= o.began.elapsed() < RETRY;
          retry = Instant::now() + if hurried { RETRY } else { Duration::ZERO };
          hurried = true;
          self.close(open.take().unwrap(), &mut buf, &mut out);
          self.opened.lock().unwrap().error = Some(e);
          continue;
        }

        if o.capture.moved.load(Ordering::Acquire) {
          info!("tee: the system's audio moved from {}", o.capture.device);
          self.close(open.take().unwrap(), &mut buf, &mut out);
          retry = Instant::now();
          continue;
        }
      }

      thread::park_timeout(POLL);
    }

    if let Some(o) = open {
      self.close(o, &mut buf, &mut out);
    }
  }

  /// The source to open now is another than the one open, or nothing is open.
  fn changed(&self, open: Option<&mut Open>) -> bool {
    let Some(open) = open else { return true };
    let source = self.source.lock().unwrap().clone();
    match (&source, &open.source) {
      (Source::Mic(mic), Source::Mic(_)) => {
        let recording = (open.capture.device.clone(), open.capture.id.clone());
        let system = || resolve(&Microphone::System);
        reopens(resolve(mic), &recording, &mut open.failed, system)
      }
      _ => source != open.source,
    }
  }

  /// Reads what came and hands it on.
  fn pump(&self, o: &mut Open, buf: &mut Vec<f32>, out: &mut Vec<f32>) {
    buf.clear();
    let silence = o.outlet.silence;
    o.outlet.drain(buf);
    if buf.is_empty() {
      return;
    }

    let lost = o.outlet.silence - silence;
    if lost > 0 {
      self.opened.lock().unwrap().dropped +=
        Duration::from_secs_f64(lost as f64 / f64::from(o.capture.rate));
    }

    let mono: Vec<f32> = buf.chunks_exact(o.capture.channels).map(downmix).collect();
    o.read += mono.len() as u64;
    o.at = Instant::now();
    out.clear();
    o.resample.push(&mono, out);
    self.emit(o, out);
  }

  /// The end of a stream: what came last and what the resampler holds.
  fn close(&self, mut o: Open, buf: &mut Vec<f32>, out: &mut Vec<f32>) {
    self.pump(&mut o, buf, out);
    out.clear();
    o.resample.finish(out);
    self.emit(&mut o, out);
  }

  fn emit(&self, o: &mut Open, pcm: &[f32]) {
    if pcm.is_empty() {
      return;
    }

    o.made += pcm.len() as u64;
    let held = o.read as f64 / f64::from(o.capture.rate) - o.made as f64 / f64::from(SAMPLE_RATE);
    let end = o.at.checked_sub(Duration::from_secs_f64(held.max(0.0))).unwrap_or(o.at);
    let block = Block { pcm, end, stream: o.stream, device: &o.capture.device };
    for (_, f) in self.subscribers.lock().unwrap().iter_mut() {
      f(&block);
    }
  }
}

/// Whether a [Tee] opens its microphone again: the setting resolves to `now` (`None`: no device),
/// and `recording` records. `failed`, the chosen one that failed to open, would fail again while
/// the setting resolves to it: then only another system input (`system`) is a change, not each look
/// at the devices, each a seam in a meeting's "Me". Once the setting resolves elsewhere
/// (unplugged), it is forgotten, and tried again when it is back.
fn reopens(
  now: Option<Resolved>,
  recording: &Resolved,
  failed: &mut Option<Resolved>,
  system: impl FnOnce() -> Option<Resolved>,
) -> bool {
  if now != *failed {
    *failed = None;
  }

  let now = if failed.is_some() { system() } else { now };
  now.is_some_and(|now| now != *recording)
}

/// A [Tee]'s subscriber until dropped.
pub struct Subscription {
  tee: Tee,
  id: u64,
}

impl Drop for Subscription {
  fn drop(&mut self) {
    self.tee.0.shared.subscribers.lock().unwrap().retain(|(id, _)| *id != self.id);
  }
}

// MARK: Recorder

/// How often the processing thread drains the ring.
const POLL: Duration = Duration::from_millis(10);
/// The level is the RMS of windows this long: ~30 a second.
const LEVEL_WINDOW: usize = SAMPLE_RATE as usize / 30;
/// RMS (linear) under which a window is no sound to speak of: −80 dBFS.
const FAINT: f32 = 1e-4;
/// Faint audio this long: the microphone sends no sound (off, muted, the wrong one).
const NO_SOUND: usize = SAMPLE_RATE as usize * 2;

/// A recording in progress: the microphone is open until [stop](Recorder::stop). A device error
/// mid-recording ends capture but not the recording: the audio up to it is kept.
pub struct Recorder {
  capture: Option<Capture>,
  failure: Arc<OnceLock<String>>,
  live: Arc<Live>,
  stop: Arc<AtomicBool>,
  failures: Receiver<String>,
  thread: Option<JoinHandle<Recording>>,
}

#[derive(Debug, Default)]
struct Live {
  /// RMS of the last window as `f32` bits.
  level: AtomicU32,
  silent: AtomicBool,
  /// VAD frames since the last that was not the tail's pause ([TAIL_QUIET]).
  pause: AtomicU32,
  /// The recording so far, its whole frames: the live preview reads it while it records.
  sofar: Mutex<Clip>,
}

/// The recording's level and whether the microphone sends any sound, for another thread.
#[derive(Debug, Clone, Default)]
pub struct Meter(Arc<Live>);

impl Meter {
  /// RMS of the last ~33 ms, linear, 0 to 1.
  pub fn level(&self) -> f32 {
    f32::from_bits(self.0.level.load(Ordering::Relaxed))
  }

  /// No sound for a while; `false` again as soon as sound comes.
  pub fn silent(&self) -> bool {
    self.0.silent.load(Ordering::Relaxed)
  }

  /// How long the voice has paused, as the VAD scored the audio so far: zero while it speaks.
  pub fn pause(&self) -> Duration {
    let frames = self.0.pause.load(Ordering::Relaxed);
    Duration::from_millis(u64::from(frames) * FRAME as u64 * 1000 / u64::from(SAMPLE_RATE))
  }

  /// The recording so far from VAD frame `frame` on ([FRAME]s of 16 kHz mono), its scores with it:
  /// empty once the recording stopped.
  pub fn since(&self, frame: usize) -> Clip {
    let sofar = self.0.sofar.lock().unwrap();
    let frame = frame.min(sofar.scores.len());
    Clip { pcm: sofar.pcm[frame * FRAME..].to_vec(), scores: sofar.scores[frame..].to_vec() }
  }

  /// A test's microphone going silent or sounding again.
  #[cfg(test)]
  pub fn set_silent(&self, silent: bool) {
    self.0.silent.store(silent, Ordering::Relaxed);
  }
}

#[derive(Debug)]
pub struct Recording {
  /// The whole recording, 16 kHz mono, with its VAD scores.
  pub clip: Clip,
  /// The WAV file holds the whole recording; `false` without one.
  pub saved: bool,
  pub warnings: Vec<String>,
}

impl Recorder {
  /// Opens `source` and records into `wav`, a new file, or only into memory.
  pub fn start(source: &Source, wav: Option<&Path>) -> Result<Self> {
    // The file first: a bad path never opens the microphone.
    let sink = wav.map(WavSink::create).transpose()?;
    let (capture, outlet) = capture(source, RING_SECONDS)?;
    let processor = Processor::new(capture.channels, capture.rate, sink)?;
    let live = processor.live.clone();
    let stop = Arc::new(AtomicBool::new(false));
    let (tx, failures) = bounded(1);
    let (flag, failure) = (stop.clone(), capture.failure.clone());
    let thread = thread::Builder::new()
      .name("audio".into())
      .spawn(move || process(outlet, processor, &flag, &failure, &tx))?;

    let failure = capture.failure.clone();
    Ok(Self { capture: Some(capture), failure, live, stop, failures, thread: Some(thread) })
  }

  /// The device actually recording.
  pub fn device(&self) -> &str {
    &self.capture.as_ref().unwrap().device
  }

  pub fn id(&self) -> Option<&str> {
    self.capture.as_ref().unwrap().id.as_deref()
  }

  pub fn transport(&self) -> Transport {
    self.capture.as_ref().unwrap().transport
  }

  /// How long the microphone took from the start of opening to its first samples; `None` until
  /// they come.
  pub fn started_in(&self) -> Option<Duration> {
    self.capture.as_ref().unwrap().first.after()
  }

  /// It records through a [Tee]: no device was opened for it.
  pub fn shared(&self) -> bool {
    matches!(self.capture.as_ref().unwrap()._feed, Feed::Shared { .. })
  }

  /// When opening the microphone began.
  pub fn opened(&self) -> Instant {
    self.capture.as_ref().unwrap().first.opened
  }

  /// Why the device is not the one asked for, if it is not.
  pub fn warning(&self) -> Option<&str> {
    self.capture.as_ref().unwrap().warning.as_deref()
  }

  pub fn meter(&self) -> Meter {
    Meter(self.live.clone())
  }

  /// One message when the device fails mid-recording; capture has ended then.
  pub fn failures(&self) -> &Receiver<String> {
    &self.failures
  }

  pub fn failed(&self) -> bool {
    self.failure.get().is_some()
  }

  /// Closes the microphone, processes what is left and finalizes the WAV file.
  pub fn stop(mut self) -> Result<Recording> {
    let capture = self.capture.take().unwrap();
    let mut warnings: Vec<String> = capture.warning.clone().into_iter().collect();
    let device = capture.device.clone();
    drop(capture); // the ring keeps what it delivered

    let mut rec = self.join()?;
    if let Some(failure) = self.failure.get() {
      warnings.push(t!("the recording stopped: {failure}", failure));
    }

    warnings.append(&mut rec.warnings);
    let pcm = &rec.clip.pcm;
    if pcm.len() >= SAMPLE_RATE as usize / 2 && pcm.iter().all(|&s| s == 0.0) {
      // A closed laptop lid, privacy settings, or the wrong microphone.
      warnings.push(t!("No sound from {device}: check the microphone", device));
    }

    rec.warnings = warnings;
    Ok(rec)
  }

  fn join(&mut self) -> Result<Recording> {
    self.stop.store(true, Ordering::Release);
    let thread = self.thread.take().unwrap();
    thread.thread().unpark(); // no need to wait out the poll
    thread.join().map_err(|_| anyhow!("the audio thread panicked"))
  }
}

impl Drop for Recorder {
  fn drop(&mut self) {
    if self.thread.is_some() {
      let _ = self.join();
    }
  }
}

fn process(
  mut outlet: Outlet,
  mut processor: Processor,
  stop: &AtomicBool,
  failure: &OnceLock<String>,
  failures: &Sender<String>,
) -> Recording {
  let mut buf = Vec::new();
  loop {
    // The flags before draining: every sample delivered before a stop is processed.
    let stopping = stop.load(Ordering::Acquire);
    let failed = failure.get();
    buf.clear();
    outlet.drain(&mut buf);
    processor.push(&buf);
    if let Some(failure) = failed {
      let _ = failures.try_send(failure.clone());
    }

    if stopping || failed.is_some() {
      return processor.finish();
    }

    thread::park_timeout(POLL);
  }
}

/// Interleaved device samples in, 16 kHz mono out to the WAV file, the meter, the VAD and memory.
struct Processor {
  channels: usize,
  mono: Vec<f32>,
  out: Vec<f32>,
  resampler: Resample,
  vad: Vad,
  /// The samples of a partial VAD frame, not in [Live::sofar] yet.
  pending: Vec<f32>,
  /// `None` without a file, or after a write error.
  wav: Option<WavSink>,
  warnings: Vec<String>,
  level: Level,
  live: Arc<Live>,
}

impl Processor {
  fn new(channels: usize, rate: u32, wav: Option<WavSink>) -> Result<Self> {
    Ok(Self {
      channels,
      mono: Vec::new(),
      out: Vec::new(),
      resampler: Resample::new(rate, SAMPLE_RATE)?,
      vad: Vad::default(),
      pending: Vec::new(),
      wav,
      warnings: Vec::new(),
      level: Level::default(),
      live: Arc::default(),
    })
  }

  fn push(&mut self, interleaved: &[f32]) {
    self.mono.clear();
    self.mono.extend(interleaved.chunks_exact(self.channels).map(downmix));
    self.out.clear();
    self.resampler.push(&self.mono, &mut self.out);
    self.emit();
  }

  fn emit(&mut self) {
    if let Some(wav) = &mut self.wav
      && let Err(e) = wav.write(&self.out)
    {
      self.warnings.push(t!("the recording could not be saved: {e}", e = format!("{e:#}")));
      self.wav = None;
    }

    self.level.push(&self.out);
    self.live.level.store(self.level.rms.to_bits(), Ordering::Relaxed);
    self.live.silent.store(self.level.faint >= NO_SOUND, Ordering::Relaxed);
    self.vad.push(&self.out);
    self.live.pause.store(self.vad.pause as u32, Ordering::Relaxed);
    // Whole frames only, so the scores stay in step with the audio.
    self.pending.extend_from_slice(&self.out);
    let mut sofar = self.live.sofar.lock().unwrap();
    let had = sofar.scores.len();
    sofar.scores.extend_from_slice(&self.vad.scores[had..]);
    let whole = (sofar.scores.len() - had) * FRAME;
    sofar.pcm.extend(self.pending.drain(..whole));
  }

  fn finish(mut self) -> Recording {
    self.out.clear();
    self.resampler.finish(&mut self.out);
    self.emit();
    let saved = match self.wav.take().map(WavSink::finalize) {
      Some(Err(e)) => {
        self.warnings.push(t!("the recording could not be saved: {e}", e = format!("{e:#}")));
        false
      }
      done => done.is_some(),
    };

    let mut pcm = mem::take(&mut *self.live.sofar.lock().unwrap()).pcm;
    pcm.append(&mut self.pending);
    let clip = Clip { scores: self.vad.finish(), pcm };
    Recording { clip, saved, warnings: self.warnings }
  }
}

/// A frame of interleaved samples as one; a NaN or infinity (a broken driver) would panic the
/// resampler's FFT, so it is silence.
fn downmix(frame: &[f32]) -> f32 {
  let s = frame.iter().sum::<f32>() / frame.len() as f32;
  if s.is_finite() { s } else { 0.0 }
}

/// The RMS of the last whole [LEVEL_WINDOW], and how long the samples have been faint.
#[derive(Debug, Default)]
struct Level {
  rms: f32,
  faint: usize,
  sum: f64,
  n: usize,
}

impl Level {
  fn push(&mut self, samples: &[f32]) {
    for &s in samples {
      self.sum += f64::from(s * s);
      self.n += 1;
      if self.n == LEVEL_WINDOW {
        self.rms = (self.sum / LEVEL_WINDOW as f64).sqrt() as f32;
        self.faint = if self.rms < FAINT { self.faint + LEVEL_WINDOW } else { 0 };
        (self.sum, self.n) = (0.0, 0);
      }
    }
  }
}

// MARK: Resample

/// Chunk size hint for the FFT resampler; the real input chunk is rounded to fit the ratio.
const CHUNK: usize = 1024;

/// Streaming mono resampler (rubato's FFT one, startup delay trimmed): input in any chunk sizes,
/// and on [finish](Resample::finish) the tail, so the output is as long as the input.
struct Resample {
  /// `None` at the same rate: samples pass through.
  fft: Option<Fft<f32>>,
  ratio: f64,
  pending: Vec<f32>,
  scratch: Vec<f32>,
  /// Output frames of startup delay still to drop.
  delay: usize,
  fed: usize,
  produced: usize,
}

impl Resample {
  fn new(from: u32, to: u32) -> Result<Self> {
    let fft = match from == to {
      true => None,
      false => Some(
        Fft::<f32>::new(from as usize, to as usize, CHUNK, 1, FixedSync::Both)
          .map_err(|e| anyhow!("resampler {from} Hz → {to} Hz: {e}"))?,
      ),
    };

    let delay = fft.as_ref().map_or(0, |f| f.output_delay());
    let scratch = vec![0.0; fft.as_ref().map_or(0, |f| f.output_frames_max())];
    let ratio = f64::from(to) / f64::from(from);
    Ok(Self { fft, ratio, pending: Vec::new(), scratch, delay, fed: 0, produced: 0 })
  }

  /// Appends the resampled samples that are ready to `out`.
  fn push(&mut self, input: &[f32], out: &mut Vec<f32>) {
    let Some(fft) = &mut self.fft else { return out.extend_from_slice(input) };
    self.pending.extend_from_slice(input);
    self.fed += input.len();
    let need = fft.input_frames_next();
    let mut offset = 0;
    while self.pending.len() - offset >= need {
      let n = process_fft(fft, &self.pending[offset..offset + need], &mut self.scratch, None);
      offset += need;
      emit(&self.scratch[..n], &mut self.delay, &mut self.produced, out);
    }

    self.pending.drain(..offset);
  }

  /// The input still buffered and the filter's tail.
  fn finish(&mut self, out: &mut Vec<f32>) {
    let Some(fft) = &mut self.fft else { return };
    let expected = (self.fed as f64 * self.ratio).ceil() as usize;
    let mut partial = self.pending.len();
    self.pending.resize(fft.input_frames_next(), 0.0);

    // The last partial chunk, then silence until the delayed output has caught up.
    while self.produced < expected {
      let indexing = Indexing::new().partial_len(partial);
      let n = process_fft(fft, &self.pending, &mut self.scratch, Some(&indexing));
      emit(&self.scratch[..n], &mut self.delay, &mut self.produced, out);
      partial = 0;
    }

    out.truncate(out.len() - (self.produced - expected));
  }
}

fn process_fft(fft: &mut Fft<f32>, input: &[f32], out: &mut [f32], at: Option<&Indexing>) -> usize {
  let frames = out.len();
  let input = InterleavedSlice::new(input, 1, input.len()).unwrap();
  let mut out = InterleavedSlice::new_mut(out, 1, frames).unwrap();
  fft.process_into_buffer(&input, &mut out, at).expect("buffers sized by the resampler").1
}

fn emit(chunk: &[f32], delay: &mut usize, produced: &mut usize, out: &mut Vec<f32>) {
  let skip = (*delay).min(chunk.len());
  *delay -= skip;
  out.extend_from_slice(&chunk[skip..]);
  *produced += chunk.len() - skip;
}

// MARK: VAD

/// Earshot's frame: 256 samples, 16 ms at 16 kHz.
const FRAME: usize = 256;
/// A frame scoring at least this is speech.
const VOICED: f32 = 0.5;
/// A frame scoring below this is a pause; between the two it is neither: never speech, never cut
/// out. Digital silence scores 0.1–0.3, quiet noise up to 0.4, speech mostly above 0.8.
const PAUSE: f32 = 0.35;
/// A frame scoring below this counts toward the tail's pause after the stop. After a word the
/// scores fall slowly: on a real microphone (1,500 recordings) the silence after speech still
/// scores 0.35–0.5 a few hundred ms on, but below 0.6 within 130 ms in three of four.
const TAIL_QUIET: f32 = 0.6;
/// Speech needs at least this much voiced audio; with less the engine is not called.
const MIN_SPEECH_MS: usize = 150;
/// Silence kept before the first and after the last speech in the engine's input.
const EDGE_MS: usize = 300;
/// Pauses longer than this are shortened in the engine's input to [KEPT_PAUSE_MS], half of it
/// kept on each side.
const LONG_PAUSE_MS: usize = 1000;
const KEPT_PAUSE_MS: usize = 300;
/// The live preview fixes a piece's text at a pause this long, the piece at least [MIN_PIECE_MS]
/// long; past [MAX_PIECE_MS] it takes the longest gap in the speech there is: the piece stays
/// within every model's window, and the text it fixes is never decoded again.
const FIX_PAUSE_MS: usize = 300;
const MIN_PIECE_MS: usize = 2000;
const MAX_PIECE_MS: usize = 10_000;

/// Frames in `ms`, rounded down.
const fn frames(ms: usize) -> usize {
  ms * SAMPLE_RATE as usize / 1000 / FRAME
}

/// Streaming detector: 16 kHz samples in any chunk sizes, one score per frame.
struct Vad {
  detector: Box<Detector>,
  pending: Vec<f32>,
  scores: Vec<f32>,
  /// Frames since the last that was not a pause: speech, or between speech and pause.
  pause: usize,
}

impl Default for Vad {
  fn default() -> Self {
    let (pending, scores) = (Vec::new(), Vec::new());
    Self { detector: Detector::default_boxed(), pending, scores, pause: 0 }
  }
}

impl Vad {
  fn push(&mut self, mut pcm: &[f32]) {
    while !pcm.is_empty() {
      let take = (FRAME - self.pending.len()).min(pcm.len());
      self.pending.extend_from_slice(&pcm[..take]);
      pcm = &pcm[take..];
      if self.pending.len() == FRAME {
        self.score();
      }
    }
  }

  /// All scores; a trailing partial frame is padded with silence, so frame `i` always covers
  /// samples `i * FRAME..`.
  fn finish(mut self) -> Vec<f32> {
    if !self.pending.is_empty() {
      self.pending.resize(FRAME, 0.0);
      self.score();
    }

    self.scores
  }

  fn score(&mut self) {
    // Earshot wants [-1, 1]; resampling can overshoot a full-scale signal a little.
    self.pending.iter_mut().for_each(|s| *s = s.clamp(-1.0, 1.0));
    let score = self.detector.predict_f32(&self.pending);
    self.pause = if score < TAIL_QUIET { self.pause + 1 } else { 0 };
    self.scores.push(score);
    self.pending.clear();
  }
}

/// The meter's [pause](Meter::pause) at every [POLL], with the time, while `pcm` (16 kHz) plays in
/// real time from a 48 kHz device in 512-frame callbacks, drained as a recorder drains it: what the
/// session's tail sees, about 40 ms behind the sound.
#[cfg(test)]
pub fn pauses(pcm: &[f32]) -> Vec<(Duration, Duration)> {
  let (rate, callback) = (48_000, 512);
  let mut device = Vec::new();
  let mut up = Resample::new(SAMPLE_RATE, rate).unwrap();
  up.push(pcm, &mut device);
  up.finish(&mut device);

  let mut down = Resample::new(rate, SAMPLE_RATE).unwrap();
  let (mut vad, mut out, mut fed) = (Vad::default(), Vec::new(), 0);
  let frame_ms = FRAME as u64 * 1000 / u64::from(SAMPLE_RATE);
  let polls = device.len() as u32 / (rate * POLL.as_millis() as u32 / 1000);
  (0..polls)
    .map(|i| {
      let at = POLL * i;
      let delivered = (at.as_millis() as usize * rate as usize / 1000) / callback * callback;
      out.clear();
      down.push(&device[fed..delivered], &mut out);
      fed = delivered;
      vad.push(&out);
      (at, Duration::from_millis(vad.pause as u64 * frame_ms))
    })
    .collect()
}

/// 16 kHz mono audio with its VAD scores, one per [FRAME] (the last frame may be partial).
#[derive(Debug, Clone, Default, PartialEq)]
pub struct Clip {
  pub pcm: Vec<f32>,
  pub scores: Vec<f32>,
}

impl Clip {
  pub fn analyze(pcm: Vec<f32>) -> Self {
    let mut vad = Vad::default();
    vad.push(&pcm);
    Self { scores: vad.finish(), pcm }
  }

  pub fn seconds(&self) -> f64 {
    self.pcm.len() as f64 / f64::from(SAMPLE_RATE)
  }

  pub fn duration_ms(&self) -> i64 {
    self.pcm.len() as i64 * 1000 / i64::from(SAMPLE_RATE)
  }

  fn voiced_frames(&self) -> usize {
    self.scores.iter().filter(|&&s| s >= VOICED).count()
  }

  pub fn has_speech(&self) -> bool {
    self.voiced_frames() >= frames(MIN_SPEECH_MS)
  }

  /// Where the live preview ends a piece of the recording so far and fixes its text, a frame: the
  /// middle of the last pause of [FIX_PAUSE_MS] or more after [MIN_PIECE_MS] that speech follows;
  /// without one past [MAX_PIECE_MS], the middle of the longest run of frames that aren't speech
  /// after [MIN_PIECE_MS], else there.
  pub fn piece_end(&self) -> Option<usize> {
    let (min, n) = (frames(MIN_PIECE_MS), self.scores.len());
    let runs = |below: f32| {
      let mut runs = Vec::new();
      let mut start = None;
      for (i, &score) in self.scores.iter().enumerate().skip(min) {
        match (score < below, start) {
          (true, None) => start = Some(i),
          (false, Some(a)) => {
            runs.push(a..i);
            start = None;
          }
          _ => {}
        }
      }

      runs
    };

    let paused = runs(PAUSE).into_iter().rev().find(|r| r.len() >= frames(FIX_PAUSE_MS));
    if let Some(r) = paused {
      return Some(r.start + r.len() / 2);
    }

    if n < frames(MAX_PIECE_MS) {
      return None;
    }

    let gap = runs(VOICED).into_iter().max_by_key(|r| r.len());
    Some(gap.map_or(frames(MAX_PIECE_MS), |r| r.start + r.len() / 2))
  }

  /// Where a meeting's track is cut while it records, this clip being what is written of it past
  /// the last cut, a sample: in the first pause of `pause_ms` or more, at its middle or
  /// [EDGE_MS] before the speech after it, whichever is later, once that is `min_ms` in, or a
  /// second in with no speech before it ([Clip::has_speech]). A pause at the end counts as one
  /// that goes on; the last frame does only when whole, as a partial one is padded with silence.
  pub fn pause_cut(&self, min_ms: usize, pause_ms: usize) -> Option<usize> {
    let n = self.pcm.len() / FRAME;
    let (min, pause, edge, second) =
      (frames(min_ms), frames(pause_ms), frames(EDGE_MS), frames(1000));
    let (mut voiced, mut start) = (0, None);
    for i in 0..=n {
      let score = self.scores.get(i).copied().filter(|_| i < n);
      match (score.is_some_and(|s| s < PAUSE), start) {
        (true, None) => start = Some((i, voiced)),
        (false, Some((a, before))) => {
          start = None;
          let cut = ((a + i) / 2).max(i.saturating_sub(edge));
          let speech = before >= frames(MIN_SPEECH_MS);
          if i - a >= pause && (cut >= min || !speech && cut >= second) {
            return Some(cut * FRAME);
          }
        }
        _ => {}
      }

      voiced += usize::from(score.is_some_and(|s| s >= VOICED));
    }

    None
  }

  /// The clip before frame `frame`, and the one from it on.
  pub fn split_at(mut self, frame: usize) -> (Clip, Clip) {
    let frame = frame.min(self.scores.len());
    let pcm = self.pcm.split_off((frame * FRAME).min(self.pcm.len()));
    let scores = self.scores.split_off(frame);
    (self, Clip { pcm, scores })
  }

  /// What the engine gets: `None` without speech, else the clip with silent edges trimmed to
  /// [EDGE_MS] and long pauses shortened. Only whole pause frames are cut, so the scores stay in
  /// step with the audio; the recording on disk keeps everything.
  pub fn engine_input(&self) -> Option<Clip> {
    if !self.has_speech() {
      return None;
    }

    let n = self.scores.len();
    let (edge, long, kept) = (frames(EDGE_MS), frames(LONG_PAUSE_MS), frames(KEPT_PAUSE_MS));
    let mut cut = Vec::new();
    let mut start = None;
    for i in 0..=n {
      let pause = self.scores.get(i).is_some_and(|&s| s < PAUSE);
      match (pause, start) {
        (true, None) => start = Some(i),
        (false, Some(a)) => {
          start = None;
          let len = i - a;
          if a == 0 && len > edge {
            cut.push(0..i - edge);
          } else if i == n && len > edge {
            cut.push(a + edge..n);
          } else if a > 0 && i < n && len > long {
            cut.push(a + kept / 2..i - (kept - kept / 2));
          }
        }
        _ => {}
      }
    }

    let sample = |frame: usize| (frame * FRAME).min(self.pcm.len());
    let mut out = Clip::default();
    let mut from = 0;
    for range in cut.into_iter().chain(std::iter::once(n..n)) {
      out.pcm.extend_from_slice(&self.pcm[sample(from)..sample(range.start)]);
      out.scores.extend_from_slice(&self.scores[from..range.start]);
      from = range.end;
    }

    Some(out)
  }
}

// MARK: WAV

/// Any PCM WAV (integer or float, any channels and rate) as 16 kHz mono in [-1, 1].
pub fn read_wav(path: &Path) -> Result<Vec<f32>> {
  let mut reader = WavReader::open(path).with_context(|| format!("open {}", path.display()))?;
  let spec = reader.spec();
  let samples: Vec<f32> = match spec.sample_format {
    hound::SampleFormat::Float => reader.samples::<f32>().collect::<Result<_, _>>()?,
    hound::SampleFormat::Int => {
      let scale = 1.0 / (1u64 << (spec.bits_per_sample - 1)) as f32;
      reader.samples::<i32>().map(|s| s.map(|s| s as f32 * scale)).collect::<Result<_, _>>()?
    }
  };

  let mono: Vec<f32> = samples.chunks_exact(spec.channels.max(1) as usize).map(downmix).collect();
  let mut resampler = Resample::new(spec.sample_rate, SAMPLE_RATE)?;
  let mut pcm = Vec::new();
  resampler.push(&mono, &mut pcm);
  resampler.finish(&mut pcm);
  Ok(pcm)
}

/// Up to `len` samples of a recording's file ([SPEC]) from sample `from`, and how many it holds.
pub fn read_part(path: &Path, from: u64, len: usize) -> Result<(Vec<f32>, u64)> {
  let mut reader = WavReader::open(path).with_context(|| format!("open {}", path.display()))?;
  ensure!(reader.spec() == SPEC, "{} is not a recording's file", path.display());
  let total = u64::from(reader.len());
  reader.seek(from.min(total) as u32)?;
  let samples = reader.samples::<i16>().take(len).map(|s| s.map(|s| f32::from(s) / 32768.0));
  Ok((samples.collect::<Result<_, _>>()?, total))
}

/// A recording's: 16 kHz mono 16-bit.
const SPEC: WavSpec = WavSpec {
  channels: 1,
  sample_rate: SAMPLE_RATE,
  bits_per_sample: 16,
  sample_format: hound::SampleFormat::Int,
};
/// The header hound writes for [SPEC]: the data's size at 40, the file's less 8 at 4.
const HEADER: usize = 44;
/// Silence is written this many samples at a time: an hour's gap is no hour in memory.
const SILENCE: u64 = SAMPLE_RATE as u64;
/// The most samples a recording's file holds: a WAV's sizes are 32-bit, which hound wraps past.
const MAX_SAMPLES: u64 = (u32::MAX as u64 - (HEADER as u64 - 8)) / 2;

/// The streaming writer of a recording ([SPEC]). The header is on the disk from the start and
/// rewritten with every write, so a killed process leaves a readable file.
pub struct WavSink {
  wav: WavWriter<BufWriter<File>>,
  /// The same file, for [WavSink::sync].
  file: File,
  /// [MAX_SAMPLES], fewer in a test.
  max: u64,
}

impl WavSink {
  /// A new file, never over an existing one, and its folder.
  pub fn create(path: &Path) -> Result<Self> {
    fs::create_dir_all(path.parent().unwrap())?;
    let file = File::create_new(path).with_context(|| format!("create {}", path.display()))?;
    let sync = file.try_clone()?;
    let mut wav = WavWriter::new(BufWriter::new(file), SPEC)?;
    wav.flush()?;
    Ok(Self { wav, file: sync, max: MAX_SAMPLES })
  }

  pub fn write(&mut self, pcm: &[f32]) -> Result<()> {
    self.room(pcm.len() as u64)?;
    for &s in pcm {
      // `as` saturates, and makes a NaN 0.
      self.wav.write_sample((s.clamp(-1.0, 1.0) * f32::from(i16::MAX)).round() as i16)?;
    }

    self.wav.flush()?;
    Ok(())
  }

  /// `n` samples of silence.
  pub fn write_silence(&mut self, n: u64) -> Result<()> {
    self.room(n)?;
    let mut left = n;
    while left > 0 {
      let chunk = left.min(SILENCE);
      let mut zeros = self.wav.get_i16_writer(chunk as u32);
      for _ in 0..chunk {
        zeros.write_sample(0i16);
      }

      zeros.flush()?;
      left -= chunk;
    }

    self.wav.flush()?;
    Ok(())
  }

  /// Room for `n` samples more: a full file takes none (37 hours at 16 kHz), and its header stays
  /// true.
  fn room(&self, n: u64) -> Result<()> {
    let hours = MAX_SAMPLES / u64::from(SAMPLE_RATE) / 3600;
    ensure!(
      u64::from(self.wav.len()) + n <= self.max,
      "the file is full: a WAV holds {hours} hours"
    );
    Ok(())
  }

  /// What was written, on the disk.
  pub fn sync(&self) -> Result<()> {
    Ok(self.file.sync_data()?)
  }

  pub fn finalize(self) -> Result<()> {
    Ok(self.wav.finalize()?)
  }

  /// A file a crash left: the sizes in its header from the file's, the samples that reached the
  /// disk; how many. One without a whole header is an empty one.
  pub fn repair(path: &Path) -> Result<u64> {
    let open = File::options().read(true).write(true).open(path);
    let mut file = open.with_context(|| format!("open {}", path.display()))?;
    if file.metadata()?.len() < HEADER as u64 {
      file.set_len(0)?;
      WavWriter::new(BufWriter::new(&mut file), SPEC)?.finalize()?;
      file.sync_all()?;
      return Ok(0);
    }

    let mut header = [0; HEADER];
    file.read_exact(&mut header).with_context(|| format!("read {}", path.display()))?;
    let ours = &header[..4] == b"RIFF" && &header[8..12] == b"WAVE" && &header[36..40] == b"data";
    ensure!(ours, "{} is not a recording's file", path.display());
    // Whole samples, and no more than the header can say.
    let data = (file.metadata()?.len() - HEADER as u64) & !1;
    let data = data.min(u64::from(u32::MAX) - HEADER as u64);
    file.set_len(HEADER as u64 + data)?;
    for (at, size) in [(4, data + HEADER as u64 - 8), (40, data)] {
      file.seek(SeekFrom::Start(at))?;
      file.write_all(&(size as u32).to_le_bytes())?;
    }

    file.sync_all()?;
    Ok(data / 2)
  }
}

// MARK: Playback

/// A recording played on the default output through cpal, resampled to the output's rate (the
/// same path on every system); dropping it stops it.
pub struct Playback {
  play: Arc<Play>,
  _stream: cpal::Stream,
}

struct Play {
  done: AtomicBool,
  error: OnceLock<String>,
  ended: Mutex<Option<Box<dyn FnOnce() + Send>>>,
}

impl Play {
  /// Played to its end, or failed: `ended` runs once, on the audio thread.
  fn end(&self, error: Option<String>) {
    if self.done.load(Ordering::Acquire) {
      return;
    }

    if let Some(e) = error {
      warn!("playback: {e}");
      let _ = self.error.set(e);
    }

    if !self.done.swap(true, Ordering::AcqRel)
      && let Some(ended) = self.ended.lock().unwrap().take()
    {
      ended();
    }
  }
}

impl Playback {
  /// `ended` runs when it has played to its end or could not play ([error](Playback::error)),
  /// not when it is stopped.
  pub fn start(path: &Path, ended: impl FnOnce() + Send + 'static) -> Result<Self> {
    let pcm = read_wav(path)?;
    let device = host().default_output_device().context("no speakers")?;
    let supported = device.default_output_config().context("output format")?;
    let config = supported.config();
    let mut resampler = Resample::new(SAMPLE_RATE, config.sample_rate)?;
    let mut out = Vec::new();
    resampler.push(&pcm, &mut out);
    resampler.finish(&mut out);

    let ended: Box<dyn FnOnce() + Send> = Box::new(ended);
    let play = Arc::new(Play {
      done: AtomicBool::new(false),
      error: OnceLock::new(),
      ended: Mutex::new(Some(ended)),
    });
    let format = supported.sample_format();
    let stream = by_format!(format, output(&device, config, out, play.clone()))?;
    stream.play().context("start the output stream")?;
    Ok(Self { play, _stream: stream })
  }

  /// Not done yet.
  pub fn playing(&self) -> bool {
    !self.play.done.load(Ordering::Acquire)
  }

  /// Why it could not play, once it is done.
  pub fn error(&self) -> Option<String> {
    self.play.error.get().cloned()
  }
}

/// The callback runs on the audio thread: each sample to every channel, then silence.
fn output<T: SizedSample + FromSample<f32>>(
  device: &cpal::Device,
  config: cpal::StreamConfig,
  pcm: Vec<f32>,
  play: Arc<Play>,
) -> Result<cpal::Stream> {
  let (channels, rate) = (config.channels as usize, config.sample_rate as usize);
  let failed = play.clone();
  let mut at = 0;
  // Written is not heard yet: it ends once the device's clock passes when the last sample plays, so
  // that stopping it cuts nothing queued; a backend without that clock, a second later.
  let mut last: Option<cpal::StreamInstant> = None;
  let stream = device.build_output_stream(
    config,
    move |out: &mut [T], info: &cpal::OutputCallbackInfo| {
      let start = at;
      for frame in out.chunks_mut(channels) {
        frame.fill(T::from_sample(pcm.get(at).copied().unwrap_or(0.0)));
        at += 1;
      }

      let time = info.timestamp();
      if last.is_none() && at >= pcm.len() {
        let before = Duration::from_secs_f64(pcm.len().saturating_sub(start) as f64 / rate as f64);
        last = time.playback.checked_add(before);
      }

      let heard = last.is_some_and(|t| time.callback.checked_duration_since(t).is_some());
      if heard || at >= pcm.len() + rate {
        play.end(None);
      }
    },
    move |e: cpal::Error| match e.kind() {
      cpal::ErrorKind::Xrun | cpal::ErrorKind::DeviceChanged | cpal::ErrorKind::RealtimeDenied => {
        debug!("output: {e}")
      }
      _ => failed.end(Some(e.to_string())),
    },
    None,
  )?;
  Ok(stream)
}

#[cfg(test)]
mod tests {
  use std::f32::consts::TAU;

  use super::*;
  use crate::testing::{TempDir, fixture_pcm, poll, tone, write_wav};

  fn sine(rate: u32, seconds: f32) -> Vec<f32> {
    let n = (rate as f32 * seconds) as usize;
    (0..n).map(|i| (TAU * 440.0 * i as f32 / rate as f32).sin() * 0.5).collect()
  }

  #[test]
  fn resampling_keeps_duration_and_pitch() {
    // Down to 16 kHz for recordings, up to the output's rate for playback.
    let pairs = [16_000, 22_050, 44_100, 48_000].map(|r| (r, SAMPLE_RATE));
    for (from, to) in pairs.into_iter().chain([(SAMPLE_RATE, 44_100), (SAMPLE_RATE, 48_000)]) {
      let mut r = Resample::new(from, to).unwrap();
      let mut out = Vec::new();
      for chunk in sine(from, 2.0).chunks(441) {
        r.push(chunk, &mut out);
      }

      r.finish(&mut out);
      let at = |secs: f32| (secs * to as f32) as usize;
      assert!(out.len().abs_diff(at(2.0)) <= 1, "{from} → {to} Hz: {} samples", out.len());
      // 440 Hz crosses zero 880 times a second; the edges, where the filter rings, are left out.
      let mid = &out[at(0.1)..at(1.9)];
      let crossings = mid.windows(2).filter(|w| (w[0] < 0.0) != (w[1] < 0.0)).count();
      assert!(crossings.abs_diff(1_584) <= 4, "{from} → {to} Hz: {crossings} crossings");
      let peak = mid.iter().fold(0.0f32, |m, s| m.max(s.abs()));
      assert!((peak - 0.5).abs() < 0.02, "{from} → {to} Hz: peak {peak}");
    }
  }

  /// Automatic's pick by the devices' transports, which one is the system default, and the lid.
  #[test]
  fn automatic_takes_usb_then_built_in_then_wired_then_bluetooth() {
    use Transport::*;

    let devices = |list: &[(Transport, bool)]| -> Vec<Device> {
      let device = |(i, &(transport, default)): (usize, &(Transport, bool))| Device {
        id: Some(format!("d{i}")),
        name: format!("d{i}"),
        default,
        transport,
      };
      list.iter().enumerate().map(device).collect()
    };
    let cases = [
      // A USB one first, over a built-in default; the built-in one over a wired or other one.
      (&[(BuiltIn, true), (Usb, false)][..], false, Auto::Device(1)),
      (&[(Usb, true), (BuiltIn, false)], false, Auto::Device(0)),
      (&[(Unknown, true), (BuiltIn, false)], false, Auto::Device(1)),
      (&[(Other, true), (Unknown, false), (Usb, false)], false, Auto::Device(2)),
      (&[(Bluetooth, true), (Other, false), (BuiltIn, false)], false, Auto::Device(2)),
      // A closed lid: not the built-in one; with no other but virtual ones none when it is the
      // system's input, else the system's (a virtual one may pass a real microphone on).
      (&[(BuiltIn, true), (Other, false)], true, Auto::Device(1)),
      (&[(BuiltIn, true), (Bluetooth, false)], true, Auto::Device(1)),
      (&[(BuiltIn, true)], true, Auto::Nothing),
      (&[(BuiltIn, true), (Virtual, false)], true, Auto::Nothing),
      (&[(Virtual, true), (BuiltIn, false)], true, Auto::System),
      // Bluetooth only when nothing else is there; a virtual one never, but with only those the
      // system's.
      (&[(Bluetooth, true), (Unknown, false)], false, Auto::Device(1)),
      (&[(Virtual, true), (Bluetooth, false)], false, Auto::Device(1)),
      (&[(Bluetooth, true), (Virtual, false)], false, Auto::Device(0)),
      (&[(Virtual, true), (BuiltIn, false)], false, Auto::Device(1)),
      (&[(Virtual, true)], false, Auto::System),
      (&[(Virtual, false), (Virtual, true)], true, Auto::System),
      // Within a rank the system's input, else the first listed.
      (&[(Usb, false), (Usb, true)], false, Auto::Device(1)),
      (&[(Other, false), (Unknown, true)], false, Auto::Device(1)),
      (&[(Bluetooth, false), (Bluetooth, true)], false, Auto::Device(1)),
      (&[(Virtual, true), (Usb, false), (Usb, false)], false, Auto::Device(1)),
      // No listed default (ALSA's, where every transport is unknown), or nothing at all: the
      // system's.
      (&[(Unknown, false), (Unknown, false)], false, Auto::System),
      (&[(Usb, false), (Bluetooth, false)], false, Auto::System),
      (&[], false, Auto::System),
    ];
    for (list, lid_closed, want) in cases {
      assert_eq!(automatic(&devices(list), lid_closed), want, "{list:?}, lid closed: {lid_closed}");
    }
  }

  /// What records for each setting: a chosen one that isn't connected gives way to the system's
  /// input, not to Automatic's pick.
  #[test]
  fn a_chosen_mic_not_connected_gives_way_to_the_systems() {
    let device = |name: &str, default, transport| {
      let (id, name) = (Some(name.to_lowercase()), name.into());
      Device { id, name, default, transport }
    };
    let devices = [
      device("MacBook Pro Microphone", true, Transport::BuiltIn),
      device("RØDE PodMic USB", false, Transport::Usb),
    ];
    let chosen =
      |id: &str, name: &str| Microphone::Device(Choice { id: Some(id.into()), name: name.into() });
    let missing = chosen("wh-1000xm5", "WH-1000XM5");
    let cases = [
      (Microphone::Automatic, Auto::Device(1)),
      (Microphone::System, Auto::Device(0)),
      (chosen("røde podmic usb", "RØDE PodMic USB"), Auto::Device(1)),
      // By its ID once renamed; by its name when the ID is gone.
      (chosen("røde podmic usb", "PodMic"), Auto::Device(1)),
      (chosen("gone", "RØDE PodMic USB"), Auto::Device(1)),
      (missing.clone(), Auto::Device(0)),
    ];
    for (mic, want) in cases {
      assert_eq!(in_use(&devices, &mic, false), want, "{mic:?}");
    }

    // The system's as it is when none of the listed is it (ALSA's), or none is listed but the
    // system has one apart (ALSA's `default`); none when there is no input at all.
    let alsa = [Device { default: false, ..devices[1].clone() }];
    assert_eq!(in_use(&alsa, &missing, false), Auto::System);
    assert_eq!((system_input(&[], true), system_input(&[], false)), (Auto::System, Auto::Nothing));
    assert_eq!(in_use(&[], &missing, false), system_input(&[], cfg!(target_os = "linux")));
  }

  /// A chosen one that did not open warns, naming the one in its place; one not connected only
  /// logs, as the menu and the settings tell it, and the errors with none in its place say why.
  #[test]
  fn only_a_chosen_mic_that_did_not_open_warns() {
    let failed = GaveWay::Failed("WH-1000XM5".into(), "busy".into());
    let want = r#"could not open the microphone "WH-1000XM5": busy; using "RØDE PodMic USB""#;
    assert_eq!(failed.warning("RØDE PodMic USB").as_deref(), Some(want));
    let missing = GaveWay::NotConnected("WH-1000XM5".into());
    assert_eq!(missing.warning("RØDE PodMic USB"), None);
    assert_eq!(missing.to_string(), r#"the microphone "WH-1000XM5" is not connected"#);
  }

  /// A chosen one that fails gives way to the system's input, unless it is that one: found by its
  /// ID, or by its name under a stale one, it is opened once and stops the dictation with its
  /// error, as System Default would.
  #[test]
  fn a_chosen_mic_that_is_the_systems_and_fails_stops() {
    let input = |id: &'static str, name: &str| Input {
      id: Some(id.into()),
      name: name.into(),
      transport: Transport::Unknown,
      device: id,
    };
    let all = || vec![input("mac", "MacBook Pro Microphone"), input("rode", "RØDE PodMic USB")];
    // The RØDE is busy: what records and its warning, or the error; the devices opened.
    let run = |default: usize, id: &str, name: &str| {
      let mic = Microphone::Device(Choice { id: Some(id.into()), name: name.into() });
      let tried = std::cell::RefCell::new(Vec::new());
      let open = |d: &&'static str| {
        tried.borrow_mut().push(*d);
        match *d {
          "rode" => bail!("busy"),
          _ => Ok(()),
        }
      };
      let got = open_input(&mic, all().into_iter().nth(default), all, Ok, open);
      let got = got.map(|(name, (), warning)| (name, warning)).map_err(|e| format!("{e:#}"));
      (got, tried.into_inner())
    };

    let busy = r#"could not open the microphone "RØDE PodMic USB": busy"#;
    let warning = format!(r#"{busy}; using "MacBook Pro Microphone""#);
    let used = Ok(("MacBook Pro Microphone".into(), Some(warning)));
    let both = "the microphone \"WH-1000XM5\" is not connected, and the default microphone \
      \"RØDE PodMic USB\" failed too: busy";
    let cases = [
      (1, "rode", "RØDE PodMic USB", Err(busy.into()), vec!["rode"]),
      (1, "gone", "RØDE PodMic USB", Err(busy.into()), vec!["rode"]),
      (0, "rode", "RØDE PodMic USB", used, vec!["rode", "mac"]),
      // Not connected, and the system's input busy.
      (1, "wh", "WH-1000XM5", Err(both.into()), vec!["rode"]),
    ];
    for (default, id, name, want, tried) in cases {
      assert_eq!(run(default, id, name), (want, tried), "{id:?} {name:?}, default {default}");
    }
  }

  /// A chosen microphone that failed to open, the system's in its place, isn't opened again at
  /// each look at the devices while it is there, only once it was unplugged and is back; a new
  /// system input counts all the same.
  #[test]
  fn a_chosen_mic_that_failed_is_not_tried_at_each_look() {
    let named = |name: &str| Some((name.to_owned(), Some(name.to_lowercase())));
    let system = |name: &'static str| move || named(name);
    let mac = named("MacBook").unwrap();
    let mut failed = named("RØDE");
    assert!(!reopens(named("RØDE"), &mac, &mut failed, system("MacBook")), "it would fail again");
    assert!(reopens(named("RØDE"), &mac, &mut failed, system("AirPods")), "another system input");
    assert_eq!(failed, named("RØDE"));
    assert!(!reopens(named("MacBook"), &mac, &mut failed, system("MacBook")), "unplugged");
    assert_eq!(failed, None);
    assert!(reopens(named("RØDE"), &mac, &mut failed, system("MacBook")), "back: tried again");

    // One that opened: only another device than it counts.
    let rode = named("RØDE").unwrap();
    assert!(!reopens(named("RØDE"), &rode, &mut None, system("MacBook")));
    assert!(reopens(named("MacBook"), &rode, &mut None, system("MacBook")));
    assert!(!reopens(None, &rode, &mut None, system("MacBook")), "none: it stays");
  }

  #[test]
  fn alsa_lists_one_pcm_per_capture_device() {
    fn listed<'a>(pcms: &[&'a str]) -> Vec<&'a str> {
      cards(pcms, &[]).into_iter().map(|i| pcms[i]).collect()
    }

    // A laptop with PipeWire, a webcam and two of the same USB microphone: ALSA's hints for
    // capture (`arecord -L`), then cpal's own by index.
    let pcms = [
      "null",
      "lavrate",
      "samplerate",
      "speexrate",
      "jack",
      "oss",
      "pipewire",
      "pulse",
      "upmix",
      "vdownmix",
      "default",
      "hw:CARD=PCH,DEV=0",
      "plughw:CARD=PCH,DEV=0",
      "hw:CARD=PCH,DEV=6",
      "plughw:CARD=PCH,DEV=6",
      "sysdefault:CARD=PCH",
      "front:CARD=PCH,DEV=0",
      "dsnoop:CARD=PCH,DEV=0",
      "hw:CARD=Webcam,DEV=0",
      "plughw:CARD=Webcam,DEV=0",
      "sysdefault:CARD=Webcam",
      "front:CARD=Webcam,DEV=0",
      "dsnoop:CARD=Webcam,DEV=0",
      "usbstream:CARD=Webcam",
      "plughw:CARD=Device,DEV=0",
      "sysdefault:CARD=Device",
      "dsnoop:CARD=Device,DEV=0",
      "plughw:CARD=Device_1,DEV=0",
      "sysdefault:CARD=Device_1",
      "front:CARD=Device_1,DEV=0",
      "hw:CARD=0,DEV=0",
      "plughw:CARD=0,DEV=0",
      "hw:CARD=1,DEV=0",
      "plughw:CARD=1,DEV=0",
    ];
    // The built-in microphones on the card's device 6 stay: only `plughw:` has them.
    let defaults = ["PCH", "Webcam", "Device", "Device_1"].map(|c| format!("sysdefault:CARD={c}"));
    let mut expected = defaults.to_vec();
    expected.insert(0, "plughw:CARD=PCH,DEV=6".into());
    assert_eq!(listed(&pcms), expected);

    // No default for a card, no hints at all: its front, else its plug by index.
    let pcms = ["null", "plughw:CARD=Mic,DEV=0", "front:CARD=Mic,DEV=0", "dsnoop:CARD=Mic,DEV=0"];
    assert_eq!(listed(&pcms), ["front:CARD=Mic,DEV=0"]);
    let pcms = ["hw:CARD=0,DEV=0", "plughw:CARD=0,DEV=0", "plughw:CARD=0,DEV=2", "plughw:1,0"];
    let devices = ["plughw:CARD=0,DEV=0", "plughw:CARD=0,DEV=2", "plughw:1,0"];
    assert_eq!(listed(&pcms), devices);
    assert!(listed(&["null", "default", "pipewire", "pulse", "jack", "oss", ""]).is_empty());

    // With the cards' IDs, one by index is the same card: a card ALSA has no hints for stays.
    let ids = [("0", "PCH"), ("2", "Mic")].map(|(i, id)| (i.to_owned(), id.to_owned()));
    let pcms = ["sysdefault:CARD=PCH", "plughw:0,0", "plughw:2,0"];
    let got: Vec<_> = cards(&pcms, &ids).into_iter().map(|i| pcms[i]).collect();
    assert_eq!(got, ["sysdefault:CARD=PCH", "plughw:2,0"]);
  }

  #[test]
  fn every_pcm_format_has_its_sample_type() {
    fn format<T: SizedSample>() -> Result<SampleFormat> {
      Ok(T::FORMAT)
    }

    use SampleFormat::*;
    for f in [I8, I16, I24, I32, I64, U8, U16, U24, U32, U64, F32, F64] {
      assert_eq!(by_format!(f, format()).unwrap(), f);
    }

    assert!(by_format!(DsdU8, format()).is_err());
    let (mut inlet, mut outlet) = pipe(2, 2);
    inlet.put(&[i32::MIN, 0, 1 << 30, 0]);
    let mut got = Vec::new();
    outlet.drain(&mut got);
    assert_eq!(got, [-1.0, 0.0, 0.5, 0.0]);
  }

  #[test]
  fn processor_downmixes_resamples_and_saves() {
    let dir = TempDir::new("processor");
    let path = dir.path().join("p.wav");
    let mut p = Processor::new(2, 48_000, Some(WavSink::create(&path).unwrap())).unwrap();
    let mut stereo: Vec<f32> = sine(48_000, 1.0).iter().flat_map(|&s| [s, s]).collect();
    stereo[1_000] = f32::NAN;
    for chunk in stereo.chunks(1_000) {
      p.push(chunk);
    }

    assert!((p.level.rms - 0.5 / 2f32.sqrt()).abs() < 0.01, "level {}", p.level.rms);
    let rec = p.finish();
    assert!(rec.saved && rec.warnings.is_empty(), "{:?}", rec.warnings);
    assert!(rec.clip.pcm.len().abs_diff(16_000) <= 1, "{} samples", rec.clip.pcm.len());
    assert_eq!(rec.clip.scores.len(), rec.clip.pcm.len().div_ceil(FRAME));
    assert_eq!(read_wav(&path).unwrap().len(), rec.clip.pcm.len());
  }

  #[test]
  fn a_faint_signal_is_silent_after_seconds_and_sound_ends_it() {
    let mut level = Level::default();
    level.push(&tone(1.5, 5e-5)); // dither under −80 dBFS
    assert!(level.faint < NO_SOUND, "a pause");
    level.push(&vec![0.0; SAMPLE_RATE as usize]);
    assert!(level.faint >= NO_SOUND);
    level.push(&tone(0.1, 1.4e-3)); // a quiet room, −60 dBFS
    assert_eq!(level.faint, 0);
  }

  #[test]
  fn a_device_error_ends_the_recording_and_keeps_the_audio() {
    let dir = TempDir::new("recorder");
    let mic = dir.path().join("mic.wav");
    let spec = WavSpec {
      channels: 2,
      sample_rate: 44_100,
      bits_per_sample: 16,
      sample_format: hound::SampleFormat::Int,
    };
    let mut w = WavWriter::create(&mic, spec).unwrap();
    sine(44_100, 5.0).iter().for_each(|&s| w.write_sample((s * 32_767.0) as i16).unwrap());
    w.finalize().unwrap();

    let path = dir.path().join("day/rec.wav");
    let recorder = Recorder::start(&Source::File(mic), Some(&path)).unwrap();
    assert!(recorder.device().contains("mic.wav"), "{}", recorder.device());
    let meter = recorder.meter();
    while meter.level() < 0.3 {
      thread::sleep(Duration::from_millis(5));
    }

    // The file's first samples come with the fake microphone's first poll.
    let started = recorder.started_in().unwrap();
    assert!(started < Duration::from_millis(500), "{started:?}");
    let _ = recorder.failure.set("The requested device is not available".into());
    let failure = recorder.failures().recv_timeout(Duration::from_secs(10)).unwrap();
    assert!(failure.contains("not available"));
    let rec = recorder.stop().unwrap();
    assert!(rec.saved && rec.clip.pcm.iter().any(|s| s.abs() > 0.4));
    assert_eq!(rec.warnings, ["the recording stopped: The requested device is not available"]);
    assert_eq!(read_wav(&path).unwrap().len(), rec.clip.pcm.len());
  }

  /// Noise without a period, 16 kHz: where a recording is in it tells where it came from.
  fn noise(seconds: f64) -> Vec<f32> {
    let mut x = 1u32;
    let mut next = || {
      x ^= x << 13;
      x ^= x >> 17;
      x ^= x << 5;
      (x as f32 / u32::MAX as f32 - 0.5) * 0.8
    };
    (0..(seconds * f64::from(SAMPLE_RATE)) as usize).map(|_| next()).collect()
  }

  /// Where `part` is in `whole`, sample for sample, from `from` on.
  fn find(whole: &[f32], part: &[f32], from: usize) -> Option<usize> {
    whole.get(from..)?.windows(part.len()).position(|w| w == part).map(|i| from + i)
  }

  /// A fake microphone of [noise] in `dir`, and what a recording reads of it.
  fn noise_mic(dir: &TempDir, name: &str) -> (PathBuf, Vec<f32>) {
    let mic = dir.path().join(name);
    write_wav(&mic, &noise(5.0));
    let pcm = read_wav(&mic).unwrap();
    (mic, pcm)
  }

  /// A dictation through a Tee records the source as a direct one does, from where the Tee is in
  /// it, and hears it at once; two in a row share the one open.
  #[test]
  fn a_dictation_through_a_tee_records_what_a_direct_one_does() {
    let dir = TempDir::new("tee");
    let (mic, file) = noise_mic(&dir, "mic.wav");
    let record = |source: &Source| {
      let recorder = Recorder::start(source, None).unwrap();
      thread::sleep(Duration::from_millis(400));
      let started = recorder.started_in().unwrap();
      assert!(!recorder.shared() || recorder.device().contains("mic.wav"), "{}", recorder.device());
      (recorder.stop().unwrap().clip.pcm, started)
    };

    let (direct, _) = record(&Source::File(mic.clone()));
    assert_eq!(find(&file, &direct, 0), Some(0));
    let tee = Tee::start(Source::File(mic)).unwrap();
    thread::sleep(Duration::from_millis(300));
    for _ in 0..2 {
      let (shared, started) = record(&Source::Shared(tee.clone()));
      let at = find(&file, &shared, 0).expect("the file's samples");
      assert!(at >= 4_000, "where the Tee is: {at}");
      assert!(started < Duration::from_millis(100), "{started:?}");
      assert!(shared.len().abs_diff(direct.len()) < 3_200, "{} vs {}", shared.len(), direct.len());
    }

    assert_eq!(tee.opened().streams, 1);
  }

  /// A Tee's blocks follow one another and end about when they are handed on; a failed source is
  /// opened again at once (a new stream) and a dictation through it goes on; another file opens
  /// again, the same one doesn't; a source that moved opens again with no error.
  #[test]
  fn a_tee_opens_its_source_again_and_a_dictation_goes_on() {
    let dir = TempDir::new("tee-fail");
    let (mic, file) = noise_mic(&dir, "mic.wav");
    let (other, _) = noise_mic(&dir, "other.wav");
    let tee = Tee::start(Source::File(mic.clone())).unwrap();
    let blocks = Arc::new(Mutex::new(Vec::new()));
    let seen = blocks.clone();
    let _subscription = tee.subscribe(move |b| {
      let start = b.end - Duration::from_secs_f64(b.pcm.len() as f64 / f64::from(SAMPLE_RATE));
      seen.lock().unwrap().push((start, b.end, b.stream, Instant::now()));
    });
    let recorder = Recorder::start(&Source::Shared(tee.clone()), None).unwrap();
    thread::sleep(Duration::from_millis(300));
    tee.fail("The requested device is not available");
    poll("the reopen", Duration::from_secs(5), || (tee.opened().streams == 2).then_some(()));
    thread::sleep(Duration::from_millis(300));
    let rec = recorder.stop().unwrap();
    assert!(rec.warnings.is_empty(), "{:?}", rec.warnings);
    // The file from its start again after the reopen.
    let again = find(&rec.clip.pcm, &file[..1_600], 3_200).expect("the file again");
    assert!(rec.clip.pcm.len() - again > 3_200, "{again} of {}", rec.clip.pcm.len());

    let blocks = blocks.lock().unwrap().clone();
    let first = blocks.iter().filter(|b| b.2 == 1).collect::<Vec<_>>();
    for pair in first.windows(2) {
      let gap = pair[1].0.duration_since(pair[0].1).as_secs_f64() * 1000.0;
      assert!(gap.abs() < 30.0, "a gap of {gap} ms in one stream");
    }

    for &(_, end, _, handed) in &blocks {
      assert!(handed.duration_since(end) < Duration::from_millis(30), "{:?}", handed - end);
    }

    assert!(blocks.iter().any(|b| b.2 == 2), "the new stream's blocks");
    tee.reopen(Source::File(mic));
    thread::sleep(Duration::from_millis(100));
    assert_eq!(tee.opened().streams, 2, "the same file stays open");
    tee.reopen(Source::File(other));
    poll("another file", Duration::from_secs(5), || (tee.opened().streams == 3).then_some(()));
    assert!(tee.opened().device.contains("other.wav"), "{}", tee.opened().device);
    tee.move_on();
    poll("the move", Duration::from_secs(5), || (tee.opened().streams == 4).then_some(()));
    assert_eq!(tee.opened().error, None);
  }

  /// A source that fails as soon as it opened again waits [RETRY] for the next try, and so on; one
  /// that ran that long is opened again at once.
  #[test]
  fn a_source_that_keeps_failing_is_tried_once_a_second() {
    let dir = TempDir::new("tee-fail-again");
    let (mic, _) = noise_mic(&dir, "mic.wav");
    let tee = Tee::start(Source::File(mic)).unwrap();
    let reopened = |streams: u64| {
      let at = Instant::now();
      poll("the reopen", Duration::from_secs(5), || {
        (tee.opened().streams == streams).then_some(())
      });
      at.elapsed()
    };
    let soon = RETRY / 2;
    tee.fail("gone");
    assert!(reopened(2) < soon, "at once the first time");
    for streams in [3, 4] {
      tee.fail("gone again");
      let took = reopened(streams);
      assert!(took >= RETRY - Duration::from_millis(50), "stream {streams} after {took:?}");
    }

    thread::sleep(RETRY);
    tee.fail("gone after a while");
    assert!(reopened(5) < soon, "at once after a stream that ran");
  }

  /// A source that won't open: a dictation through it fails as a direct one would, and the Tee
  /// keeps trying.
  #[test]
  fn a_tee_with_nothing_open_fails_a_dictation() {
    let tee = Tee::start(Source::File("/nonexistent/mic.wav".into())).unwrap();
    let error = tee.opened().error.unwrap();
    assert!(error.contains("WAVO_FAKE_MIC"), "{error}");
    let Err(e) = Recorder::start(&Source::Shared(tee.clone()), None) else { panic!() };
    assert_eq!(format!("{e:#}"), error);
    assert_eq!(tee.opened().streams, 0);
  }

  /// Frames that don't fit the ring are silence in their place, as many as were lost, also when
  /// the losses come faster than the reader.
  #[test]
  fn a_full_recording_file_takes_no_more() {
    let dir = TempDir::new("wav-full");
    let path = dir.path().join("full.wav");
    let mut wav = WavSink::create(&path).unwrap();
    wav.max = 100;
    wav.write(&[0.5; 60]).unwrap();
    wav.write_silence(40).unwrap();
    let err = wav.write(&[0.5; 1]).unwrap_err().to_string();
    assert_eq!(err, "the file is full: a WAV holds 37 hours");
    assert!(wav.write_silence(1).is_err());
    wav.finalize().unwrap();
    assert_eq!(read_part(&path, 0, 1000).unwrap().1, 100);
  }

  #[test]
  fn lost_frames_are_silence_in_their_place() {
    let (mut inlet, mut outlet) = pipe(4, 2);
    let frames = |of: &[f32]| of.iter().flat_map(|&x| [x, x]).collect::<Vec<_>>();
    inlet.put(&frames(&[1.0, 2.0, 3.0]));
    inlet.put(&frames(&[4.0, 5.0, 6.0]));
    let mut got = Vec::new();
    outlet.drain(&mut got);
    assert_eq!(got, frames(&[1.0, 2.0, 3.0, 4.0, 0.0, 0.0]));
    inlet.put(&frames(&[7.0]));
    got.clear();
    outlet.drain(&mut got);
    assert_eq!((&got, outlet.silence), (&frames(&[7.0]), 2));

    // More losses than the small ring holds: told together.
    let (mut inlet, mut outlet) = pipe(4, 1);
    inlet.put(&[1.0, 2.0, 3.0, 4.0]);
    for _ in 0..100 {
      inlet.put(&[9.0]);
    }

    got.clear();
    outlet.drain(&mut got);
    inlet.put(&[5.0]);
    outlet.drain(&mut got);
    let want = [&[1.0, 2.0, 3.0, 4.0][..], &[0.0; 100], &[5.0]].concat();
    assert_eq!((got, outlet.silence), (want, 100));
  }

  /// A stream of the OS's own feeds its capture: the samples come out of the outlet, the first
  /// ones noted, and the stream's failure is the capture's.
  #[test]
  fn a_fed_capture_passes_samples_skips_and_failure_on() {
    let opened = Capture::fed("own".into(), (16_000, 2), 1, FirstSound::new(), |mut feeder| {
      feeder.put(&[0.25; 320]);
      feeder.skipped(80);
      feeder.put(&[0.5; 4]);
      feeder.fail("gone".into());
      Ok(())
    });
    let (capture, mut outlet) = opened.unwrap();
    let mut got = Vec::new();
    outlet.drain(&mut got);
    // The skipped frames are silence in their place.
    assert_eq!(got, [vec![0.25; 320], vec![0.0; 160], vec![0.5; 4]].concat());
    assert!(capture.first.after().is_some());
    assert_eq!(capture.failure.get().map(String::as_str), Some("gone"));
    assert_eq!((capture.device.as_str(), capture.rate, capture.channels), ("own", 16_000, 2));
  }

  /// A clip from `(score, ms)` runs: a tone where the score is voiced, silence elsewhere.
  fn synthetic(runs: &[(f32, usize)]) -> Clip {
    let mut clip = Clip::default();
    for &(score, ms) in runs {
      let n = frames(ms);
      let a = if score >= VOICED { 0.3 } else { 0.0 };
      let start = clip.pcm.len();
      clip.pcm.extend((0..n * FRAME).map(|i| ((start + i) as f32 * 0.172).sin() * a));
      clip.scores.extend(std::iter::repeat_n(score, n));
    }

    clip
  }

  #[test]
  fn speech_needs_enough_voiced_frames() {
    assert_eq!(synthetic(&[(0.1, 5_000)]).engine_input(), None);
    assert!(!synthetic(&[(0.1, 1_000), (0.9, 128), (0.45, 2_000)]).has_speech());
    assert!(synthetic(&[(0.1, 1_000), (0.9, 160), (0.1, 1_000)]).has_speech());
  }

  /// A meeting's track is cut as it records in its first pause long enough once far enough in,
  /// at the pause's middle or just before the speech after it, also in a pause that goes on at
  /// the end; where nothing is said, a second in; never in speech, a pause too short, or what is
  /// neither.
  #[test]
  fn a_track_is_cut_at_a_pause() {
    let cut = |runs: &[(f32, usize)]| synthetic(runs).pause_cut(6_000, 400).map(|s| s / FRAME);
    let (speech, pause) = ((0.9, 3_008), (0.1, 496));
    // 188 frames of speech, 31 of pause: the first pause too early, the second at its middle.
    assert_eq!(cut(&[speech, pause, speech, pause, speech]), Some(407 + 15));
    // A long pause: 300 ms before the speech after it.
    assert_eq!(cut(&[(0.9, 6_000), (0.1, 2_000), speech]), Some(375 + 125 - 18));
    assert_eq!(cut(&[(0.9, 6_400), pause]), Some(400 + 15), "one at the end");
    assert_eq!(cut(&[(0.9, 6_000), (0.1, 320), speech]), None, "too short");
    assert_eq!(cut(&[(0.9, 6_400), (0.45, 1_000)]), None, "neither");
    assert_eq!(cut(&[(0.9, 16_000)]), None, "speech");
    assert_eq!(cut(&[(0.1, 1_504)]), Some(94 - 18), "nothing said");
    assert_eq!(cut(&[(0.1, 800)]), None, "not a second yet");
    // Less than speech before it: a second in will do.
    assert_eq!(cut(&[(0.1, 496), (0.9, 96), (0.1, 1_504)]), Some(37 + 94 - 18));
  }

  #[test]
  fn engine_input_trims_edges_and_shortens_long_pauses() {
    let runs = [(0.1, 2_000), (0.9, 1_008), (0.1, 2_496), (0.9, 496), (0.1, 800), (0.9, 496)];
    let clip = synthetic(&[&runs[..], &[(0.1, 1_504)]].concat());
    let input = clip.engine_input().unwrap();
    let (edge, kept) = (frames(EDGE_MS), frames(KEPT_PAUSE_MS));
    let lens = [edge, frames(1_008), kept, frames(496), frames(800), frames(496), edge];
    assert_eq!(input.scores.len(), lens.iter().sum::<usize>());
    assert_eq!(input.pcm.len(), input.scores.len() * FRAME);
    assert_eq!(input.voiced_frames(), clip.voiced_frames(), "no speech is removed");

    // Neither speech nor pause (a soft onset, breathing) is never removed.
    let clip = synthetic(&[(0.45, 2_000), (0.9, 480), (0.45, 3_000), (0.9, 480), (0.4, 1_200)]);
    assert_eq!(clip.engine_input().unwrap(), clip);
  }

  #[test]
  #[ignore = "needs the fixtures: make test-models"]
  fn fixtures_with_and_without_speech() {
    for name in ["silence", "noise"] {
      assert_eq!(Clip::analyze(fixture_pcm(name)).engine_input(), None, "{name}");
    }

    for name in ["ru-short", "ru-typical", "ru-long", "en-short", "en-paragraph", "en-short-44k"] {
      let clip = Clip::analyze(fixture_pcm(name));
      let input = clip.engine_input().unwrap_or_else(|| panic!("{name}: no speech"));
      assert_eq!(input.voiced_frames(), clip.voiced_frames(), "{name}: speech removed");
    }
  }

  #[test]
  #[cfg(target_os = "macos")] // afplay
  fn playback_of_a_missing_file_fails_at_once() {
    let Err(e) = Playback::start(Path::new("/nonexistent/take.wav"), || {}) else { panic!() };
    assert!(format!("{e:#}").contains("take.wav"), "{e:#}");
  }
}
