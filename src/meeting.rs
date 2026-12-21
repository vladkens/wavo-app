// Copyright (c) vladkens | MIT License | https://github.com/vladkens/wavo-app

//! A meeting being recorded: its folder in the data home, the microphone's and the system's
//! [Tee]s each written into a [Track], and the manifest, `meeting.json`. Its tracks are
//! transcribed while it records ([Meeting::next_chunk]) and after it stops ([Transcribing]), into
//! words files, each chunk once.

use std::collections::BTreeMap;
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

use crate::audio::{self, Clip, SAMPLE_RATE, Source, Subscription, Tee, WavSink};
use crate::engine::{Loader, Turn, Word};
use crate::history::{local_time, now_ms};
use crate::meeting_text::{self, Options, Part};
use crate::track::{self, Clock, Track};

/// The meetings' folder in the data home.
pub const FOLDER: &str = "meetings";
pub const MANIFEST: &str = "meeting.json";
pub const ME: &str = "me.wav";
pub const THEM: &str = "them.wav";
pub const TRANSCRIPT: &str = "transcript.md";
/// Who speaks when in "Them": the diarizer's turns, kept for a transcript written again.
pub const TURNS: &str = "them.turns.json";
/// The files are synced and the manifest written this often: a power loss costs at most this.
const SYNC: Duration = Duration::from_secs(10);
/// Saves that fail in a row before the meeting stops: one is tried again at the next (a manifest a
/// scanner holds open on Windows), and a full disk stops it at once through the tracks' writes.
const SAVES: u32 = 3;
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
  /// A pause still on when it was saved: closed at the stop, or at the end of the files when Wavo
  /// died or the stop couldn't be saved.
  pub mic_paused_since: Option<u64>,
  pub sleeps: Vec<Sleep>,
  pub dictations: Vec<Dictation>,
  pub model: Option<String>,
  pub language: Option<String>,
  pub error: Option<String>,
  /// The names the person gave "Them"'s voices, by the diarizer's number.
  #[serde(default, skip_serializing_if = "BTreeMap::is_empty")]
  pub names: BTreeMap<u32, String>,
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
  /// Nothing came from here on, as of the save: its device lost and not back, to the end once the
  /// meeting stopped or was recovered. "Them" gets nothing while nothing plays on Windows and
  /// macOS.
  pub lost_ms: Option<u64>,
  /// Transcribed up to here…
  pub done_ms: u64,
  /// …but for these spans, from and to: the text while it recorded skipped them to keep up
  /// ([BACKLOG_MS]), and the stop transcribes them first.
  #[serde(default, skip_serializing_if = "Vec::is_empty")]
  pub skipped: Vec<[u64; 2]>,
}

impl TrackInfo {
  /// A chunk of it is transcribed: a skipped span's start, else its end, moves past it.
  fn transcribed(&mut self, chunk: &Chunk) {
    match self.skipped.iter().position(|s| s[0] == chunk.from_ms) {
      Some(i) => match chunk.to_ms < self.skipped[i][1] {
        true => self.skipped[i][0] = chunk.to_ms,
        false => _ = self.skipped.remove(i),
      },
      None => self.done_ms = chunk.to_ms,
    }
  }

  /// How much of it is transcribed.
  fn transcribed_ms(&self) -> u64 {
    let skipped: u64 = self.skipped.iter().map(|s| s[1].saturating_sub(s[0])).sum();
    self.done_ms.saturating_sub(skipped)
  }

  /// A words file's line it has: within its `done_ms`, in no skipped span.
  fn has(&self, line: &Line) -> bool {
    let skipped = self.skipped.iter().any(|s| line.from_ms < s[1] && s[0] < line.to_ms);
    line.to_ms <= self.done_ms && !skipped
  }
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
    replace(&dir.join(MANIFEST), &serde_json::to_vec_pretty(self)?)
  }
}

/// `bytes` in place of the file at `path`, whole or not at all: a temp file beside it, on the disk
/// before it takes the name.
fn replace(path: &Path, bytes: &[u8]) -> Result<()> {
  let mut name = path.file_name().unwrap_or_default().to_owned();
  name.push(".tmp");
  let tmp = path.with_file_name(name);
  let mut file = File::create(&tmp).with_context(|| format!("create {}", tmp.display()))?;
  file.write_all(bytes).with_context(|| format!("write {}", tmp.display()))?;
  file.sync_all().with_context(|| format!("write {}", tmp.display()))?;
  fs::rename(&tmp, path).with_context(|| format!("write {}", path.display()))
}

// MARK: Meeting

/// A meeting recording into its folder until [stop](Meeting::stop).
pub struct Meeting {
  shared: Arc<Shared>,
  clock: Clock,
  subscriptions: Vec<Subscription>,
  /// When it fell asleep: on the clock, and Unix ms.
  asleep: Option<(u64, i64)>,
  /// Dropping the sender stops the thread.
  sync: Option<(Sender<()>, JoinHandle<()>)>,
  /// The words of "Me" and "Them" transcribed while it records, in order.
  heard: [Vec<Word>; 2],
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
    // A start that fails leaves no folder: one without a manifest, or an unfinished meeting.
    Self::open(dir.clone(), started, wall, mic, system)
      .inspect_err(|_| _ = fs::remove_dir_all(&dir))
  }

  fn open(
    dir: PathBuf,
    started: Instant,
    wall: i64,
    mic: Option<Source>,
    system: Source,
  ) -> Result<Self> {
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
    let heard = [Vec::new(), Vec::new()];
    let mut meeting = Self { shared, clock, subscriptions, asleep: None, sync: None, heard };
    if let Some(mic) = mic {
      meeting.attach_mic(mic)?;
    }

    let (tx, rx) = bounded::<()>(0);
    let shared = meeting.shared.clone();
    let thread = thread::Builder::new().name("meeting-sync".into()).spawn(move || {
      let mut failed = 0;
      while let Err(RecvTimeoutError::Timeout) = rx.recv_timeout(SYNC) {
        let Err(e) = shared.save(Instant::now()) else {
          failed = 0;
          continue;
        };

        warn!("meeting: {e:#}");
        failed += 1;
        if failed == SAVES {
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

  /// "Me" is zeros while paused; the microphone stays open. A pause on is in the manifest from the
  /// next sync on.
  pub fn pause_mic(&mut self, paused: bool) {
    let at = Instant::now();
    let now = self.clock.ms(at);
    self.shared.me.lock().unwrap().pause(paused, at);
    let mut manifest = self.shared.manifest.lock().unwrap();
    match (paused, manifest.mic_paused_since) {
      (true, None) => manifest.mic_paused_since = Some(now),
      (false, Some(from)) => {
        manifest.mic_paused.push([from, now]);
        manifest.mic_paused_since = None;
      }
      _ => {}
    }
  }

  pub fn mic_paused(&self) -> bool {
    self.shared.manifest.lock().unwrap().mic_paused_since.is_some()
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
      list.push(t!("no system audio: {e}", e));
      return list;
    }

    let now = Instant::now();
    let sound = |t: &Mutex<Track>| t.lock().unwrap().stats().sound;
    let since = sound(&self.shared.them).unwrap_or(self.began());
    let quiet = now.saturating_duration_since(since) >= QUIET;
    if quiet && sound(&self.shared.me).is_some_and(|me| me > since) {
      let minutes = QUIET.as_secs() / 60;
      let quiet = match cfg!(target_os = "macos") {
        // The tap hears every app, whatever output it plays on.
        true => t!("no sound from other apps for {minutes} minutes", minutes),
        false => t!("no sound on the default output for {minutes} minutes", minutes),
      };
      list.push(quiet.to_string());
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
      info.lost_ms = track.lost(now);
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

// MARK: Live

/// While a meeting records, its tracks are transcribed as they are written, a chunk at a time
/// ([Meeting::next_chunk]), each chunk once: its words are the transcript's. A chunk ends in the
/// first pause of [LIVE_PAUSE_MS] once it is [LIVE_MIN_MS] long, else at [LIVE_MAX_MS], so its
/// lines show 5–15 s after they were said: a sentence or a few, which the detector cuts into the
/// speech it would find in a minute's chunk, a pause longer than the live preview's between them.
const LIVE_MIN_MS: usize = 6_000;
const LIVE_PAUSE_MS: usize = 400;
const LIVE_MAX_MS: u32 = 15_000;
/// A track this far behind (a slow machine, a long dictation) skips ahead to a pause [KEEP_MS]
/// before where it is written: the text goes on near the call, and the span between waits for the
/// stop ([TrackInfo::skipped]).
const BACKLOG_MS: u64 = 120_000;
const KEEP_MS: u64 = 30_000;
/// A track whose file ends this long before the clock gets nothing now (nothing plays, its source
/// is lost): silence goes where it ends, [Track]'s for a gap.
const ENDED_MS: u64 = 2_000;

impl Meeting {
  /// The model its words are in, once it has some.
  pub fn model(&self) -> Option<String> {
    self.shared.manifest.lock().unwrap().model.clone()
  }

  /// The next chunk to transcribe while it records: of the track behind, else the other, from its
  /// `done_ms` to a pause ([live_end]); `None` until one of them has one. A track [BACKLOG_MS]
  /// behind skips ahead first. With it, whether speech waits for its words: in the chunk, else
  /// after either track's `done_ms`.
  pub fn next_chunk(&self) -> Result<(Option<Chunk>, bool)> {
    let now_ms = self.clock.ms(Instant::now());
    let mut tracks = self.shared.manifest.lock().unwrap().tracks.clone();
    let chunk = live_chunk(&self.shared.dir, &mut tracks, now_ms);
    // A skip ahead: only this thread moves them while it records.
    let mut manifest = self.shared.manifest.lock().unwrap();
    for side in [Side::Me, Side::Them] {
      let (info, now) = (manifest.tracks.get_mut(side), tracks.get(side));
      (info.done_ms, info.skipped) = (now.done_ms, now.skipped.clone());
    }

    chunk
  }

  /// A chunk's words, in `model` (wavo's name), into its track's words file, synced; its end into
  /// the manifest, which the next sync saves after the audio it was cut from, as a stopped
  /// meeting's: a crash goes on from there.
  pub fn chunk_done(
    &mut self,
    chunk: &Chunk,
    words: Vec<Word>,
    model: Option<String>,
  ) -> Result<()> {
    let done_ms = self.shared.manifest.lock().unwrap().tracks.get(chunk.side).done_ms;
    ensure!(chunk.from_ms == done_ms, "a chunk from {} ms, done to {done_ms} ms", chunk.from_ms);
    let words = append(&self.shared.dir, chunk, words)?;
    let mut manifest = self.shared.manifest.lock().unwrap();
    manifest.tracks.get_mut(chunk.side).transcribed(chunk);
    manifest.model = model.or(manifest.model.take());
    self.heard[chunk.side as usize].extend(words);
    Ok(())
  }

  /// What was said so far, as its transcript will have it, "Them" one voice: "Me"'s words once
  /// "Them" is transcribed past them, so its echo goes before it shows; at once while nothing of
  /// "Them" waits.
  pub fn parts(&self) -> Vec<Part> {
    let manifest = self.shared.manifest.lock().unwrap().clone();
    let them = manifest.tracks.them.done_ms;
    let written = audio::read_part(&self.shared.dir.join(THEM), 0, 0).map_or(0, |(_, n)| n / 16);
    let heard = if written <= them { u64::MAX } else { them };
    let me = meeting_text::echo_known(&self.heard[0], heard);
    meeting_text::parts(&manifest, me, &self.heard[1], &[], SHOWN)
  }
}

/// [Meeting::next_chunk] of the tracks in `dir`, done as `tracks` says, at `now_ms` on the
/// meeting's clock.
fn live_chunk(dir: &Path, tracks: &mut Tracks, now_ms: u64) -> Result<(Option<Chunk>, bool)> {
  let mut sides = [Side::Me, Side::Them];
  sides.sort_by_key(|&side| tracks.get(side).done_ms);
  let (mut chunk, mut speech) = (None, false);
  for side in sides {
    let path = dir.join(side.wav());
    let (_, len) = audio::read_part(&path, 0, 0)?;
    let (info, end_ms) = (tracks.get_mut(side), len / 16);
    if end_ms > info.done_ms + BACKLOG_MS {
      skip_ahead(&path, info, end_ms)?;
    }

    let read = (LIVE_MAX_MS as usize + 1000) * 16;
    let (pcm, _) = audio::read_part(&path, info.done_ms * 16, read)?;
    let mut clip = Clip::analyze(pcm);
    speech |= clip.has_speech();
    if chunk.is_none()
      && let Some(end) = live_end(&clip, now_ms > end_ms + ENDED_MS)
    {
      clip.pcm.truncate(end);
      chunk = Some(Chunk::new(side, info.done_ms, clip.pcm));
    }
  }

  Ok((chunk, speech))
}

/// Where a chunk of `clip`, a track from its `done_ms` to where it is written, ends while it
/// records, a sample: in a pause ([Clip::pause_cut]); past [LIVE_MAX_MS] where [wavo::split] cuts
/// it, its quietest moment; with `ended` (silence follows) at its end.
fn live_end(clip: &Clip, ended: bool) -> Option<usize> {
  if let Some(cut) = clip.pause_cut(LIVE_MIN_MS, LIVE_PAUSE_MS) {
    return Some(cut);
  }

  let pcm = &clip.pcm;
  match () {
    _ if pcm.len() > LIVE_MAX_MS as usize * 16 => Some(wavo::split(pcm, LIVE_MAX_MS)[0].end),
    _ if ended && !pcm.is_empty() => Some(pcm.len()),
    _ => None,
  }
}

/// The track in `path` skips ahead to a pause [KEEP_MS] before its end, `end_ms`, else the
/// quietest moment there: `info`'s span from its `done_ms` to there is left for the stop.
fn skip_ahead(path: &Path, info: &mut TrackInfo, end_ms: u64) -> Result<()> {
  let from_ms = end_ms - KEEP_MS;
  let (pcm, _) = audio::read_part(path, from_ms * 16, (LIVE_MAX_MS as usize + 1000) * 16)?;
  let clip = Clip::analyze(pcm);
  let cut = clip.pause_cut(0, LIVE_PAUSE_MS);
  let cut = cut.unwrap_or_else(|| wavo::split(&clip.pcm, LIVE_MAX_MS)[0].end);
  let to_ms = from_ms + cut as u64 / 16;
  let behind = (end_ms - info.done_ms) / 1000;
  info!(
    "meeting: {behind} s behind in {}: {} s left for the stop",
    path.display(),
    (to_ms - info.done_ms) / 1000
  );
  info.skipped.push([info.done_ms, to_ms]);
  info.done_ms = to_ms;
  Ok(())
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
/// manifest can't be written. Those and the ones left so before, oldest first.
pub fn recover(home: &Path) -> Vec<Unfinished> {
  folders(home).into_iter().filter_map(|(dir, manifest)| recovered(&dir, manifest)).collect()
}

fn recovered(dir: &Path, mut manifest: Manifest) -> Option<Unfinished> {
  if manifest.state == State::Recording {
    interrupt(dir, &mut manifest);
    if let Err(e) = manifest.save(dir) {
      warn!("meeting: {e:#}");
    }

    info!("meeting: {} was interrupted at {} ms", dir.display(), manifest.duration_ms);
  }

  let Manifest { state, started_at, duration_ms, .. } = manifest;
  let unfinished = Unfinished { dir: dir.to_owned(), started_at, duration_ms };
  unfinished_state(state).then_some(unfinished)
}

/// A meeting left `recording` (Wavo died, or its stop wasn't saved) as its files are: their headers
/// from their sizes, the longer one's length, where a source was lost, a pause still on closed at
/// the end, and `interrupted`.
fn interrupt(dir: &Path, manifest: &mut Manifest) {
  // Its own files' names, not the manifest's.
  let ms = |samples: u64| samples * 1000 / u64::from(SAMPLE_RATE);
  let ends = [ME, THEM].map(|file| match WavSink::repair(&dir.join(file)) {
    Ok(n) => Some(ms(n)),
    Err(e) => {
      warn!("meeting: {e:#}");
      None
    }
  });
  let duration_ms = ends.into_iter().flatten().max().unwrap_or(0);
  manifest.duration_ms = duration_ms;
  // The last save's mark is a hint: it holds while its file has no sound past it (none came back
  // after that save; a stop that wasn't saved padded the file with silence). Else a track that
  // ends short of the meeting was lost there, as a lost source writes nothing; one that never had
  // a block isn't (its `first_ms` tells that), as live.
  let tracks = [(ME, &mut manifest.tracks.me), (THEM, &mut manifest.tracks.them)];
  for ((file, info), end) in tracks.into_iter().zip(ends) {
    let saved = info.lost_ms.filter(|&from_ms| match sound_after(&dir.join(file), from_ms) {
      Ok(sound) => !sound,
      Err(e) => {
        warn!("meeting: {e:#}");
        true
      }
    });
    let gap = track::GAP.as_millis() as u64;
    let short = end.filter(|end| info.first_ms.is_some() && end + gap < duration_ms);
    info.lost_ms = saved.or(short);
  }

  if let Some(from) = manifest.mic_paused_since.take() {
    manifest.mic_paused.push([from, manifest.duration_ms.max(from)]);
  }

  manifest.state = State::Interrupted;
}

/// Whether a track's file has a sample past `from_ms` that isn't silence. While its source is lost
/// the track writes nothing, then zeros for the gap before the next block, or to the clock at the
/// stop: a file longer than where it was lost may be that silence alone.
fn sound_after(path: &Path, from_ms: u64) -> Result<bool> {
  // From the next ms: `from_ms` is where its last block ended, rounded down.
  let mut at = (from_ms + 1) * 16;
  loop {
    let (pcm, len) = audio::read_part(path, at, CHUNK_MS as usize * 16)?;
    if pcm.iter().any(|&s| s != 0.0) {
      return Ok(true);
    }

    at += pcm.len() as u64;
    if pcm.is_empty() || at >= len {
      return Ok(false);
    }
  }
}

/// The meetings in `home` with their manifests, oldest first; a folder without a readable manifest
/// is left alone.
pub fn folders(home: &Path) -> Vec<(PathBuf, Manifest)> {
  let Ok(dirs) = fs::read_dir(home.join(FOLDER)) else { return Vec::new() };
  let dirs = dirs.flatten().map(|e| e.path()).filter(|p| p.is_dir());
  let mut list: Vec<_> = dirs
    .filter_map(|dir| match Manifest::load(&dir) {
      Ok(manifest) => Some((dir, manifest)),
      Err(e) => {
        warn!("meeting: {e:#}");
        None
      }
    })
    .collect();
  list.sort_by_key(|(_, m)| m.started_at);
  list
}

/// Interrupted, or still `recording` on the disk when that couldn't be written.
fn unfinished_state(state: State) -> bool {
  matches!(state, State::Interrupted | State::Recording)
}

/// A meeting whose stop failed, as the disk has it: unfinished while its manifest still says
/// `recording` (the disk was full), for the person to finish or delete; `None` once it says
/// anything else.
pub fn unfinished(dir: &Path) -> Option<Unfinished> {
  let Manifest { state, started_at, duration_ms, .. } = Manifest::load(dir).ok()?;
  unfinished_state(state).then(|| Unfinished { dir: dir.to_owned(), started_at, duration_ms })
}

/// An unfinished meeting goes on as one stopped: it is transcribed. One whose stop wasn't saved is
/// first what a recovery makes of it.
pub fn finish(dir: &Path) -> Result<()> {
  let mut manifest = Manifest::load(dir)?;
  ensure!(unfinished_state(manifest.state), "{} is not unfinished", dir.display());
  if manifest.state == State::Recording {
    interrupt(dir, &mut manifest);
  }

  manifest.state = State::Stopped;
  manifest.save(dir)
}

/// A meeting's folder goes, its audio and its transcript with it, whatever its state; the session
/// keeps the one recording and those waiting to be transcribed.
pub fn delete(dir: &Path) -> Result<()> {
  fs::remove_dir_all(dir).with_context(|| format!("delete {}", dir.display()))
}

// MARK: Transcription

/// The longest piece of a track the engine gets at once, cut at a pause before it.
const CHUNK_MS: u32 = 60_000;

/// "Me" or "Them".
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Side {
  Me,
  Them,
}

impl Side {
  fn wav(self) -> &'static str {
    match self {
      Self::Me => ME,
      Self::Them => THEM,
    }
  }

  /// Its words, a line per chunk.
  fn words(self) -> &'static str {
    match self {
      Self::Me => "me.words.jsonl",
      Self::Them => "them.words.jsonl",
    }
  }
}

impl Tracks {
  pub fn get(&self, side: Side) -> &TrackInfo {
    match side {
      Side::Me => &self.me,
      Side::Them => &self.them,
    }
  }

  fn get_mut(&mut self, side: Side) -> &mut TrackInfo {
    match side {
      Side::Me => &mut self.me,
      Side::Them => &mut self.them,
    }
  }
}

/// A piece of a track for the engine: its audio, none when it has no speech.
#[derive(Debug)]
pub struct Chunk {
  pub side: Side,
  pub from_ms: u64,
  pub to_ms: u64,
  pub pcm: Vec<f32>,
}

impl Chunk {
  /// `pcm` of `side`'s track from `from_ms` on.
  fn new(side: Side, from_ms: u64, pcm: Vec<f32>) -> Self {
    let to_ms = from_ms + (pcm.len() as u64).div_ceil(16);
    let clip = Clip::analyze(pcm);
    let pcm = if clip.has_speech() { clip.pcm } else { Vec::new() };
    Self { side, from_ms, to_ms, pcm }
  }
}

/// A line of a words file: a chunk's words on the meeting's clock.
#[derive(Debug, Serialize, Deserialize)]
struct Line {
  from_ms: u64,
  to_ms: u64,
  words: Vec<Word>,
}

/// A meeting whose transcription failed: Try Again goes on from where it stopped, Delete removes
/// it.
#[derive(Debug, Clone, PartialEq)]
pub struct Failed {
  pub dir: PathBuf,
  /// Unix ms; `None` when its manifest can't be read.
  pub started_at: Option<i64>,
  pub error: String,
}

/// The meetings in `home` after a start.
#[derive(Debug, Default)]
pub struct Pending {
  /// Stopped, their text not written yet, the oldest first.
  pub stopped: Vec<PathBuf>,
  /// Their transcription failed.
  pub failed: Vec<Failed>,
  /// The newest one's transcript.
  pub last: Option<PathBuf>,
}

pub fn pending(home: &Path) -> Pending {
  let mut pending = Pending::default();
  for (dir, manifest) in folders(home) {
    match manifest.state {
      State::Stopped | State::Transcribing => pending.stopped.push(dir),
      State::Failed => {
        let error = manifest.error.unwrap_or_default();
        pending.failed.push(Failed { dir, started_at: Some(manifest.started_at), error });
      }
      State::Done => pending.last = Some(dir.join(TRANSCRIPT)),
      State::Recording | State::Interrupted => {}
    }
  }

  pending
}

/// The meeting's transcription failed with `error`: it says so on the disk too, if it can.
pub fn fail(dir: &Path, error: &str) -> Failed {
  let started_at = match Manifest::load(dir) {
    Ok(mut manifest) => {
      (manifest.state, manifest.error) = (State::Failed, Some(error.to_owned()));
      if let Err(e) = manifest.save(dir) {
        warn!("meeting: {e:#}");
      }

      Some(manifest.started_at)
    }
    // Left as it is, as [recover] leaves one it can't read.
    Err(e) => {
      warn!("meeting: {e:#}");
      None
    }
  };

  Failed { dir: dir.to_owned(), started_at, error: error.to_owned() }
}

/// A failed meeting goes on as one stopped: its transcription from where it stopped. Its manifest
/// says it is still being transcribed when [fail] could not save it (a full disk). With `model`, a
/// failed or transcribed one starts over by it: its words go, its voices' turns and names stay.
pub fn retry(dir: &Path, model: Option<&str>) -> Result<()> {
  let mut manifest = Manifest::load(dir)?;
  match model {
    None => {
      let failed = matches!(manifest.state, State::Failed | State::Stopped | State::Transcribing);
      ensure!(failed, "{} has not failed", dir.display());
    }
    Some(model) => {
      let ended = matches!(manifest.state, State::Done | State::Failed);
      ensure!(ended, "{} is not transcribed", dir.display());
      for side in [Side::Me, Side::Them] {
        let info = manifest.tracks.get_mut(side);
        (info.done_ms, info.skipped) = (0, Vec::new());
      }

      (manifest.model, manifest.language) = (Some(model.to_owned()), None);
    }
  }

  (manifest.state, manifest.error) = (State::Stopped, None);
  manifest.save(dir)
}

/// A stopped meeting being transcribed a chunk at a time: a chunk's words are appended to its
/// track's words file and synced, then its end is the track's `done_ms` in the manifest, which a
/// resume goes on from.
pub struct Transcribing {
  pub dir: PathBuf,
  pub manifest: Manifest,
  /// The manifest's saves that failed in a row, and when the first one did.
  failing: Option<(u32, Instant)>,
}

impl Transcribing {
  /// A stopped meeting, or one stopped midway: the lines of a words file past its track's
  /// `done_ms` or in a span it skipped (a crash before the manifest was saved) and a half line
  /// go; the rest in order.
  pub fn open(dir: &Path) -> Result<Self> {
    let mut manifest = Manifest::load(dir)?;
    let stopped = matches!(manifest.state, State::Stopped | State::Transcribing);
    ensure!(stopped, "{} is not to be transcribed", dir.display());
    for side in [Side::Me, Side::Them] {
      let info = manifest.tracks.get(side);
      let lines = lines(&dir.join(side.words()))?;
      let kept: Vec<_> = lines.into_iter().filter(|l| info.has(l)).collect();
      let mut text = Vec::new();
      for line in &kept {
        text.extend(serde_json::to_vec(line)?);
        text.push(b'\n');
      }

      replace(&dir.join(side.words()), &text)?;
    }

    manifest.state = State::Transcribing;
    let mut transcribing = Self { dir: dir.to_owned(), manifest, failing: None };
    transcribing.save()?;
    Ok(transcribing)
  }

  /// The manifest saved. One that fails is tried again with the next, as a recording's: the
  /// transcription fails at the [SAVES]th in a row, once they have failed as long as a recording's
  /// would ([SYNC] apart; chunks without speech are saved milliseconds apart). Until a save comes
  /// through, a resume goes on from the last one: the chunks' words are in their files already.
  fn save(&mut self) -> Result<()> {
    let Err(e) = self.manifest.save(&self.dir) else {
      self.failing = None;
      return Ok(());
    };

    let (failed, since) = self.failing.get_or_insert((0, Instant::now()));
    *failed += 1;
    if *failed >= SAVES && since.elapsed() >= SYNC * (SAVES - 1) {
      return Err(e);
    }

    warn!("meeting: {e:#}");
    Ok(())
  }

  /// The next chunk: a span skipped while it recorded first, the oldest; then the track behind's
  /// from its `done_ms`. Up to [CHUNK_MS] cut at a pause; `None` once both are done.
  pub fn next(&self) -> Result<Option<Chunk>> {
    let tracks = &self.manifest.tracks;
    let skipped =
      [Side::Me, Side::Them].map(|side| Some((side, *tracks.get(side).skipped.first()?)));
    if let Some((side, [from_ms, to_ms])) = skipped.into_iter().flatten().min_by_key(|s| s.1[0]) {
      return chunk(&self.dir, side, from_ms, Some(to_ms)).map(Some);
    }

    let mut next = None;
    for side in [Side::Me, Side::Them] {
      let done_ms = tracks.get(side).done_ms;
      let (_, len) = audio::read_part(&self.dir.join(side.wav()), 0, 0)?;
      if done_ms * 16 < len && next.is_none_or(|(_, behind)| done_ms < behind) {
        next = Some((side, done_ms));
      }
    }

    let Some((side, from_ms)) = next else { return Ok(None) };
    chunk(&self.dir, side, from_ms, None).map(Some)
  }

  /// A chunk's words, from the start of its audio, into its track's words file, synced; then its
  /// end into the manifest.
  pub fn done(&mut self, chunk: &Chunk, words: Vec<Word>) -> Result<()> {
    append(&self.dir, chunk, words)?;
    self.manifest.tracks.get_mut(chunk.side).transcribed(chunk);
    self.save()
  }

  /// How much of both tracks is done, in percent.
  pub fn percent(&self) -> u8 {
    let tracks = &self.manifest.tracks;
    let done = (tracks.me.transcribed_ms() + tracks.them.transcribed_ms()) as f64;
    (done * 50.0 / self.manifest.duration_ms.max(1) as f64).min(100.0) as u8
  }

  /// "Them" has words to tell apart by voice ([diarize]), and no turns yet.
  pub fn needs_turns(&self) -> bool {
    let words = fs::metadata(self.dir.join(Side::Them.words())).map_or(0, |m| m.len());
    words > 0 && !self.dir.join(TURNS).exists()
  }

  /// The words into `transcript.md`, with "Them"'s voices as [Options::speakers] asks, then
  /// `done`; the transcript's path. A `done` that wasn't saved goes on from the last save at the
  /// next start, which writes the transcript again.
  pub fn finish(&mut self, options: Options) -> Result<PathBuf> {
    let (me, them) = (words(&self.dir, Side::Me)?, words(&self.dir, Side::Them)?);
    let file = self.dir.join(TURNS);
    let turns: Vec<Turn> = match options.speakers && file.exists() {
      true => serde_json::from_slice(&fs::read(&file)?)
        .with_context(|| format!("parse {}", file.display()))?,
      false => Vec::new(),
    };
    let parts = meeting_text::parts(&self.manifest, &me, &them, &turns, options);
    let text = meeting_text::markdown(&self.manifest, &parts);
    let path = self.dir.join(TRANSCRIPT);
    replace(&path, text.as_bytes())?;
    self.manifest.state = State::Done;
    self.save()?;
    Ok(path)
  }
}

/// Who speaks when in the meeting's "Them", by the diarization model in `model`, into [TURNS]:
/// the whole track at once, as the model numbers the voices within one run.
pub fn diarize(dir: &Path, loader: &dyn Loader, model: &Path) -> Result<()> {
  let pcm = audio::read_wav(&dir.join(THEM))?;
  let started = Instant::now();
  let turns = loader.diarize(model, &pcm)?;
  let seconds = pcm.len() / SAMPLE_RATE as usize;
  info!("meeting: {seconds} s of \"Them\" diarized in {:.1?}", started.elapsed());
  replace(&dir.join(TURNS), &serde_json::to_vec(&turns)?)
}

/// A transcribed meeting's parts as its transcript has them: the dictations in it, the echo out,
/// "Them" by voice where it was told apart.
pub fn parts(dir: &Path, manifest: &Manifest) -> Result<Vec<Part>> {
  let (me, them) = (words(dir, Side::Me)?, words(dir, Side::Them)?);
  let file = dir.join(TURNS);
  let turns: Vec<Turn> = match file.exists() {
    true => serde_json::from_slice(&fs::read(&file)?)
      .with_context(|| format!("parse {}", file.display()))?,
    false => Vec::new(),
  };
  Ok(meeting_text::parts(manifest, &me, &them, &turns, SHOWN))
}

/// What the window shows of a meeting: the echo out, its dictations, "Them" by voice where it was
/// told apart.
const SHOWN: Options = Options { echo: true, dictations: true, speakers: true };

/// Gives "Them"'s voice `speaker` a name, `""` takes it off: in the manifest, and in the
/// transcript written again. Only a transcribed meeting's.
pub fn name_voice(dir: &Path, speaker: u32, name: &str) -> Result<()> {
  let mut manifest = Manifest::load(dir)?;
  ensure!(manifest.state == State::Done, "{} is not transcribed", dir.display());
  match name.trim() {
    "" => _ = manifest.names.remove(&speaker),
    name => _ = manifest.names.insert(speaker, name.to_owned()),
  }

  manifest.save(dir)?;
  let parts = parts(dir, &manifest)?;
  replace(&dir.join(TRANSCRIPT), meeting_text::markdown(&manifest, &parts).as_bytes())
}

/// A track's words so far, in order.
pub fn words(dir: &Path, side: Side) -> Result<Vec<Word>> {
  Ok(lines(&dir.join(side.words()))?.into_iter().flat_map(|l| l.words).collect())
}

/// A words file's lines in order of their start (a span skipped while it recorded is written last),
/// without a half one a crash left; none without the file.
fn lines(path: &Path) -> Result<Vec<Line>> {
  let bytes = match fs::read(path) {
    Ok(bytes) => bytes,
    Err(e) if e.kind() == io::ErrorKind::NotFound => return Ok(Vec::new()),
    Err(e) => return Err(e).with_context(|| format!("read {}", path.display())),
  };

  // By line, not as text: the half one may end inside a character.
  let split = bytes.split(|&b| b == b'\n');
  let mut lines: Vec<Line> = split.filter_map(|l| serde_json::from_slice(l).ok()).collect();
  lines.sort_by_key(|l| l.from_ms);
  Ok(lines)
}

/// The chunk of `side`'s track in `dir` from `from_ms`: up to [CHUNK_MS] cut at a pause before it,
/// and to `to_ms` at most. A span past the file's end (a power loss took it) is done at once.
fn chunk(dir: &Path, side: Side, from_ms: u64, to_ms: Option<u64>) -> Result<Chunk> {
  let span = to_ms.map_or(usize::MAX, |to| to.saturating_sub(from_ms) as usize * 16);
  let read = span.min(2 * CHUNK_MS as usize * 16);
  let (mut pcm, _) = audio::read_part(&dir.join(side.wav()), from_ms * 16, read)?;
  pcm.truncate(wavo::split(&pcm, CHUNK_MS)[0].end);
  let mut chunk = Chunk::new(side, from_ms, pcm);
  if let Some(to_ms) = to_ms.filter(|_| chunk.to_ms == from_ms) {
    chunk.to_ms = to_ms;
  }

  Ok(chunk)
}

/// A chunk's words, from the start of its audio, into its track's words file as a line, synced;
/// the words on the meeting's clock.
fn append(dir: &Path, chunk: &Chunk, words: Vec<Word>) -> Result<Vec<Word>> {
  if words.is_empty() {
    return Ok(words);
  }

  let shift =
    |w: Word| Word { start_ms: w.start_ms + chunk.from_ms, end_ms: w.end_ms + chunk.from_ms, ..w };
  let words = words.into_iter().map(shift).collect();
  let line = Line { from_ms: chunk.from_ms, to_ms: chunk.to_ms, words };
  let mut text = serde_json::to_vec(&line)?;
  text.push(b'\n');
  let path = dir.join(chunk.side.words());
  let mut file = File::options().create(true).append(true).open(&path)?;
  file.write_all(&text).with_context(|| format!("write {}", path.display()))?;
  file.sync_data()?;
  Ok(line.words)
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
  use std::ops::ControlFlow;

  use wavo::Backend;

  use super::*;
  use crate::audio::read_wav;
  use crate::engine::{Loader, Wavo};
  use crate::meeting_text::Part;
  use crate::testing::{
    TempDir, bursts, fixture, model_call, model_diarizer, model_en, model_vad, poll, sounds, wer,
    write_wav,
  };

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
    // Where each source's first sound is on the meeting's clock: from when it opened, however
    // long the machine took to open it.
    let opened_ms = |tee: &Tee| tee.opened().since.unwrap().duration_since(started).as_millis();
    let (me_from, them_from) = (opened_ms(&meeting.mic().unwrap()), opened_ms(meeting.system()));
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
    assert!(u128::from(me.first_ms.unwrap()).abs_diff(me_from) <= 50, "{me:?} from {me_from}");
    let them_first = u128::from(them.first_ms.unwrap());
    assert!(them_first.abs_diff(them_from + 384) <= 50, "{them:?} from {them_from}");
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
  }

  /// A pause still on is in the manifest at each sync; one Wavo died in, or whose stop wasn't
  /// saved, is closed at the end of the files by the recovery or by Finish, and so is in the
  /// transcript.
  #[test]
  fn a_pause_still_on_is_kept() {
    let home = TempDir::new("meeting-pause-on");
    let system = Source::System(Some("/nonexistent/system.wav".into()));
    let mut meeting = Meeting::start(home.path(), None, system).unwrap();
    thread::sleep(Duration::from_millis(300));
    meeting.pause_mic(true);
    assert!(meeting.mic_paused());
    meeting.shared.save(Instant::now()).unwrap();
    let dir = meeting.dir().to_owned();
    let synced = Manifest::load(&dir).unwrap();
    let from = synced.mic_paused_since.unwrap();
    // The sleeps run late under a loaded test run.
    assert!(from.abs_diff(300) <= 100 && synced.mic_paused.is_empty(), "{synced:?}");
    thread::sleep(Duration::from_millis(300));
    let (_, stopped) = meeting.stop().unwrap();
    let [[_, to]] = stopped.mic_paused[..] else { panic!("{:?}", stopped.mic_paused) };
    assert!(to.abs_diff(stopped.duration_ms) <= 20 && stopped.mic_paused_since.is_none());

    // Wavo died after that sync: closed where the files end.
    synced.save(&dir).unwrap();
    assert_eq!(recover(home.path()).len(), 1);
    let recovered = Manifest::load(&dir).unwrap();
    assert_eq!(recovered.mic_paused, [[from, recovered.duration_ms]]);
    assert_eq!(recovered.mic_paused_since, None);
    assert!(recovered.duration_ms.abs_diff(stopped.duration_ms) <= 20, "{recovered:?}");
    // Its stop wasn't saved: Finish closes it as well.
    synced.save(&dir).unwrap();
    finish(&dir).unwrap();
    let finished = Manifest::load(&dir).unwrap();
    assert_eq!((finished.state, finished.mic_paused), (State::Stopped, recovered.mic_paused));
  }

  /// A microphone lost and not back (unplugged): the manifest says from when at each sync and at
  /// the stop, so the transcript's "no microphone" runs to the end, also after a recovery or the
  /// Finish of a stop that wasn't saved, its tail silence to the stop. One back after that sync,
  /// before Wavo died, has sound in "Me" past it: the recovery drops it.
  #[test]
  fn a_lost_microphone_is_kept_until_it_is_back() {
    for back in [false, true] {
      let home = TempDir::new("meeting-mic-lost");
      let mic = home.path().join("mic.wav");
      let pcm = clicked(30.0, 10.0);
      write_wav(&mic, &pcm);
      let system = Source::System(Some("/nonexistent/system.wav".into()));
      let meeting = Meeting::start(home.path(), Some(Source::File(mic.clone())), system).unwrap();
      thread::sleep(Duration::from_millis(500));
      fs::remove_file(&mic).unwrap();
      meeting.mic().unwrap().fail("unplugged");
      thread::sleep(Duration::from_millis(1_000));
      meeting.shared.save(Instant::now()).unwrap();
      let dir = meeting.dir().to_owned();
      let synced = Manifest::load(&dir).unwrap();
      let lost = synced.tracks.me.lost_ms.unwrap();
      // The sleeps run late under a loaded test run.
      assert!(lost.abs_diff(500) <= 150, "lost at {lost} ms");
      if back {
        // Whole at once: the Tee tries it again every second.
        let tmp = home.path().join("mic.tmp.wav");
        write_wav(&tmp, &pcm);
        fs::rename(&tmp, &mic).unwrap();
        let tee = meeting.mic().unwrap();
        poll("back", Duration::from_secs(5), || (tee.opened().streams == 2).then_some(()));
        thread::sleep(Duration::from_millis(300));
      }

      let (_, stopped) = meeting.stop().unwrap();
      let want = (!back).then_some(lost);
      assert_eq!(stopped.tracks.me.lost_ms, want, "back: {back}");
      // Wavo died after that sync, or the stop wasn't saved.
      synced.save(&dir).unwrap();
      assert_eq!(recover(home.path()).len(), 1);
      assert_eq!(Manifest::load(&dir).unwrap().tracks.me.lost_ms, want, "back: {back}");
    }
  }

  /// Where a recovery finds "Me" lost, against a "Them" of 10 s: the last save's mark while "Me"
  /// has no sound past it (lost at the crash, or padded by a stop that wasn't saved); else where
  /// "Me" ends short (lost after that save; back and lost again); none when it runs to the end, or
  /// when it never started, which the transcript's "no microphone" from the start tells, once.
  #[test]
  fn a_recovery_finds_where_the_microphone_was_lost() {
    let home = TempDir::new("meeting-lost-recovery");
    let s = |seconds: f64| vec![0.01; (seconds * 16_000.0) as usize];
    let z = |seconds: f64| vec![0.0; (seconds * 16_000.0) as usize];
    let cases = [
      ("at the crash", s(1.0), Some(0), Some(1_000), Some(1_000)),
      ("padded by the stop", [s(1.0), z(9.0)].concat(), Some(0), Some(1_000), Some(1_000)),
      ("after the save", s(4.0), Some(0), None, Some(4_000)),
      ("back", [s(1.0), z(2.0), s(7.0)].concat(), Some(0), Some(1_000), None),
      ("back and lost again", [s(1.0), z(2.0), s(1.0)].concat(), Some(0), Some(1_000), Some(4_000)),
      ("never lost", s(10.0), Some(0), None, None),
      ("never started", Vec::new(), None, None, None),
    ];
    for (name, me, first_ms, saved, want) in cases {
      let dir = home.path().join(FOLDER).join(name);
      fs::create_dir_all(&dir).unwrap();
      write_wav(&dir.join(ME), &me);
      write_wav(&dir.join(THEM), &s(10.0));
      let mut manifest = Manifest { state: State::Recording, ..Manifest::default() };
      manifest.tracks.me = TrackInfo { first_ms, lost_ms: saved, ..TrackInfo::default() };
      manifest.save(&dir).unwrap();
      recover(home.path());
      let recovered = Manifest::load(&dir).unwrap();
      assert_eq!((recovered.tracks.me.lost_ms, recovered.duration_ms), (want, 10_000), "{name}");

      let no_mic = |p: &Part| match p {
        Part::NoMic { from_ms, to_ms } => Some((*from_ms, *to_ms)),
        _ => None,
      };
      let options = Options { echo: true, dictations: true, speakers: true };
      let parts = meeting_text::parts(&recovered, &[], &[], &[], options);
      let got: Vec<_> = parts.iter().filter_map(no_mic).collect();
      let from = if first_ms.is_none() { Some(0) } else { want };
      assert_eq!(got, Vec::from_iter(from.map(|from| (from, 10_000))), "{name}");
    }
  }

  /// Delete takes a meeting whatever its state, also one whose manifest can't be read (its
  /// transcription failed on that).
  #[test]
  fn a_meeting_is_deleted_whatever_its_state() {
    let home = TempDir::new("meeting-delete");
    let states = [State::Interrupted, State::Recording, State::Failed, State::Transcribing];
    let states = states.map(Some).into_iter().chain([None, Some(State::Done)]);
    for state in states {
      let dir = home.path().join(format!("{state:?}"));
      fs::create_dir_all(&dir).unwrap();
      match state {
        Some(state) => Manifest { state, ..Manifest::default() }.save(&dir).unwrap(),
        None => fs::write(dir.join(MANIFEST), "{ not json").unwrap(),
      }

      delete(&dir).unwrap();
      assert!(!dir.exists(), "{state:?}");
    }
  }

  /// Runs `t` to its end as an engine that hears [sounds], the chunks' sides and spans in order;
  /// each chunk is from the track behind and at most a minute long.
  fn transcribe(t: &mut Transcribing) -> Vec<(Side, u64, u64, bool)> {
    let mut chunks = Vec::new();
    while let Some(chunk) = t.next().unwrap() {
      let Chunk { side, from_ms, to_ms, .. } = chunk;
      assert!(to_ms - from_ms <= u64::from(CHUNK_MS), "{chunk:?}");
      let other = t.manifest.tracks.get(if side == Side::Me { Side::Them } else { Side::Me });
      assert!(from_ms <= other.done_ms || other.done_ms >= t.manifest.duration_ms, "{chunk:?}");
      chunks.push((side, from_ms, to_ms, !chunk.pcm.is_empty()));
      let words = sounds(&chunk.pcm, "w");
      t.done(&chunk, words).unwrap();
    }

    chunks
  }

  /// A failure whose manifest can't be read leaves the file as it is, not an empty one for Try
  /// Again to start over from.
  #[test]
  fn a_failure_leaves_an_unreadable_manifest_alone() {
    let home = TempDir::new("meeting-fail-unreadable");
    let path = home.path().join(MANIFEST);
    fs::write(&path, "{ not json").unwrap();
    let failed = fail(home.path(), "no disk");
    assert_eq!((failed.started_at, failed.error.as_str()), (None, "no disk"));
    assert_eq!(fs::read_to_string(&path).unwrap(), "{ not json");
  }

  /// A manifest that can't be saved (a scanner holds it on Windows; here a folder is in the way of
  /// its temp file) fails no chunk: the words are in their file, and the next save catches up. Only
  /// [SAVES] in a row, failing as long as a recording's, fail the transcription.
  #[test]
  fn a_transcription_outlasts_failed_saves() {
    let home = TempDir::new("meeting-saves");
    let dir = home.path().join("m");
    fs::create_dir_all(&dir).unwrap();
    write_wav(&dir.join(ME), &bursts(140.0, &[5.0, 75.0]));
    write_wav(&dir.join(THEM), &bursts(140.0, &[]));
    let manifest = Manifest { state: State::Stopped, duration_ms: 140_000, ..Manifest::default() };
    manifest.save(&dir).unwrap();
    let mut t = Transcribing::open(&dir).unwrap();
    let tmp = dir.join(format!("{MANIFEST}.tmp"));
    let step = |t: &mut Transcribing| {
      let chunk = t.next().unwrap().unwrap();
      let words = sounds(&chunk.pcm, "w");
      t.done(&chunk, words)
    };

    fs::create_dir(&tmp).unwrap();
    step(&mut t).unwrap();
    assert_eq!(words(&dir, Side::Me).unwrap().len(), 1, "the chunk's words are in");
    assert_eq!(Manifest::load(&dir).unwrap().tracks.me.done_ms, 0, "its end isn't");
    fs::remove_dir(&tmp).unwrap();
    step(&mut t).unwrap();
    assert_eq!(Manifest::load(&dir).unwrap(), t.manifest, "caught up");

    fs::create_dir(&tmp).unwrap();
    for _ in 0..SAVES {
      t.save().unwrap();
    }

    let (_, since) = t.failing.as_mut().unwrap();
    *since -= SYNC * SAVES;
    assert!(t.save().is_err(), "as many and as long as a recording's");
  }

  /// Try Again goes on with a failed meeting, also one whose failure didn't reach the disk; a done
  /// one has not failed.
  #[test]
  fn a_failure_not_saved_is_tried_again() {
    let home = TempDir::new("meeting-retry");
    for (state, ok) in [(State::Failed, true), (State::Transcribing, true), (State::Done, false)] {
      let error = Some("no disk".to_owned());
      Manifest { state, error: error.clone(), ..Manifest::default() }.save(home.path()).unwrap();
      assert_eq!(retry(home.path(), None).is_ok(), ok, "{state:?}");
      let saved = Manifest::load(home.path()).unwrap();
      let expected = if ok { (State::Stopped, None) } else { (state, error) };
      assert_eq!((saved.state, saved.error), expected, "{state:?}");
    }
  }

  /// Transcribe Again by a model starts a transcribed or failed meeting over by it: its tracks
  /// from the start, its names kept; not one recording, unfinished or being transcribed.
  #[test]
  fn a_meeting_is_transcribed_again_from_the_start() {
    let home = TempDir::new("meeting-again");
    let names = BTreeMap::from([(0, "Anna".to_owned())]);
    let states = [State::Recording, State::Interrupted, State::Stopped, State::Transcribing];
    for state in states.into_iter().chain([State::Done, State::Failed]) {
      let mut m = Manifest { state, model: Some("parakeet-v3".into()), ..Manifest::default() };
      (m.tracks.me.done_ms, m.tracks.them.done_ms, m.names) = (9_000, 7_000, names.clone());
      m.save(home.path()).unwrap();
      let ok = matches!(state, State::Done | State::Failed);
      assert_eq!(retry(home.path(), Some("gigaam-v3")).is_ok(), ok, "{state:?}");
      let saved = Manifest::load(home.path()).unwrap();
      let again = (State::Stopped, Some("gigaam-v3".to_owned()), 0, 0);
      let tracks = &saved.tracks;
      let got = (saved.state, saved.model, tracks.me.done_ms, tracks.them.done_ms);
      assert_eq!(got, if ok { again } else { (state, m.model, 9_000, 7_000) }, "{state:?}");
      assert_eq!(saved.names, names);
    }
  }

  /// A stopped meeting is transcribed in chunks of up to a minute cut at a pause, from the track
  /// behind; one without speech never reaches the engine; the words land on the meeting's clock,
  /// each once. A resume drops a line a crash left past its track's `done_ms`, and a half line.
  #[test]
  fn a_meeting_is_transcribed_in_chunks() {
    let home = TempDir::new("meeting-chunks");
    let dir = home.path().join("m");
    fs::create_dir_all(&dir).unwrap();
    let me: Vec<f64> = (0..20).map(|i| 3.0 + f64::from(i) * 7.0).collect();
    let them = [5.0, 15.0];
    write_wav(&dir.join(ME), &bursts(140.0, &me));
    write_wav(&dir.join(THEM), &bursts(140.0, &them));
    let manifest = Manifest { state: State::Stopped, duration_ms: 140_000, ..Manifest::default() };
    manifest.save(&dir).unwrap();

    let mut t = Transcribing::open(&dir).unwrap();
    assert_eq!(Manifest::load(&dir).unwrap().state, State::Transcribing);
    let chunks = transcribe(&mut t);
    assert_eq!(t.percent(), 100);
    let sides: Vec<_> = chunks.iter().map(|c| c.0).collect();
    assert_eq!(sides, [Side::Me, Side::Them].repeat(3), "{chunks:?}");
    let speech: Vec<_> = chunks.iter().map(|c| c.3).collect();
    assert_eq!(speech, [true, true, true, false, true, false], "{chunks:?}");

    let starts =
      |side| -> Vec<u64> { words(&dir, side).unwrap().iter().map(|w| w.start_ms).collect() };
    let at = |s: &[f64]| -> Vec<u64> { s.iter().map(|s| (s * 1000.0) as u64).collect() };
    let near = |got: Vec<u64>, want: Vec<u64>| {
      assert_eq!(got.len(), want.len(), "{got:?}");
      assert!(got.iter().zip(&want).all(|(g, w)| g.abs_diff(*w) <= 1), "{got:?}");
    };
    near(starts(Side::Me), at(&me));
    near(starts(Side::Them), at(&them));
    t.finish(Options { echo: true, dictations: true, speakers: true }).unwrap();
    assert_eq!(Manifest::load(&dir).unwrap().state, State::Done);
    assert!(fs::read_to_string(dir.join(TRANSCRIPT)).unwrap().contains("**Them** [00:00:05] w"));

    // A crash after the second chunk of "Me" went into its file, before its end into the manifest;
    // and half a line, cut inside a character.
    let mut manifest = Manifest::load(&dir).unwrap();
    (manifest.state, manifest.tracks.me.done_ms) = (State::Transcribing, chunks[0].2);
    manifest.save(&dir).unwrap();
    let mut file = File::options().append(true).open(dir.join(Side::Them.words())).unwrap();
    file.write_all(b"{\"from_ms\":0,\"to_ms\":9,\"words\":[{\"text\":\"\xd0").unwrap();
    let mut t = Transcribing::open(&dir).unwrap();
    assert!(starts(Side::Me).len() < me.len(), "cut back to its done_ms");
    assert_eq!(transcribe(&mut t).len(), 2, "the rest of \"Me\"");
    near(starts(Side::Me), at(&me));
    near(starts(Side::Them), at(&them));
  }

  /// The chunks of the tracks in `dir` while they record, done as `tracks` says, at `now_ms`, in
  /// turn until none: each one's side, span and whether it has speech; their words ([sounds]) into
  /// the words files, as [Meeting::chunk_done] does.
  fn live(dir: &Path, tracks: &mut Tracks, now_ms: u64) -> Vec<(Side, u64, u64, bool)> {
    let mut chunks = Vec::new();
    while let Some(chunk) = live_chunk(dir, tracks, now_ms).unwrap().0 {
      append(dir, &chunk, sounds(&chunk.pcm, "w")).unwrap();
      tracks.get_mut(chunk.side).transcribed(&chunk);
      chunks.push((chunk.side, chunk.from_ms, chunk.to_ms, !chunk.pcm.is_empty()));
    }

    chunks
  }

  /// The ms each of `at` s is.
  fn ms(at: &[f64]) -> Vec<u64> {
    at.iter().map(|s| (s * 1000.0).round() as u64).collect()
  }

  /// Within a ms of each other, one for one.
  fn near(got: &[u64], want: &[u64]) -> bool {
    got.len() == want.len() && got.iter().zip(want).all(|(g, w)| g.abs_diff(*w) <= 1)
  }

  /// While a meeting records, a track is cut in its first pause past 6 s; speech without one past
  /// 15 s at its quietest moment; never in a word. Silence goes in chunks without speech, the
  /// engine never gets. The track behind goes first; what is written past the last pause waits
  /// until the file is behind the clock (nothing plays), then goes whole; until then its speech
  /// is said to wait.
  #[test]
  fn a_recording_is_cut_as_it_is_written() {
    let home = TempDir::new("meeting-live");
    let dir = home.path();
    // "Me" says a word every 2 s; "Them" one every 0.7 s, too close for a pause.
    let me: Vec<f64> = (0..10).map(|i| 1.0 + 2.0 * f64::from(i)).collect();
    let them: Vec<f64> = (0..28).map(|i| 0.7 * f64::from(i)).collect();
    write_wav(&dir.join(ME), &bursts(22.0, &me));
    write_wav(&dir.join(THEM), &bursts(22.0, &them));
    let mut tracks = Tracks::default();
    let chunks = live(dir, &mut tracks, 22_000);

    let sides: Vec<_> = chunks.iter().map(|c| c.0).collect();
    assert_eq!(sides[..2], [Side::Me, Side::Them], "{chunks:?}");
    for &(side, from_ms, to_ms, speech) in &chunks {
      let words = if side == Side::Me { &me } else { &them };
      let inside = |at: &f64| ((at * 1000.0) as u64..(at * 1000.0) as u64 + 500).contains(&to_ms);
      assert!(!words.iter().any(inside), "{side:?} cut in a word at {to_ms}: {chunks:?}");
      assert!(speech && to_ms - from_ms >= 6_000 && to_ms - from_ms <= 15_000, "{chunks:?}");
    }

    let first = chunks.iter().find(|c| c.0 == Side::Them).unwrap();
    assert!(first.2 >= 7_500, "\"Them\" at its quietest past 7.5 s: {chunks:?}");
    // "Me"'s last word, less than 6 s past its last cut, waits for more.
    let done = [tracks.me.done_ms, tracks.them.done_ms];
    assert!((16_000..19_000).contains(&done[0]) && done[1] > 21_000, "{done:?}");
    let waits = |tracks: &Tracks, now_ms| live_chunk(dir, &mut tracks.clone(), now_ms).unwrap();
    assert!(matches!(waits(&tracks, 22_000), (None, true)), "the word waits for its text");
    let starts =
      |side| -> Vec<u64> { words(dir, side).unwrap().iter().map(|w| w.start_ms).collect() };
    assert!(near(&starts(Side::Me), &ms(&me[..9])), "{:?}", starts(Side::Me));
    assert!(near(&starts(Side::Them), &ms(&them)), "{:?}", starts(Side::Them));

    let ended = live(dir, &mut tracks, 24_100);
    let ends: Vec<_> = ended.iter().map(|c| (c.0, c.2, c.3)).collect();
    assert_eq!(ends, [(Side::Me, 22_000, true), (Side::Them, 22_000, false)], "{ended:?}");
    assert!(live(dir, &mut tracks, 30_000).is_empty());
    assert!(matches!(waits(&tracks, 30_000), (None, false)), "nothing waits");
    assert!(near(&starts(Side::Me), &ms(&me)), "{:?}", starts(Side::Me));

    // Silence alone, in chunks of nothing past a second.
    let home = TempDir::new("meeting-live-silent");
    write_wav(&home.path().join(ME), &bursts(10.0, &[]));
    write_wav(&home.path().join(THEM), &[]);
    let chunks = live(home.path(), &mut Tracks::default(), 10_000);
    assert!(!chunks.is_empty() && chunks.iter().all(|c| c.0 == Side::Me && !c.3), "{chunks:?}");
    assert!(chunks.last().unwrap().2 >= 9_000, "{chunks:?}");
    let (_, speech) = live_chunk(home.path(), &mut Tracks::default(), 10_000).unwrap();
    assert!(!speech, "silence is no speech");
  }

  /// A recording's text 2 minutes behind skips ahead to a pause half a minute before where its
  /// track is written, the span between left for the stop, which transcribes it first, then the
  /// rest: every word once, in order.
  #[test]
  fn the_text_behind_skips_ahead_and_the_stop_fills_it_in() {
    let home = TempDir::new("meeting-backlog");
    let dir = home.path().join("m");
    fs::create_dir_all(&dir).unwrap();
    let me: Vec<f64> = (0..100).map(|i| 1.0 + 2.0 * f64::from(i)).collect();
    let them = [30.0, 190.0];
    write_wav(&dir.join(ME), &bursts(200.0, &me));
    write_wav(&dir.join(THEM), &bursts(200.0, &them));
    let mut tracks = Tracks::default();
    let chunks = live(&dir, &mut tracks, 200_000);
    let [[0, to]] = tracks.me.skipped[..] else { panic!("{:?}", tracks.me) };
    assert!((170_000..186_000).contains(&to), "{to}");
    assert!(!me.iter().any(|at| ((at * 1000.0) as u64..(at * 1000.0) as u64 + 500).contains(&to)));
    let [[0, _]] = tracks.them.skipped[..] else { panic!("{:?}", tracks.them) };
    assert!(chunks.iter().all(|c| c.1 >= 170_000), "{chunks:?}");
    let starts =
      |side| -> Vec<u64> { words(&dir, side).unwrap().iter().map(|w| w.start_ms).collect() };
    assert_eq!(starts(Side::Them), [190_000], "the word before is left");

    let manifest =
      Manifest { state: State::Stopped, duration_ms: 200_000, tracks, ..Manifest::default() };
    manifest.save(&dir).unwrap();
    let mut t = Transcribing::open(&dir).unwrap();
    let mut stopped = Vec::new();
    while let Some(chunk) = t.next().unwrap() {
      stopped.push((chunk.side, chunk.from_ms, chunk.to_ms));
      let words = sounds(&chunk.pcm, "w");
      t.done(&chunk, words).unwrap();
    }

    assert_eq!(t.percent(), 100);
    let tracks = &t.manifest.tracks;
    assert!(tracks.me.skipped.is_empty() && tracks.them.skipped.is_empty(), "{tracks:?}");
    let first_tail = stopped.iter().position(|c| c.1 >= 170_000).unwrap();
    assert!(stopped[..first_tail].iter().all(|c| c.2 <= 186_000), "the spans first: {stopped:?}");
    assert!(near(&starts(Side::Me), &ms(&me)), "{:?}", starts(Side::Me));
    assert!(near(&starts(Side::Them), &ms(&them)), "{:?}", starts(Side::Them));
    t.finish(Options { echo: true, dictations: true, speakers: true }).unwrap();
    let text = fs::read_to_string(dir.join(TRANSCRIPT)).unwrap();
    assert!(text.find("[00:00:30]").unwrap() < text.find("[00:03:10]").unwrap(), "{text}");
  }

  /// A crash while it records: the words of the chunks done after the last save are dropped,
  /// those before it kept, and the meeting goes on from where that save says, each word once.
  #[test]
  fn a_crash_while_recording_goes_on_from_the_last_save() {
    let home = TempDir::new("meeting-live-crash");
    let dir = home.path().join(FOLDER).join("m");
    fs::create_dir_all(&dir).unwrap();
    let me: Vec<f64> = (0..30).map(|i| 1.0 + 2.0 * f64::from(i)).collect();
    let them: Vec<f64> = (0..20).map(|i| 2.0 + 3.0 * f64::from(i)).collect();
    let (me_pcm, them_pcm) = (bursts(60.0, &me), bursts(60.0, &them));
    let mut tracks = Tracks::default();
    // 30 s written and transcribed as far as it can be, saved; then 30 s more, unsaved.
    write_wav(&dir.join(ME), &me_pcm[..30 * 16_000]);
    write_wav(&dir.join(THEM), &them_pcm[..30 * 16_000]);
    live(&dir, &mut tracks, 30_000);
    let saved = tracks.clone();
    Manifest { state: State::Recording, tracks: saved.clone(), ..Manifest::default() }
      .save(&dir)
      .unwrap();
    for (file, pcm) in [(ME, &me_pcm), (THEM, &them_pcm)] {
      fs::remove_file(dir.join(file)).unwrap();
      write_wav(&dir.join(file), pcm);
    }

    live(&dir, &mut tracks, 60_000);
    assert!(tracks.me.done_ms > saved.me.done_ms + 20_000, "{tracks:?}");

    let [unfinished] = &recover(home.path())[..] else { panic!("one unfinished") };
    finish(&unfinished.dir).unwrap();
    let mut t = Transcribing::open(&dir).unwrap();
    let kept = |side| words(&dir, side).unwrap().iter().map(|w| w.start_ms).max().unwrap();
    assert!(kept(Side::Me) < saved.me.done_ms && kept(Side::Them) < saved.them.done_ms);
    let chunks = transcribe(&mut t);
    assert!(chunks.iter().all(|c| c.1 >= saved.get(c.0).done_ms), "{chunks:?}");
    let starts =
      |side| -> Vec<u64> { words(&dir, side).unwrap().iter().map(|w| w.start_ms).collect() };
    assert!(near(&starts(Side::Me), &ms(&me)), "{:?}", starts(Side::Me));
    assert!(near(&starts(Side::Them), &ms(&them)), "{:?}", starts(Side::Them));
  }

  /// A turn of the call of `make fixtures`.
  #[derive(Deserialize)]
  struct Turn {
    side: String,
    voice: String,
    start_ms: u64,
  }

  /// The call of `make fixtures` through `model` cut by the voice activity detector, as the app's
  /// meetings are, "Them" also in "Me" at ×0.4 and 60 ms later as a microphone hears the speakers,
  /// and "Them"'s two voices told apart by the diarizer: each track's WER alone and in the
  /// transcript with the echo dropped and kept, and the utterances' starts and voices against the
  /// turns'. `strict`: with the echo dropped "Me" is within 5 points of its WER alone, and kept it
  /// is far worse; "Them" too; the utterances are the turns, in order and within ±0.5 s, and each
  /// voice of "Them" is a speaker of its own.
  ///
  /// `live`: transcribed as it records, its tracks written a second at a time, then the rest
  /// after the stop, as the session does.
  fn call(name: &str, model: &Path, strict: bool, live: bool) {
    let home = TempDir::new(name);
    let dir = home.path().join("call");
    fs::create_dir_all(&dir).unwrap();
    let (me, them) = (fixture("call-me"), fixture("call-them"));
    let mut heard = me.pcm.clone();
    for (m, t) in heard.iter_mut().skip(60 * 16).zip(&them.pcm) {
      *m += 0.4 * t;
    }

    let model = Wavo.load(model, Backend::Auto).unwrap();
    let vad = Wavo.load_vad(&model_vad()).unwrap();
    let run = |pcm: &[f32]| {
      let on_piece = &mut |_, _| ControlFlow::Continue(());
      model.transcribe(pcm, Some("en"), Some(&vad), on_piece).unwrap()
    };
    let me_info = TrackInfo { first_ms: Some(0), ..TrackInfo::default() };
    let mut tracks = Tracks { me: me_info, ..Tracks::default() };
    let duration_ms = me.pcm.len() as u64 / 16;
    let ends = (1..duration_ms / 1000).map(|s| s * 1000).filter(|_| live).chain([duration_ms]);
    let mut spans = Vec::new();
    for end in ends {
      for (file, pcm) in [(ME, &heard), (THEM, &them.pcm)] {
        let _ = fs::remove_file(dir.join(file));
        write_wav(&dir.join(file), &pcm[..end as usize * 16]);
      }

      while let Some((chunk, _)) = live.then(|| live_chunk(&dir, &mut tracks, end).unwrap()) {
        let Some(chunk) = chunk else { break };
        let words = if chunk.pcm.is_empty() { Vec::new() } else { run(&chunk.pcm).words };
        append(&dir, &chunk, words).unwrap();
        tracks.get_mut(chunk.side).transcribed(&chunk);
        spans.push((chunk.side, chunk.from_ms, chunk.to_ms, !chunk.pcm.is_empty()));
      }
    }

    if live {
      eprintln!("{name}: the chunks as it recorded {spans:?}");
    }

    let manifest = Manifest { state: State::Stopped, duration_ms, tracks, ..Manifest::default() };
    manifest.save(&dir).unwrap();
    let mut t = Transcribing::open(&dir).unwrap();
    while let Some(chunk) = t.next().unwrap() {
      let words = if chunk.pcm.is_empty() { Vec::new() } else { run(&chunk.pcm).words };
      t.done(&chunk, words).unwrap();
    }

    let (me_words, them_words) = (words(&dir, Side::Me).unwrap(), words(&dir, Side::Them).unwrap());
    let started = Instant::now();
    let speakers = Wavo.diarize(&model_diarizer(), &them.pcm).unwrap();
    let seconds = them.pcm.len() as f64 / 16000.0;
    eprintln!("{name}: {seconds:.1} s of \"Them\" diarized in {:.2?}", started.elapsed());
    let parts = |echo| {
      let options = Options { echo, dictations: true, speakers: true };
      meeting_text::parts(&t.manifest, &me_words, &them_words, &speakers, options)
    };
    let said = |parts: &[Part], side: Side| {
      let text = |p: &Part| match p {
        Part::Said { side: s, text, .. } if *s == side => Some(text.clone()),
        _ => None,
      };
      parts.iter().filter_map(text).collect::<Vec<_>>().join(" ")
    };
    let (on, off) = (parts(true), parts(false));
    let me_alone = wer(&me.text, &run(&me.pcm).text);
    let them_alone = wer(&them.text, &run(&them.pcm).text);
    let (me_on, me_off) =
      (wer(&me.text, &said(&on, Side::Me)), wer(&me.text, &said(&off, Side::Me)));
    let them_on = wer(&them.text, &said(&on, Side::Them));
    let count = |parts: &[Part]| said(parts, Side::Me).split_whitespace().count();
    eprintln!(
      "{name}: {} words of \"Me\", {} dropped as the echo",
      count(&off),
      count(&off) - count(&on)
    );
    let pct = |w: f64| format!("{:.1}%", w * 100.0);
    eprintln!(
      "{name}: \"Me\" WER alone {}, echo dropped {}, kept {}",
      pct(me_alone),
      pct(me_on),
      pct(me_off)
    );
    eprintln!("{name}: \"Them\" WER alone {}, in the call {}", pct(them_alone), pct(them_on));
    eprintln!("{name}: \"Me\" with the echo dropped: {}", said(&on, Side::Me));

    let turns: Vec<Turn> = serde_json::from_str(
      &fs::read_to_string(Path::new(env!("CARGO_MANIFEST_DIR")).join("target/fixtures/call.json"))
        .unwrap(),
    )
    .unwrap();
    let utterances: Vec<(Side, u64, Option<u32>)> = (on.iter())
      .filter_map(|p| match p {
        Part::Said { side, start_ms, speaker, .. } => Some((*side, *start_ms, *speaker)),
        _ => None,
      })
      .collect();
    for ((side, start, speaker), turn) in utterances.iter().zip(&turns) {
      let off = *start as i64 - turn.start_ms as i64;
      let at = turn.start_ms;
      eprintln!("{name}: {side:?} {speaker:?} at {start} ms, its turn at {at} ms: {off:+} ms");
    }

    if strict {
      assert!(me_on <= me_alone + 0.05, "\"Me\" {} against {} alone", pct(me_on), pct(me_alone));
      assert!(me_off >= me_on + 0.3, "the echo was in \"Me\": {}", pct(me_off));
      assert!(
        them_on <= them_alone + 0.05,
        "\"Them\" {} against {}",
        pct(them_on),
        pct(them_alone)
      );
      let sides = turns.iter().map(|t| if t.side == "me" { Side::Me } else { Side::Them });
      assert!(utterances.iter().map(|u| u.0).eq(sides), "{utterances:?}");
      let near = utterances.iter().zip(&turns).all(|(u, t)| u.1.abs_diff(t.start_ms) <= 500);
      assert!(near, "{utterances:?}");
      // A speaker for each voice of "Them", another for each, none for "Me".
      let mut voices: Vec<(&str, Option<u32>)> = Vec::new();
      for (u, t) in utterances.iter().zip(&turns) {
        assert_eq!(u.2.is_none(), u.0 == Side::Me, "{utterances:?}");
        if u.0 == Side::Them && !voices.contains(&(&t.voice, u.2)) {
          voices.push((&t.voice, u.2));
        }
      }

      let speakers: std::collections::HashSet<_> = voices.iter().map(|v| v.1).collect();
      assert!(voices.len() == 2 && speakers.len() == 2, "{voices:?}");
    }
  }

  #[test]
  #[ignore = "needs models: make test-models"]
  fn on_a_real_model_a_calls_echo_goes() {
    call("meeting-call", &model_call(), true, false);
  }

  /// As [on_a_real_model_a_calls_echo_goes], transcribed as it records: as good.
  #[test]
  #[ignore = "needs models: make test-models"]
  fn on_a_real_model_a_call_is_heard_as_it_records() {
    call("meeting-call-live", &model_call(), true, true);
  }

  /// Whisper's words share their segment's times: printed, to see what that does to the echo.
  #[test]
  #[ignore = "needs models: make test-models"]
  fn on_a_real_model_whisper_hears_a_call() {
    call("meeting-call-whisper", &model_en(), false, false);
  }
}
