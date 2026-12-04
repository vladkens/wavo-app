// Copyright (c) vladkens | MIT License | https://github.com/vladkens/wavo-app

//! A meeting being recorded: its folder in the data home, the microphone's and the system's
//! [Tee]s each written into a [Track], and the manifest, `meeting.json`.

use std::fs::{self, File};
use std::io::{self, Write};
use std::path::{Path, PathBuf};
use std::sync::{Arc, Mutex, OnceLock};
use std::thread::{self, JoinHandle};
use std::time::{Duration, Instant};

use anyhow::{Context, Result, ensure};
use crossbeam_channel::{RecvTimeoutError, Sender, bounded};
use nimbo::t;
use serde::{Deserialize, Serialize};
use tracing::{info, warn};

use crate::audio::{SAMPLE_RATE, Source, Subscription, Tee, WavSink};
use crate::history::{local_time, now_ms};
use crate::track::{self, Clock, Track};

/// The meetings' folder in the data home.
pub const FOLDER: &str = "meetings";
pub const MANIFEST: &str = "meeting.json";
pub const ME: &str = "me.wav";
pub const THEM: &str = "them.wav";
/// The files are synced and the manifest written this often: a power loss costs at most this.
const SYNC: Duration = Duration::from_secs(10);
/// "Them" silent this long while "Me" had sound: the call may play on another output.
const QUIET: Duration = Duration::from_secs(120);

// MARK: Manifest

#[derive(Debug, Clone, Copy, Default, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "lowercase")]
pub enum State {
  #[default]
  Recording,
  Stopped,
  Transcribing,
  Done,
  /// Wavo died while it recorded: the person finishes or deletes it.
  Interrupted,
  Failed,
}

/// `meeting.json`; times on the meeting's clock are `_ms`, Unix ms are `at`, `from`, `to`.
#[derive(Debug, Clone, Default, PartialEq, Serialize, Deserialize)]
pub struct Manifest {
  pub version: u32,
  pub state: State,
  pub started_at: i64,
  /// The app's version that recorded it.
  pub app: String,
  pub duration_ms: u64,
  pub tracks: Tracks,
  pub seams: Vec<Seam>,
  /// From and to.
  pub mic_paused: Vec<[u64; 2]>,
  pub sleeps: Vec<Sleep>,
  pub dictations: Vec<Dictation>,
  pub model: Option<String>,
  pub language: Option<String>,
  pub error: Option<String>,
}

#[derive(Debug, Clone, Default, PartialEq, Serialize, Deserialize)]
pub struct Tracks {
  pub me: TrackInfo,
  pub them: TrackInfo,
}

#[derive(Debug, Clone, Default, PartialEq, Serialize, Deserialize)]
pub struct TrackInfo {
  pub file: String,
  pub device: String,
  /// The device's own.
  pub rate: u32,
  /// When its first sample came; `None` while none has.
  pub first_ms: Option<u64>,
  pub filled_ms: u64,
  pub dropped_ms: u64,
  /// To 0.1 ppm, so that it reads back as it was written.
  pub drift_ppm: Option<f64>,
  /// Transcribed up to here.
  pub done_ms: u64,
}

#[derive(Debug, Clone, Default, PartialEq, Serialize, Deserialize)]
pub struct Seam {
  pub track: String,
  pub at_ms: u64,
  pub gap_ms: u64,
  pub device: String,
}

#[derive(Debug, Clone, Default, PartialEq, Serialize, Deserialize)]
pub struct Sleep {
  pub at_ms: u64,
  pub from: i64,
  pub to: i64,
}

/// A dictation during the meeting: its span in "Me", its time, the app it went to, its text.
#[derive(Debug, Clone, Default, PartialEq, Serialize, Deserialize)]
pub struct Dictation {
  pub from_ms: u64,
  pub to_ms: u64,
  pub at: i64,
  pub app: Option<String>,
  pub text: String,
}

impl Manifest {
  pub fn load(dir: &Path) -> Result<Self> {
    let path = dir.join(MANIFEST);
    let json = fs::read(&path).with_context(|| format!("read {}", path.display()))?;
    serde_json::from_slice(&json).with_context(|| format!("parse {}", path.display()))
  }

  /// Written whole or not at all: a temp file, synced, renamed over it.
  pub fn save(&self, dir: &Path) -> Result<()> {
    let (path, tmp) = (dir.join(MANIFEST), dir.join(format!("{MANIFEST}.tmp")));
    let mut file = File::create(&tmp).with_context(|| format!("create {}", tmp.display()))?;
    file.write_all(&serde_json::to_vec_pretty(self)?)?;
    file.sync_all()?;
    fs::rename(&tmp, &path).with_context(|| format!("write {}", path.display()))
  }
}

// MARK: Meeting

/// A meeting recording into its folder until [stop](Meeting::stop).
pub struct Meeting {
  shared: Arc<Shared>,
  clock: Clock,
  subscriptions: Vec<Subscription>,
  /// Since when the microphone is paused.
  paused: Option<u64>,
  /// When it fell asleep: on the clock, and Unix ms.
  asleep: Option<(u64, i64)>,
  /// Dropping the sender stops the thread.
  sync: Option<(Sender<()>, JoinHandle<()>)>,
}

/// What the sync thread shares.
struct Shared {
  dir: PathBuf,
  me: Arc<Mutex<Track>>,
  them: Arc<Mutex<Track>>,
  mic: Mutex<Option<Tee>>,
  system: Tee,
  manifest: Mutex<Manifest>,
  clock: Mutex<Clock>,
  error: OnceLock<String>,
}

impl Meeting {
  /// Starts recording into a new folder in `home`'s meetings: the system's audio at once, the
  /// microphone now or, with `None`, from [attach_mic](Meeting::attach_mic) on.
  pub fn start(home: &Path, mic: Option<Source>, system: Source) -> Result<Self> {
    let (started, wall) = (Instant::now(), now_ms());
    let dir = create_dir(&home.join(FOLDER), wall)?;
    let clock = Clock::new(started);
    let me = Arc::new(Mutex::new(Track::create(&dir.join(ME), clock)?));
    let them = Arc::new(Mutex::new(Track::create(&dir.join(THEM), clock)?));
    let info = |file: &str| TrackInfo { file: file.into(), ..TrackInfo::default() };
    let manifest = Manifest {
      version: 1,
      started_at: wall,
      app: crate::VERSION.into(),
      tracks: Tracks { me: info(ME), them: info(THEM) },
      ..Manifest::default()
    };
    manifest.save(&dir)?;

    let system = Tee::start(system)?;
    let subscriptions = vec![feed(&system, &them)];
    let shared = Arc::new(Shared {
      dir,
      me,
      them,
      mic: Mutex::default(),
      system,
      manifest: Mutex::new(manifest),
      clock: Mutex::new(clock),
      error: OnceLock::new(),
    });
    let mut meeting = Self { shared, clock, subscriptions, paused: None, asleep: None, sync: None };
    if let Some(mic) = mic {
      meeting.attach_mic(mic)?;
    }

    let (tx, rx) = bounded::<()>(0);
    let shared = meeting.shared.clone();
    let thread = thread::Builder::new().name("meeting-sync".into()).spawn(move || {
      while let Err(RecvTimeoutError::Timeout) = rx.recv_timeout(SYNC) {
        if let Err(e) = shared.save(Instant::now()) {
          warn!("meeting: {e:#}");
          let _ = shared.error.set(format!("{e:#}"));
        }
      }
    })?;
    meeting.sync = Some((tx, thread));
    info!("meeting: recording into {}", meeting.shared.dir.display());
    Ok(meeting)
  }

  pub fn dir(&self) -> &Path {
    &self.shared.dir
  }

  /// The microphone opened for the "Me" track: until then that track is silence by the clock.
  pub fn attach_mic(&mut self, source: Source) -> Result<()> {
    let tee = Tee::start(source)?;
    self.subscriptions.push(feed(&tee, &self.shared.me));
    *self.shared.mic.lock().unwrap() = Some(tee);
    Ok(())
  }

  /// The microphone's [Tee], for a dictation during the meeting.
  pub fn mic(&self) -> Option<Tee> {
    self.shared.mic.lock().unwrap().clone()
  }

  pub fn system(&self) -> &Tee {
    &self.shared.system
  }

  /// "Me" is zeros while paused; the microphone stays open.
  pub fn pause_mic(&mut self, paused: bool) {
    let now = self.clock.ms(Instant::now());
    self.shared.me.lock().unwrap().pause(paused);
    match (paused, self.paused) {
      (true, None) => self.paused = Some(now),
      (false, Some(from)) => {
        self.shared.manifest.lock().unwrap().mic_paused.push([from, now]);
        self.paused = None;
      }
      _ => {}
    }
  }

  pub fn mic_paused(&self) -> bool {
    self.paused.is_some()
  }

  /// The computer sleeps: the clock stops and nothing is written.
  pub fn sleep(&mut self) {
    let now = Instant::now();
    if self.asleep.is_some() {
      return;
    }

    self.asleep = Some((self.clock.ms(now), now_ms()));
    for c in [&mut self.clock, &mut *self.shared.clock.lock().unwrap()] {
      c.sleep(now);
    }

    for track in [&self.shared.me, &self.shared.them] {
      track.lock().unwrap().sleep(now);
    }
  }

  /// Awake again: the clock goes on from where it stopped, and the sources are opened again.
  pub fn wake(&mut self) {
    let Some((at_ms, from)) = self.asleep.take() else { return };
    let now = Instant::now();
    for c in [&mut self.clock, &mut *self.shared.clock.lock().unwrap()] {
      c.wake(now);
    }

    for track in [&self.shared.me, &self.shared.them] {
      track.lock().unwrap().wake(now);
    }

    let sleep = Sleep { at_ms, from, to: now_ms() };
    self.shared.manifest.lock().unwrap().sleeps.push(sleep);
    for tee in self.mic().iter().chain([&self.shared.system]) {
      tee.restart();
    }
  }

  /// The meeting's time so far.
  pub fn elapsed(&self) -> Duration {
    self.clock.at(Instant::now())
  }

  /// Where its time counts from now: its time is the time since then.
  pub fn began(&self) -> Instant {
    self.clock.began()
  }

  /// A dictation during it, into the manifest.
  pub fn add_dictation(&self, dictation: Dictation) {
    self.shared.manifest.lock().unwrap().dictations.push(dictation);
  }

  /// What the menu says about it: no microphone, no system audio, or none from it for a while.
  pub fn warnings(&self) -> Vec<String> {
    let mut list = Vec::new();
    if self.mic().is_some_and(|t| t.opened().error.is_some()) {
      list.push(t!("no microphone: “Me” records silence").to_string());
    }

    if let Some(e) = self.shared.system.opened().error {
      list.push(t!("system audio isn't available: {e}", e));
      return list;
    }

    let now = Instant::now();
    let sound = |t: &Mutex<Track>| t.lock().unwrap().stats().sound;
    let since = sound(&self.shared.them).unwrap_or(self.began());
    let quiet = now.saturating_duration_since(since) >= QUIET;
    if quiet && sound(&self.shared.me).is_some_and(|me| me > since) {
      list.push(t!("no sound from the system: is the call playing on another output?").to_string());
    }

    list
  }

  /// Why a file or the manifest could not be written: the meeting should stop.
  pub fn error(&self) -> Option<String> {
    let track = |t: &Mutex<Track>| t.lock().unwrap().error().map(str::to_owned);
    let tracks = track(&self.shared.me).or_else(|| track(&self.shared.them));
    tracks.or_else(|| self.shared.error.get().cloned())
  }

  /// Stops recording: both files end at the same moment, and the manifest says `stopped`.
  pub fn stop(mut self) -> Result<(PathBuf, Manifest)> {
    let at = Instant::now();
    self.subscriptions.clear();
    if let Some((tx, thread)) = self.sync.take() {
      drop(tx);
      let _ = thread.join();
    }

    self.wake();
    self.pause_mic(false);
    let finished = [&self.shared.me, &self.shared.them].map(|t| t.lock().unwrap().finish(at));
    self.shared.manifest.lock().unwrap().state = State::Stopped;
    self.shared.save(at)?;
    finished.into_iter().collect::<Result<()>>()?;
    let manifest = self.shared.manifest.lock().unwrap().clone();
    info!("meeting: stopped after {} s", manifest.duration_ms / 1000);
    Ok((self.shared.dir.clone(), manifest))
  }
}

impl Shared {
  /// Both files on the disk, and the manifest as things are at `now`.
  fn save(&self, now: Instant) -> Result<()> {
    let mut manifest = self.manifest.lock().unwrap();
    manifest.duration_ms = self.clock.lock().unwrap().ms(now);
    manifest.seams.clear();
    let mic = self.mic.lock().unwrap().clone();
    let them = Some(self.system.clone());
    for (name, track, tee) in [("me", &self.me, mic), ("them", &self.them, them)] {
      let mut track = track.lock().unwrap();
      track.sync()?;
      let info = match name {
        "me" => &mut manifest.tracks.me,
        _ => &mut manifest.tracks.them,
      };
      let track::Stats { device, first_ms, filled_ms, drift_ppm, .. } = track.stats();
      let drift_ppm = drift_ppm.map(|d| (d * 10.0).round() / 10.0);
      (info.first_ms, info.filled_ms, info.drift_ppm) = (first_ms, filled_ms, drift_ppm);
      if let Some(opened) = tee.map(|t| t.opened()) {
        info.device = if device.is_empty() { opened.device } else { device };
        (info.rate, info.dropped_ms) = (opened.rate, opened.dropped.as_millis() as u64);
      }

      let seam = |s: &track::Seam| Seam {
        track: name.into(),
        at_ms: s.at_ms,
        gap_ms: s.gap_ms,
        device: s.device.clone(),
      };
      manifest.seams.extend(track.seams().iter().map(seam));
    }

    manifest.seams.sort_by_key(|s| s.at_ms);
    manifest.save(&self.dir)
  }
}

// MARK: Unfinished

/// A meeting Wavo died while recording: the person finishes or deletes it.
#[derive(Debug, Clone, PartialEq)]
pub struct Unfinished {
  pub dir: PathBuf,
  /// Unix ms.
  pub started_at: i64,
  pub duration_ms: u64,
}

/// What a crash left in `home`'s meetings, before any recording starts: a meeting left `recording`
/// gets its files' headers from their sizes and becomes `interrupted`, also when a file or the
/// manifest can't be written. Those and the ones left so before, oldest first; a folder without a
/// readable manifest is left alone.
pub fn recover(home: &Path) -> Vec<Unfinished> {
  let Ok(dirs) = fs::read_dir(home.join(FOLDER)) else { return Vec::new() };
  let mut list = Vec::new();
  for dir in dirs.flatten().map(|e| e.path()).filter(|p| p.is_dir()) {
    match recovered(&dir) {
      Ok(unfinished) => list.extend(unfinished),
      Err(e) => warn!("meeting: {e:#}"),
    }
  }

  list.sort_by_key(|u| u.started_at);
  list
}

fn recovered(dir: &Path) -> Result<Option<Unfinished>> {
  let mut manifest = Manifest::load(dir)?;
  if manifest.state == State::Recording {
    // Its own files' names, not the manifest's.
    let mut samples = 0;
    for file in [ME, THEM] {
      match WavSink::repair(&dir.join(file)) {
        Ok(n) => samples = samples.max(n),
        Err(e) => warn!("meeting: {e:#}"),
      }
    }

    manifest.duration_ms = samples * 1000 / u64::from(SAMPLE_RATE);
    manifest.state = State::Interrupted;
    if let Err(e) = manifest.save(dir) {
      warn!("meeting: {e:#}");
    }

    info!("meeting: {} was interrupted at {} ms", dir.display(), manifest.duration_ms);
  }

  let Manifest { state, started_at, duration_ms, .. } = manifest;
  let unfinished = Unfinished { dir: dir.to_owned(), started_at, duration_ms };
  Ok(unfinished_state(state).then_some(unfinished))
}

/// Interrupted, or still `recording` on the disk when that couldn't be written.
fn unfinished_state(state: State) -> bool {
  matches!(state, State::Interrupted | State::Recording)
}

/// An unfinished meeting goes on as one stopped: it is transcribed.
pub fn finish(dir: &Path) -> Result<()> {
  let mut manifest = Manifest::load(dir)?;
  ensure!(unfinished_state(manifest.state), "{} is not unfinished", dir.display());
  manifest.state = State::Stopped;
  manifest.save(dir)
}

/// An unfinished meeting's folder goes, its audio with it.
pub fn delete(dir: &Path) -> Result<()> {
  let manifest = Manifest::load(dir)?;
  ensure!(unfinished_state(manifest.state), "{} is not unfinished", dir.display());
  fs::remove_dir_all(dir).with_context(|| format!("delete {}", dir.display()))
}

/// `tee`'s blocks into `track`.
fn feed(tee: &Tee, track: &Arc<Mutex<Track>>) -> Subscription {
  let track = track.clone();
  tee.subscribe(move |block| track.lock().unwrap().block(block))
}

/// `<YYYY-MM-DD HH-MM-SS>` of `wall` in local time (no `:`, for Windows); a second one in the same
/// second gets a number.
fn create_dir(meetings: &Path, wall: i64) -> Result<PathBuf> {
  let t = local_time(wall).context("the local time")?;
  let (date, time) = ((t.year, t.month, t.day), (t.hour, t.minute, t.second));
  let name =
    format!("{:04}-{:02}-{:02} {:02}-{:02}-{:02}", date.0, date.1, date.2, time.0, time.1, time.2);
  fs::create_dir_all(meetings).with_context(|| format!("create {}", meetings.display()))?;
  for i in 1.. {
    let dir = meetings.join(if i == 1 { name.clone() } else { format!("{name} {i}") });
    match fs::create_dir(&dir) {
      Ok(()) => return Ok(dir),
      Err(e) if e.kind() == io::ErrorKind::AlreadyExists => continue,
      Err(e) => return Err(e).with_context(|| format!("create {}", dir.display())),
    }
  }

  unreachable!()
}

#[cfg(test)]
mod tests {
  use super::*;
  use crate::audio::read_wav;
  use crate::testing::{TempDir, write_wav};

  /// `seconds` of a quiet floor, a click at `click` s.
  fn clicked(seconds: f64, click: f64) -> Vec<f32> {
    let at = (click * f64::from(SAMPLE_RATE)) as usize;
    let n = (seconds * f64::from(SAMPLE_RATE)) as usize;
    (0..n).map(|i| if (at..at + 80).contains(&i) { 0.9 } else { 0.01 }).collect()
  }

  /// The first click's sample.
  fn click(path: &Path) -> usize {
    read_wav(path).unwrap().iter().position(|s| s.abs() > 0.5).expect("a click")
  }

  /// A meeting on the fake sources: the system's audio starts 384 ms late and stops at 1.5 s; a
  /// click 1 s into each file lands where the clock was when it played, ±20 ms; both files end at
  /// the stop, the one ahead by what its stamps were late, and the manifest says so.
  #[test]
  fn a_meetings_tracks_are_in_step() {
    let dir = TempDir::new("meeting");
    let (mic, system) = (dir.path().join("mic.wav"), dir.path().join("system.wav"));
    write_wav(&mic, &clicked(3.0, 1.0));
    write_wav(&system, &[vec![0.0; 6_144], clicked(1.5 - 0.384, 1.0 - 0.384)].concat());
    let (mic, system) = (Source::File(mic), Source::System(Some(system)));
    let meeting = Meeting::start(dir.path(), Some(mic), system).unwrap();
    let started = Instant::now() - meeting.elapsed();
    // The fake sources play their files from when they opened.
    let click_at = |tee: &Tee| {
      let opened = tee.opened().since.unwrap().duration_since(started);
      ((opened.as_secs_f64() + 1.0) * f64::from(SAMPLE_RATE)) as usize
    };
    let (me_at, them_at) = (click_at(&meeting.mic().unwrap()), click_at(meeting.system()));
    thread::sleep(Duration::from_millis(2_500));
    let (folder, manifest) = meeting.stop().unwrap();

    assert_eq!(folder.parent().unwrap(), dir.path().join(FOLDER));
    let (me, them) = (folder.join(ME), folder.join(THEM));
    let (me_click, them_click) = (click(&me), click(&them));
    assert!(me_click.abs_diff(me_at) <= 320, "me's click at {me_click}, played at {me_at}");
    assert!(them_click.abs_diff(them_at) <= 320, "them's at {them_click}, played at {them_at}");
    let (me_len, them_len) = (read_wav(&me).unwrap().len(), read_wav(&them).unwrap().len());
    assert!(me_len.abs_diff(them_len) <= 320, "{me_len} and {them_len} samples");
    assert_eq!(manifest.duration_ms, me_len.min(them_len) as u64 * 1000 / 16_000);

    assert_eq!(manifest.state, State::Stopped);
    let (me, them) = (&manifest.tracks.me, &manifest.tracks.them);
    assert!(me.first_ms.unwrap() <= 50, "{me:?}");
    assert!(them.first_ms.unwrap().abs_diff(384) <= 50, "{them:?}");
    assert!(them.filled_ms.abs_diff(1_000) <= 60, "{them:?}");
    assert_eq!((me.drift_ppm, them.drift_ppm), (None, None), "measured over a minute or more");
    assert_eq!((me.device.as_str(), me.rate), ("fake mic (mic.wav)", 16_000));
    assert_eq!(them.device, "fake system audio (system.wav)");
    assert_eq!(Manifest::load(&folder).unwrap(), manifest);
  }

  /// A dictation that held the microphone at the start: "Me" starts when it is attached, silence by
  /// the clock before; the pause is zeros and is in the manifest; a meeting started in the same
  /// second gets a folder of its own.
  #[test]
  fn the_mic_attached_later_and_paused() {
    let dir = TempDir::new("meeting-later");
    let mic = dir.path().join("mic.wav");
    write_wav(&mic, &clicked(3.0, 0.0));
    let system = Source::System(Some("/nonexistent/system.wav".into()));
    let mut meeting = Meeting::start(dir.path(), None, system.clone()).unwrap();
    let other = Meeting::start(dir.path(), None, system).unwrap();
    assert_ne!(other.dir(), meeting.dir());
    thread::sleep(Duration::from_millis(500));
    meeting.attach_mic(Source::File(mic)).unwrap();
    // The file plays its click from when it opened.
    let opened = meeting.mic().unwrap().opened().since.unwrap();
    let opened = (meeting.clock.at(opened).as_secs_f64() * f64::from(SAMPLE_RATE)) as usize;
    thread::sleep(Duration::from_millis(500));
    meeting.pause_mic(true);
    thread::sleep(Duration::from_millis(500));
    meeting.pause_mic(false);
    thread::sleep(Duration::from_millis(300));
    let (folder, manifest) = meeting.stop().unwrap();

    let pcm = read_wav(&folder.join(ME)).unwrap();
    let attached = click(&folder.join(ME));
    assert!(attached.abs_diff(opened) <= 320, "the click at {attached}, played at {opened}");
    let [[from, to]] = manifest.mic_paused[..] else { panic!("{:?}", manifest.mic_paused) };
    // The sleeps run late under a loaded test run.
    assert!((to - from).abs_diff(500) <= 100, "{from}–{to}");
    let paused = &pcm[from as usize * 16 + 800..to as usize * 16 - 800];
    assert!(paused.iter().all(|&s| s == 0.0));
    assert!(pcm[to as usize * 16 + 800..].iter().any(|&s| s != 0.0));
    // The system's audio never came: its track is silence as long as the clock.
    let them = &manifest.tracks.them;
    assert_eq!((them.first_ms, them.device.as_str()), (None, ""));
    assert!(read_wav(&folder.join(THEM)).unwrap().len().abs_diff(pcm.len()) <= 320);
    other.stop().unwrap();
  }

  /// Asleep, the clock stops and nothing is written; at the wake the sources open again, and the
  /// sleep is in the manifest.
  #[test]
  fn a_sleep_stops_the_clock() {
    let dir = TempDir::new("meeting-sleep");
    let mic = dir.path().join("mic.wav");
    write_wav(&mic, &clicked(5.0, 4.0));
    let system = Source::System(Some(mic.clone()));
    let mut meeting = Meeting::start(dir.path(), Some(Source::File(mic)), system).unwrap();
    thread::sleep(Duration::from_millis(500));
    meeting.sleep();
    thread::sleep(Duration::from_millis(700));
    meeting.wake();
    thread::sleep(Duration::from_millis(500));
    // The sleeps run late under a loaded test run; awake the clock would be 700 ms ahead.
    let elapsed = meeting.elapsed();
    assert!(elapsed.as_millis().abs_diff(1_000) <= 100, "{elapsed:?}");
    assert_eq!(meeting.mic().unwrap().opened().streams, 2);
    assert_eq!(meeting.system().opened().streams, 2);
    let (folder, manifest) = meeting.stop().unwrap();

    let len = read_wav(&folder.join(ME)).unwrap().len();
    assert!(len.abs_diff(16_000) <= 1600, "{len} samples");
    let [Sleep { at_ms, from, to }] = manifest.sleeps[..] else { panic!("{:?}", manifest.sleeps) };
    assert!(at_ms.abs_diff(500) <= 100 && (to - from).abs_diff(700) <= 100, "{at_ms}: {from}–{to}");
    // Opened again, the files start over: no click (4 s in) in either track.
    assert!(read_wav(&folder.join(THEM)).unwrap().iter().all(|s| s.abs() < 0.5));
    // A block of the old stream after the wake makes the new one a seam, a short one.
    assert!(manifest.seams.iter().all(|s| s.gap_ms < 100), "{:?}", manifest.seams);
  }

  /// A meeting left `recording`: each file's header gets what reached the disk (a power loss may
  /// leave the header behind, or half a sample), and the manifest says `interrupted` with the
  /// longer file's length. A file without a whole header is an empty one; one that isn't a WAV
  /// leaves its meeting unfinished all the same. One interrupted before is listed again; a folder
  /// without a manifest and one finished are not.
  #[test]
  fn recovery_takes_the_files_as_they_are() {
    let home = TempDir::new("meeting-recover");
    let meetings = home.path().join(FOLDER);
    let manifest = |dir: &Path, state, started_at| {
      fs::create_dir_all(dir).unwrap();
      Manifest { state, started_at, ..Manifest::default() }.save(dir).unwrap();
    };
    let left = meetings.join("left");
    manifest(&left, State::Recording, 2000);
    let mut me = WavSink::create(&left.join(ME)).unwrap();
    me.write(&vec![0.5; 16_000]).unwrap();
    drop(me);
    let mut file = File::options().append(true).open(left.join(ME)).unwrap();
    file.write_all(&[0x40; 16_001]).unwrap();
    write_wav(&left.join(THEM), &vec![0.5; 4000]);
    let before = meetings.join("before");
    manifest(&before, State::Interrupted, 1000);
    let broken = meetings.join("broken");
    manifest(&broken, State::Recording, 4000);
    fs::write(broken.join(ME), [7; 100]).unwrap();
    fs::write(broken.join(THEM), [7; 10]).unwrap();
    let empty = WavSink::create(&broken.join("empty.wav")).unwrap();
    assert_eq!(fs::metadata(broken.join("empty.wav")).unwrap().len(), 44, "a header at once");
    drop(empty);
    manifest(&meetings.join("done"), State::Stopped, 3000);
    fs::create_dir_all(meetings.join("no manifest")).unwrap();

    let unfinished = recover(home.path());
    let got: Vec<_> = unfinished.iter().map(|u| (u.dir.clone(), u.duration_ms)).collect();
    assert_eq!(got, [(before, 0), (left.clone(), 1500), (broken.clone(), 0)]);
    assert_eq!(Manifest::load(&left).unwrap().state, State::Interrupted);
    let me = read_wav(&left.join(ME)).unwrap();
    assert_eq!(me.len(), 24_000, "the half sample cut");
    assert_eq!(fs::metadata(left.join(ME)).unwrap().len(), 44 + 48_000);
    assert_eq!(read_wav(&left.join(THEM)).unwrap().len(), 4000);
    assert!(read_wav(&broken.join(THEM)).unwrap().is_empty(), "too short for a header: empty");
    assert_eq!(fs::read(broken.join(ME)).unwrap(), [7; 100], "not a WAV: left as it is");
    assert_eq!(recover(home.path()).len(), 3, "the same again");

    finish(&left).unwrap();
    assert_eq!(Manifest::load(&left).unwrap().state, State::Stopped);
    assert!(delete(&left).is_err(), "not unfinished any more");
    assert!(left.exists());
  }
}
