// Copyright (c) vladkens | MIT License | https://github.com/vladkens/wavo-app

//! Speech engine: one "engine" thread owns the model. It loads it on demand (or on a prewarm), runs
//! the jobs one at a time, dictations first, and drops the model when idle. A panic in wavo fails
//! its job, the model goes, and the next job loads a fresh one; a native crash ends the app.
//!
//! A model for the Neural Engine loads on a thread of its own: macOS purges Core ML's compiled
//! cache when the disk runs low, and the load then compiles again for 10–14 s. A job doesn't wait
//! for that: it runs on the GPU meanwhile, and the Neural Engine's model takes over between jobs.

use std::any::Any;
use std::collections::VecDeque;
use std::ops::ControlFlow;
use std::panic::{self, AssertUnwindSafe};
use std::path::{Path, PathBuf};
use std::sync::{Arc, Mutex, OnceLock};
use std::time::{Duration, Instant};
use std::{fmt, thread};

use anyhow::{Context, Result};
use crossbeam_channel::{
  Receiver, RecvTimeoutError, Sender, after, bounded, never, select, unbounded,
};
use nimbo::t;
use serde::{Deserialize, Serialize};
use tracing::{debug, info, warn};
use wavo::Backend;
use wavo::hub::{self, Hub, ModelInfo};

use crate::tiny;

// MARK: Models

/// The speech-to-text models: wavo's, [hub::MODELS] without its speaker diarization model and its
/// voice activity detector, which write no text, then TinyASR's.
pub fn models() -> impl Iterator<Item = &'static ModelInfo> {
  hub::MODELS.iter().filter(|m| !m.diarization() && !m.vad()).chain(tiny::models())
}

/// The built-in model of a name, as [hub::lookup], TinyASR's too.
pub fn lookup(name: &str) -> wavo::Result<&'static ModelInfo> {
  tiny::lookup(name).map_or_else(|| hub::lookup(name), Ok)
}

/// The model of a name, as [Hub::lookup], TinyASR's too.
pub fn lookup_in(hub: &Hub, name: &str) -> wavo::Result<&'static ModelInfo> {
  tiny::lookup(name).map_or_else(|| hub.lookup(name), Ok)
}

/// The file of a model's name or path when it is on disk, as [Hub::resolve], TinyASR's too.
pub fn resolve(hub: &Hub, name: &str) -> Result<PathBuf> {
  match tiny::lookup(name) {
    Some(m) => tiny::find(hub, m).with_context(|| format!("{name} is not in {hub}")),
    None => Ok(hub.resolve(name)?),
  }
}

/// Deletes the model from `hub`, as [Hub::remove], TinyASR's too.
pub fn remove(hub: &Hub, m: &ModelInfo) -> Result<Option<u64>> {
  if tiny::is(m) { tiny::remove(hub, m) } else { Ok(hub.remove(m.name)?) }
}

/// The speech-to-text models downloaded to `hub`, in [hub::MODELS]' order, the custom ones by
/// name, then TinyASR's, with their files.
pub fn downloaded(hub: &Hub) -> Vec<(&'static ModelInfo, PathBuf)> {
  let wavo = hub.downloaded().into_iter().filter(|(m, _)| !m.diarization() && !m.vad());
  wavo.chain(tiny::downloaded(hub)).collect()
}

/// wavo's voice activity detector, `gigaam-vad`, which meetings' tracks are cut by: it downloads
/// with the first meeting.
pub fn detector() -> &'static ModelInfo {
  hub::MODELS.iter().find(|m| m.vad()).expect("wavo's voice activity detector")
}

/// wavo's speaker diarization model, `nemotron-diarization`, which tells the voices of a meeting's
/// "Them" apart: it downloads with the first meeting while [Settings::meetings_speakers] is on.
///
/// [Settings::meetings_speakers]: crate::settings::Settings::meetings_speakers
pub fn diarizer() -> &'static ModelInfo {
  hub::MODELS.iter().find(|m| m.diarization()).expect("wavo's speaker diarization model")
}

/// A voice activity detector long audio is cut by, loaded by a [Loader]: wavo's, or the tests'
/// stand-in.
#[derive(Clone)]
pub enum Vad {
  Wavo(Arc<wavo::Vad>),
  #[cfg(test)]
  Fake,
}

pub trait Loader: Send + Sync {
  /// `backend`: [Backend::Auto] takes the Neural Engine when the file is prepared for it, else the
  /// GPU; [Backend::NeuralEngine] fails without it.
  fn load(&self, path: &Path, backend: Backend) -> Result<Model>;

  /// The voice activity detector in `path`, on the GPU or the CPU as a model's.
  fn load_vad(&self, path: &Path) -> Result<Vad> {
    Ok(Vad::Wavo(Arc::new(wavo::Vad::load(path)?)))
  }

  /// Who speaks when in 16 kHz mono `pcm`, by the diarization model in `path`, on the GPU or the
  /// CPU as a model's.
  fn diarize(&self, path: &Path, pcm: &[f32]) -> Result<Vec<Turn>> {
    let turns = wavo::Diarizer::load(path)?.diarize(pcm)?;
    Ok(turns.into_iter().map(Turn::from).collect())
  }

  /// The file is prepared for the Neural Engine of this Mac: its load goes on a thread of its own.
  fn ane_ready(&self, _path: &Path) -> bool {
    false
  }

  /// Prepares the file for the Neural Engine in the background; `done` once it is.
  fn prepare(&self, _path: &Path, _done: Box<dyn FnOnce() + Send>) {}
}

/// Lives on the engine thread; the Neural Engine's is loaded on a thread of its own.
pub trait SpeechModel {
  /// `Apple M2 (Metal, integrated)`
  fn device(&self) -> String;

  /// The device's warning: a GPU emulated on the CPU.
  fn warning(&self) -> Option<String> {
    None
  }

  /// Text of 16 kHz mono audio, cut at pauses into pieces of the model's window, or with `vad` into
  /// the speech it finds: no speech, no piece and no text. `on_piece(index, count)` follows each
  /// piece; a break stops the run there with an error.
  fn transcribe(
    &self,
    pcm: &[f32],
    language: Option<&str>,
    vad: Option<&Vad>,
    on_piece: &mut dyn FnMut(usize, usize) -> ControlFlow<()>,
  ) -> Result<Heard>;
}

/// What a model heard in a recording: its text, and its words with their times.
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct Heard {
  pub text: String,
  pub words: Vec<Word>,
}

/// A word and its span, in ms from the start of the audio ([wavo::Word]'s).
#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize, Deserialize)]
pub struct Word {
  pub start_ms: u64,
  pub end_ms: u64,
  pub text: String,
}

impl From<wavo::Word> for Word {
  fn from(w: wavo::Word) -> Self {
    Self { start_ms: w.start_ms.into(), end_ms: w.end_ms.into(), text: w.text }
  }
}

/// A stretch where one voice talks, in ms from the start of the audio ([wavo::Turn]'s): voices are
/// numbered from 0 in the order they first talk.
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq, Serialize, Deserialize)]
pub struct Turn {
  pub speaker: u32,
  pub start_ms: u64,
  pub end_ms: u64,
}

impl From<wavo::Turn> for Turn {
  fn from(t: wavo::Turn) -> Self {
    Self { speaker: t.speaker, start_ms: t.start_ms.into(), end_ms: t.end_ms.into() }
  }
}

pub type Model = Box<dyn SpeechModel + Send>;

pub struct Wavo;

impl Loader for Wavo {
  fn load(&self, path: &Path, backend: Backend) -> Result<Model> {
    if tiny::owns(path) {
      return Ok(Box::new(tiny::Tiny::load(path)?));
    }

    Ok(Box::new(wavo::Model::load_with(path, backend)?))
  }

  fn ane_ready(&self, path: &Path) -> bool {
    has_neural_engine() && wavo::Model::prepared(path) == Some(true)
  }

  fn prepare(&self, path: &Path, done: Box<dyn FnOnce() + Send>) {
    if has_neural_engine() {
      prepare(path, done);
    }
  }
}

// MARK: Neural Engine

/// This Mac has a Neural Engine wavo can use: Apple silicon on macOS 15 or later. Off macOS there
/// is none, and the GPUs are not woken up to find out.
pub fn has_neural_engine() -> bool {
  static HAS: OnceLock<bool> = OnceLock::new();
  *HAS.get_or_init(|| {
    let devices = || wavo::devices().unwrap_or_default();
    cfg!(target_os = "macos") && devices().iter().any(|d| d.kind == wavo::DeviceKind::NeuralEngine)
  })
}

/// Models being prepared for the Neural Engine.
static PREPARING: Mutex<Vec<PathBuf>> = Mutex::new(Vec::new());

/// Prepares a Parakeet or GigaAM file for the Neural Engine on a thread of its own and calls `done`
/// once it is. The system compiles it once per app binary and macOS version (10–30 s; the Core ML
/// model itself is in wavo's cache, shared with the wavo CLI); until then the model runs on the
/// GPU.
fn prepare(path: &Path, done: Box<dyn FnOnce() + Send>) {
  if wavo::Model::prepared(path) != Some(false) {
    return;
  }

  let mut preparing = PREPARING.lock().unwrap();
  if preparing.iter().any(|p| p == path) {
    return;
  }

  preparing.push(path.to_owned());
  let path = path.to_owned();
  thread::spawn(move || {
    let started = Instant::now();
    let prepared = wavo::Model::prepare(&path, |_| ControlFlow::Continue(()));
    PREPARING.lock().unwrap().retain(|p| *p != path);
    match prepared {
      Ok(true) => {
        info!("{}: prepared for the Neural Engine in {:.1?}", path.display(), started.elapsed());
        done();
      }
      Ok(false) => {}
      Err(e) => warn!("{}: not prepared for the Neural Engine: {e}", path.display()),
    }
  });
}

/// Parakeet's pieces on the GPU, short of the 60–70 s where it loses speech.
const PARAKEET_WINDOW_MS: u32 = 25_000;

impl SpeechModel for wavo::Model {
  fn device(&self) -> String {
    wavo::Model::device(self).to_string()
  }

  fn warning(&self) -> Option<String> {
    wavo::Model::device(self).warning()
  }

  /// A language the model cannot be told (any for Parakeet v3, another than its own for a model of
  /// one) is not sent: the model goes by the speech.
  fn transcribe(
    &self,
    pcm: &[f32],
    language: Option<&str>,
    vad: Option<&Vad>,
    on_piece: &mut dyn FnMut(usize, usize) -> ControlFlow<()>,
  ) -> Result<Heard> {
    let mut options = wavo::Options::default();
    options.vad = match vad {
      Some(Vad::Wavo(vad)) => Some(vad.clone()),
      #[cfg(test)]
      Some(Vad::Fake) => None,
      None => None,
    };
    let listed = language.and_then(|c| self.languages().iter().find(|l| l.eq_ignore_ascii_case(c)));
    match (language, listed) {
      (_, Some(code)) if self.takes_language() => options.language = Some(code.clone()),
      (Some(code), _) => warn!("language {code} not sent: the model cannot be told it"),
      (None, _) => {}
    }

    // Parakeet on the GPU has no window of its own: wavo cuts it at 60 s, where it silently drops
    // seconds of speech (https://github.com/handy-computer/transcribe.cpp/issues/71). On the
    // Neural Engine its pieces stay within 15 s anyway.
    if self.max_audio_ms().is_none() {
      options.window_ms = Some(PARAKEET_WINDOW_MS);
    }

    let transcript = self.transcribe_long(pcm, &options, |p| on_piece(p.index, p.count))?;
    let words = transcript.words().into_iter().map(Word::from).collect();
    Ok(Heard { text: transcript.text.trim().to_owned(), words })
  }
}

// MARK: Engine

/// Why a job gave no text; said in the app's language, the engine's own reason as it gives it.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum EngineError {
  Load(String),
  Failed(String),
  Cancelled,
}

// By hand, not thiserror's: its attribute takes a plain string, not a t!.
impl fmt::Display for EngineError {
  fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
    match self {
      Self::Load(e) => f.write_str(&t!("could not load the model: {e}", e)),
      Self::Failed(e) => f.write_str(&t!("transcription failed: {e}", e)),
      Self::Cancelled => f.write_str(&t!("the transcription was cancelled")),
    }
  }
}

impl std::error::Error for EngineError {}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Default)]
pub enum Phase {
  /// No model in memory.
  #[default]
  Stopped,
  Loading,
  Idle,
  Running,
}

#[derive(Debug, Clone, Default, PartialEq)]
pub struct Status {
  pub phase: Phase,
  /// Where the loaded model runs: `Apple M2 Neural Engine (Core ML)`.
  pub device: Option<String>,
  /// The loaded model runs on a GPU emulated on the CPU.
  pub software_gpu: bool,
  /// Finished and planned pieces of the job in progress.
  pub progress: Option<(usize, usize)>,
  /// Why the last load failed, until one succeeds.
  pub load_error: Option<String>,
}

pub enum Event {
  /// [`Engine::status`] changed.
  Changed,
  /// What job `id` heard, and the model it ran on, unless it never ran.
  Done(u64, Result<Heard, EngineError>, Option<Ran>),
}

/// The model a job ran on.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Ran {
  /// [`Status::device`]
  pub device: String,
  /// Which of the engine's loads: 1 for its first model, and on with each one after it.
  pub load: u64,
}

/// Dropping it, and its clones, lets the thread finish the queued jobs, then it drops the model
/// and ends.
#[derive(Clone)]
pub struct Engine {
  tx: Sender<Msg>,
  status: Arc<Mutex<Status>>,
}

enum Msg {
  Prewarm,
  Release,
  /// Only tests drop the model on a request now: the app's menu has no Unload Model.
  #[cfg(test)]
  Unload,
  Job(Job),
  Cancel(u64),
}

struct Job {
  id: u64,
  pcm: Vec<f32>,
  language: Option<String>,
  /// The voice activity detector's file the audio is cut by, else at pauses.
  vad: Option<PathBuf>,
  background: bool,
  /// A live preview's: after dictations, before the background, and silent in the status.
  preview: bool,
}

/// A prewarmed model waits this long for its job even with a shorter `unload_after`: the
/// recording it was loaded for is still going.
const PREWARM_HOLD: Duration = Duration::from_secs(5 * 60);
/// A job waits this long for the Neural Engine's load, which takes 0.07–0.15 s from Core ML's
/// cache, before it runs on the GPU.
const ANE_GRACE: Duration = Duration::from_millis(300);

/// The Neural Engine's load, from its thread: the model or why not, and how long it took.
type Loaded = (Result<Model, String>, Duration);

impl Engine {
  pub fn start(
    loader: Arc<dyn Loader>,
    path: PathBuf,
    ane: bool,
    unload_after: Option<Duration>,
    events: Sender<Event>,
  ) -> Self {
    let (tx, rx) = unbounded();
    let status = Arc::new(Mutex::new(Status::default()));
    let shared = status.clone();
    let run = move || {
      let worker = Worker {
        loader,
        path,
        ane,
        unload_after,
        rx,
        events,
        status: shared,
        model: None,
        vad: None,
        loads: 0,
        stand_in: false,
        pending: None,
        queue: VecDeque::new(),
        cancelled: Vec::new(),
        hold: false,
        prewarm: false,
        unload: false,
      };

      worker.run();
    };

    thread::Builder::new().name("engine".into()).spawn(run).expect("spawn the engine thread");
    Self { tx, status }
  }

  /// Loads the model ahead of a job, as a recording starts; it stays until the job or a release.
  pub fn prewarm(&self) {
    self.send(Msg::Prewarm);
  }

  /// The recording of a prewarm ended without a job: the idle unload counts again.
  pub fn release(&self) {
    self.send(Msg::Release);
  }

  /// Drops the model after the job in progress.
  #[cfg(test)]
  pub fn unload(&self) {
    self.send(Msg::Unload);
  }

  /// `background` jobs go after dictations, and yield to one after their piece in progress.
  pub fn transcribe(&self, id: u64, pcm: Vec<f32>, language: Option<String>, background: bool) {
    self.send(Msg::Job(Job { id, pcm, language, vad: None, background, preview: false }));
  }

  /// A background job cut by the voice activity detector in `vad` rather than at pauses: a
  /// meeting's chunk. The detector loads with its first job and goes with the model.
  pub fn transcribe_speech(&self, id: u64, pcm: Vec<f32>, language: Option<String>, vad: PathBuf) {
    let vad = Some(vad);
    self.send(Msg::Job(Job { id, pcm, language, vad, background: true, preview: false }));
  }

  /// The text of a recording so far, for its live preview: it goes after dictations and before
  /// background jobs, a newer one takes the place of one still queued (told cancelled), and it
  /// moves neither the status's phase nor its progress.
  pub fn preview(&self, id: u64, pcm: Vec<f32>, language: Option<String>) {
    self.send(Msg::Job(Job { id, pcm, language, vad: None, background: false, preview: true }));
  }

  /// A running job stops after its piece in progress.
  pub fn cancel(&self, id: u64) {
    self.send(Msg::Cancel(id));
  }

  pub fn status(&self) -> Status {
    self.status.lock().unwrap().clone()
  }

  /// A clone of this engine, the same thread.
  pub fn same(&self, other: &Engine) -> bool {
    Arc::ptr_eq(&self.status, &other.status)
  }

  fn send(&self, msg: Msg) {
    let _ = self.tx.send(msg);
  }
}

struct Worker {
  loader: Arc<dyn Loader>,
  path: PathBuf,
  /// Off after the Neural Engine failed a run: the GPU for the rest of the engine's life.
  ane: bool,
  unload_after: Option<Duration>,
  rx: Receiver<Msg>,
  events: Sender<Event>,
  status: Arc<Mutex<Status>>,
  model: Option<Model>,
  /// The voice activity detector jobs asked for, and its file.
  vad: Option<(PathBuf, Vad)>,
  /// Models installed so far, the model's [Ran::load].
  loads: u64,
  /// The model is the GPU's, standing in while the Neural Engine's loads.
  stand_in: bool,
  /// The Neural Engine's model loading on its thread.
  pending: Option<Receiver<Loaded>>,
  queue: VecDeque<Job>,
  /// Jobs to stop: the one running, or one that has finished already.
  cancelled: Vec<u64>,
  hold: bool,
  prewarm: bool,
  unload: bool,
}

impl Worker {
  fn run(mut self) {
    while let Some(job) = self.next_job() {
      self.run_job(job);
      self.cancelled.clear();
    }

    self.drop_model();
  }

  /// `None` once the [`Engine`] is dropped and the queue is empty.
  fn next_job(&mut self) -> Option<Job> {
    loop {
      if std::mem::take(&mut self.unload) {
        self.drop_model();
      }

      if std::mem::take(&mut self.prewarm) {
        match self.on_ane() {
          true => self.start_ane(),
          false => _ = self.load(),
        }
      }

      let first = |preview| self.queue.iter().position(|j| !j.background && j.preview == preview);
      let at = first(false).or_else(|| first(true)).unwrap_or(0);
      if let Some(job) = self.queue.remove(at) {
        return Some(job);
      }

      let idle = match (self.hold, self.unload_after) {
        _ if self.model.is_none() => None,
        (true, after) => after.map(|a| a.max(PREWARM_HOLD)),
        (false, after) => after,
      };

      let (rx, pending) = (self.rx.clone(), self.pending.clone().unwrap_or_else(never));
      let timeout = idle.map_or_else(never, after);
      select! {
        recv(rx) -> msg => match msg {
          Ok(msg) => self.on_msg(msg),
          Err(_) => return None,
        },
        recv(pending) -> loaded => self.loaded(loaded.ok()),
        recv(timeout) -> _ => {
          info!("engine idle, unloading");
          self.drop_model();
        }
      }
    }
  }

  /// Notes what a message asks for; it can come in the middle of a run.
  fn on_msg(&mut self, msg: Msg) {
    match msg {
      Msg::Prewarm => (self.hold, self.prewarm) = (true, true),
      Msg::Release => self.hold = false,
      #[cfg(test)]
      Msg::Unload => self.unload = true,
      Msg::Job(job) => {
        self.hold &= job.background || job.preview;
        if job.preview
          && let Some(i) = self.queue.iter().position(|j| j.preview)
        {
          let old = self.queue.remove(i).unwrap();
          self.done(old.id, Err(EngineError::Cancelled), None);
        }

        self.queue.push_back(job);
      }
      Msg::Cancel(id) => match self.queue.iter().position(|j| j.id == id) {
        Some(i) => {
          self.queue.remove(i);
          self.done(id, Err(EngineError::Cancelled), None);
        }
        None => self.cancelled.push(id),
      },
    }
  }

  /// The model loads for the Neural Engine, on a thread of its own.
  fn on_ane(&self) -> bool {
    self.ane && self.loader.ane_ready(&self.path)
  }

  /// A model for the job: the Neural Engine's if it comes within [ANE_GRACE], else the GPU's while
  /// it goes on loading.
  fn load(&mut self) -> Result<(), String> {
    if self.model.is_some() {
      return Ok(());
    }

    if !self.on_ane() {
      return self.load_here(self.ane, false);
    }

    self.start_ane();
    if let Some(pending) = self.pending.clone() {
      match pending.recv_timeout(ANE_GRACE) {
        Ok(loaded) => self.loaded(Some(loaded)),
        Err(RecvTimeoutError::Timeout) => {}
        Err(RecvTimeoutError::Disconnected) => self.pending = None,
      }
    }

    match self.model {
      Some(_) => Ok(()),
      None => self.load_here(false, self.pending.is_some()),
    }
  }

  /// Loads on the engine thread.
  fn load_here(&mut self, ane: bool, stand_in: bool) -> Result<(), String> {
    self.set(|s| s.phase = Phase::Loading);
    let started = Instant::now();
    let backend = if ane { Backend::Auto } else { Backend::Gpu };
    match guarded(|| self.loader.load(&self.path, backend)) {
      Ok(model) => {
        self.install(model, started.elapsed(), stand_in);
        Ok(())
      }
      Err(e) => {
        warn!("engine could not load {}: {e}", self.path.display());
        self.set(|s| (s.phase, s.load_error) = (Phase::Stopped, Some(e.clone())));
        Err(e)
      }
    }
  }

  /// Starts the Neural Engine's load on its thread, unless it runs or loads already.
  fn start_ane(&mut self) {
    if self.pending.is_some() || (self.model.is_some() && !self.stand_in) {
      return;
    }

    if self.model.is_none() {
      self.set(|s| s.phase = Phase::Loading);
    }

    let (tx, rx) = bounded(1);
    let (loader, path) = (self.loader.clone(), self.path.clone());
    let load = move || {
      let started = Instant::now();
      // Strictly the Neural Engine: Auto would load a second GPU model when Core ML fails.
      let model = guarded(|| loader.load(&path, Backend::NeuralEngine));
      // Unloaded meanwhile: the model goes with this thread.
      let _ = tx.send((model, started.elapsed()));
    };

    match thread::Builder::new().name("engine-ane".into()).spawn(load) {
      Ok(_) => self.pending = Some(rx),
      Err(e) => warn!("the Neural Engine's load did not start: {e}"),
    }
  }

  /// The Neural Engine's load ended: its model takes over from a GPU stand-in. After a failure the
  /// GPU runs the jobs for the rest of the engine's life.
  fn loaded(&mut self, loaded: Option<Loaded>) {
    self.pending = None;
    let Some((model, took)) = loaded else { return };
    match model {
      Ok(model) => {
        if let Some(stand_in) = self.model.take() {
          discard(stand_in);
        }

        self.install(model, took, false);
      }
      Err(e) => {
        warn!("engine could not load {} for the Neural Engine: {e}", self.path.display());
        // The GPU's stand-in, if any, stays for good.
        (self.ane, self.stand_in) = (false, false);
        if self.model.is_none() {
          self.set(|s| (s.phase, s.load_error) = (Phase::Stopped, Some(e)));
        }
      }
    }
  }

  fn install(&mut self, model: Model, took: Duration, stand_in: bool) {
    let (path, device, warning) = (self.path.display(), model.device(), model.warning());
    let meanwhile = if stand_in { ", while the Neural Engine's loads" } else { "" };
    info!("engine loaded {path} on {device} in {took:.2?}{meanwhile}");
    if let Some(w) = &warning {
      warn!("engine: {w}");
    }

    (self.model, self.stand_in, self.loads) = (Some(model), stand_in, self.loads + 1);
    let software_gpu = warning.is_some();
    self.set(|s| {
      (s.phase, s.device, s.software_gpu, s.load_error) =
        (Phase::Idle, Some(device), software_gpu, None)
    });
  }

  fn run_job(&mut self, job: Job) {
    if let Err(e) = self.load() {
      return self.done(job.id, Err(EngineError::Load(e)), None);
    }

    if let Some(path) = job.vad.as_ref().filter(|p| self.vad.as_ref().is_none_or(|v| v.0 != **p)) {
      match guarded(|| self.loader.load_vad(path)) {
        Ok(vad) => self.vad = Some((path.clone(), vad)),
        Err(e) => {
          let e = format!("{}: {e}", path.display());
          return self.done(job.id, Err(EngineError::Load(e)), None);
        }
      }
    }

    let model = self.model.take().unwrap();
    let ran = Ran { device: model.device(), load: self.loads };
    if !job.preview {
      self.set(|s| s.phase = Phase::Running);
    }

    let started = Instant::now();
    let mut yielded = false;
    let vad = job.vad.as_ref().and(self.vad.as_ref()).map(|v| v.1.clone());
    let run = panic::catch_unwind(AssertUnwindSafe(|| {
      model.transcribe(&job.pcm, job.language.as_deref(), vad.as_ref(), &mut |index, count| {
        if !job.preview {
          self.set(|s| s.progress = Some((index + 1, count)));
        }

        while let Ok(msg) = self.rx.try_recv() {
          self.on_msg(msg);
        }

        // After the last piece the run is done anyway.
        let dictation = job.background && self.queue.iter().any(|j| !j.background);
        if index + 1 < count && (dictation || self.cancelled.contains(&job.id)) {
          yielded = dictation;
          return ControlFlow::Break(());
        }

        ControlFlow::Continue(())
      })
    }));

    let (id, took) = (job.id, started.elapsed());
    match job.preview {
      true => debug!("preview {id} ran on {} in {took:.2?}, {} samples", ran.device, job.pcm.len()),
      false => info!("job {id} ran on {} in {took:.2?}, {} samples", ran.device, job.pcm.len()),
    }

    self.model = Some(model);
    if !job.preview {
      self.set(|s| (s.phase, s.progress) = (Phase::Idle, None));
    }

    // After a panic or a lost GPU device the model may not work again.
    let error = match &run {
      Ok(Err(e)) => e.downcast_ref::<wavo::Error>(),
      _ => None,
    };

    // Auto would pick the Neural Engine again and fail the same way.
    if self.ane && matches!(error, Some(wavo::Error::NeuralEngine(_))) {
      warn!("the Neural Engine failed: the GPU from now on");
      self.ane = false;
    }

    if run.is_err() || error.is_some_and(wavo::Error::is_fatal) {
      self.drop_model();
    }

    // The Neural Engine's model, loaded meanwhile, takes over before the next job.
    if self.stand_in
      && let Some(loaded) = self.pending.as_ref().and_then(|p| p.try_recv().ok())
    {
      self.loaded(Some(loaded));
    }

    let result = match run {
      _ if self.cancelled.contains(&job.id) => Err(EngineError::Cancelled),
      Ok(Err(_)) if yielded => {
        debug!(id = job.id, "a dictation goes first: the background job starts over after it");
        return self.queue.push_front(job);
      }
      Ok(Ok(heard)) => Ok(heard),
      Ok(Err(e)) => Err(EngineError::Failed(format!("{e:#}"))),
      Err(panic) => Err(EngineError::Failed(format!("panicked: {}", panic_message(&*panic)))),
    };

    self.done(job.id, result, Some(ran));
  }

  /// The model goes, and a Neural Engine load still going on ends with its thread.
  fn drop_model(&mut self) {
    (self.pending, self.stand_in, self.vad) = (None, false, None);
    if let Some(model) = self.model.take() {
      discard(model);
    }

    self.set(|s| (s.phase, s.device, s.software_gpu) = (Phase::Stopped, None, false));
  }

  fn done(&self, id: u64, result: Result<Heard, EngineError>, ran: Option<Ran>) {
    let _ = self.events.send(Event::Done(id, result, ran));
  }

  fn set(&self, edit: impl FnOnce(&mut Status)) {
    let mut status = self.status.lock().unwrap();
    let before = status.clone();
    edit(&mut status);
    if *status != before {
      drop(status);
      let _ = self.events.send(Event::Changed);
    }
  }
}

/// A call into wavo (a load, a diarization), a panic in it as its error.
pub fn guarded<T>(load: impl FnOnce() -> Result<T>) -> Result<T, String> {
  match panic::catch_unwind(AssertUnwindSafe(load)) {
    Ok(Ok(model)) => Ok(model),
    Ok(Err(e)) => Err(format!("{e:#}")),
    Err(panic) => Err(format!("panicked: {}", panic_message(&*panic))),
  }
}

/// A model a panicking run left half-way may panic in its destructor too.
fn discard(model: Model) {
  if let Err(panic) = panic::catch_unwind(AssertUnwindSafe(move || drop(model))) {
    warn!("dropping the model panicked: {}", panic_message(&*panic));
  }
}

fn panic_message(panic: &(dyn Any + Send)) -> String {
  match (panic.downcast_ref::<&str>(), panic.downcast_ref::<String>()) {
    (Some(s), _) => (*s).to_owned(),
    (_, Some(s)) => s.clone(),
    _ => "a panic without a message".into(),
  }
}

#[cfg(test)]
mod tests {
  use std::fs;

  use super::*;
  use crate::audio::SAMPLE_RATE;
  use crate::testing::{FakeModels, TempDir, bursts, fixture, model_en, model_ru, poll, wer};

  const SECOND: usize = SAMPLE_RATE as usize;

  struct Fake {
    dir: TempDir,
    engine: Engine,
    events: Receiver<Event>,
  }

  impl Fake {
    fn start(name: &str, models: &FakeModels, unload_after: Option<Duration>) -> Self {
      Self::start_on(name, models, false, unload_after)
    }

    fn start_on(name: &str, models: &FakeModels, ane: bool, unload: Option<Duration>) -> Self {
      let dir = TempDir::new(name);
      fs::write(dir.path().join("model.gguf"), b"GGUF").unwrap();
      let (tx, events) = unbounded();
      let loader = Arc::new(models.clone());
      let engine = Engine::start(loader, dir.path().join("model.gguf"), ane, unload, tx);
      Self { dir, engine, events }
    }

    fn done(&self) -> (u64, Result<String, EngineError>) {
      let (id, result, _) = self.done_on();
      (id, result)
    }

    /// Also the model it ran on.
    fn done_on(&self) -> (u64, Result<String, EngineError>, Option<Ran>) {
      loop {
        match self.events.recv_timeout(Duration::from_secs(10)).expect("a job done") {
          Event::Done(id, result, ran) => return (id, result.map(|h| h.text), ran),
          Event::Changed => {}
        }
      }
    }

    fn run(&self, id: u64, samples: usize) -> Result<String, EngineError> {
      self.engine.transcribe(id, vec![0.0; samples], None, false);
      let (done, result) = self.done();
      assert_eq!(done, id);
      result
    }

    fn wait(&self, phase: Phase) {
      poll("the phase", Duration::from_secs(10), || {
        (self.engine.status().phase == phase).then_some(())
      });
    }
  }

  #[test]
  fn long_input_runs_in_pieces() {
    let models = FakeModels::new("text").window_ms(10_000);
    let f = Fake::start("engine-pieces", &models, None);
    assert_eq!(f.run(1, 25 * SECOND).unwrap(), "text text text");
    let runs = models.runs();
    assert_eq!(runs.iter().sum::<usize>(), 25 * SECOND);
    assert!(runs.iter().all(|&n| n <= 10 * SECOND), "{runs:?}");
    let idle = Status { phase: Phase::Idle, device: Some("fake".into()), ..Status::default() };
    assert_eq!(f.engine.status(), idle);
  }

  /// A meeting's chunk is cut by the voice activity detector, loaded with its first job and gone
  /// with the model: a piece per stretch of speech, none and no text without speech. A dictation's
  /// is cut at pauses. A detector that does not load fails its job as a model would.
  #[test]
  fn speech_jobs_are_cut_by_the_detector() {
    let models = FakeModels::new("text").window_ms(10_000);
    let f = Fake::start("engine-vad", &models, None);
    let vad = f.dir.path().join("vad.gguf");
    fs::write(&vad, b"GGUF").unwrap();
    let speech = |id, pcm| {
      f.engine.transcribe_speech(id, pcm, None, vad.clone());
      f.done()
    };
    assert_eq!(speech(1, bursts(25.0, &[1.0, 12.0])), (1, Ok("text text".into())));
    let runs = models.runs();
    assert!(runs.len() == 2 && runs.iter().all(|r| r.abs_diff(SECOND / 2) < 32), "{runs:?}");
    assert_eq!(speech(2, vec![0.0; 25 * SECOND]), (2, Ok(String::new())));
    assert_eq!(models.runs().len(), 2, "no piece without speech");
    assert_eq!(f.run(3, 25 * SECOND).unwrap(), "text text text");
    assert_eq!(models.vad_jobs(), [true, true, false]);
    assert_eq!(models.vad_loads(), 1);

    f.engine.unload();
    f.wait(Phase::Stopped);
    assert_eq!(speech(4, bursts(2.0, &[1.0])), (4, Ok("text".into())));
    assert_eq!(models.vad_loads(), 2, "loaded again with the model");

    f.engine.unload();
    f.wait(Phase::Stopped);
    fs::write(&vad, b"BROKEN").unwrap();
    assert!(matches!(speech(5, bursts(2.0, &[1.0])), (5, Err(EngineError::Load(_)))));
  }

  /// Each model loaded counts as the next load; a job that never ran tells none.
  #[test]
  fn a_job_done_says_which_load_ran_it() {
    let models = FakeModels::new("text");
    let f = Fake::start("engine-ran", &models, None);
    let job = |id| {
      f.engine.transcribe(id, vec![0.0; SECOND], None, false);
      f.done_on()
    };
    let ran = |load| Some(Ran { device: "fake".into(), load });
    assert_eq!(job(1), (1, Ok("text".into()), ran(1)));
    assert_eq!(job(2), (2, Ok("text".into()), ran(1)), "the same model");

    f.engine.unload();
    f.wait(Phase::Stopped);
    assert_eq!(job(3), (3, Ok("text".into()), ran(2)));

    f.engine.unload();
    f.wait(Phase::Stopped);
    fs::write(f.dir.path().join("model.gguf"), b"BROKEN").unwrap();
    assert!(matches!(job(4), (4, Err(EngineError::Load(_)), None)));
  }

  #[test]
  fn after_the_neural_engine_fails_the_model_runs_on_the_gpu() {
    let models = FakeModels::new("text");
    let f = Fake::start_on("engine-ane", &models, true, None);
    assert_eq!(f.run(1, SECOND).unwrap(), "text");

    models.ane_fails();
    assert!(matches!(f.run(2, SECOND), Err(EngineError::Failed(_))));
    assert_eq!(f.run(3, SECOND).unwrap(), "text", "a fresh model on the GPU");
    assert_eq!(models.ane_loads(), [true, false]);
  }

  #[test]
  fn a_failed_load_fails_the_job_and_stays_in_the_status() {
    let models = FakeModels::new("text");
    let f = Fake::start("engine-load-error", &models, None);
    let model = f.dir.path().join("model.gguf");
    fs::write(&model, b"BROKEN").unwrap();
    let error = "not a speech model".to_owned();
    assert_eq!(f.run(1, SECOND), Err(EngineError::Load(error.clone())));
    let status = f.engine.status();
    assert_eq!((status.phase, status.load_error), (Phase::Stopped, Some(error)));

    fs::write(&model, b"GGUF").unwrap();
    assert_eq!(f.run(2, SECOND).unwrap(), "text");
    assert_eq!(f.engine.status().load_error, None);
  }

  #[test]
  fn a_panic_in_a_run_fails_its_job_and_the_next_job_has_a_fresh_model() {
    let models = FakeModels::new("text");
    let f = Fake::start("engine-panic", &models, None);
    assert_eq!(f.run(1, SECOND).unwrap(), "text");
    models.panic_next();
    let Err(EngineError::Failed(e)) = f.run(2, SECOND) else { panic!("no failure") };
    assert!(e.starts_with("panicked: "), "{e}");
    assert_eq!((f.engine.status().phase, models.live()), (Phase::Stopped, 0));

    assert_eq!(f.run(3, SECOND).unwrap(), "text");
    assert_eq!((models.loads(), models.live()), (2, 1));
  }

  /// A background job gives way to a dictation after its piece in progress and starts over after
  /// it; a queued job cancelled goes at once, a running one after its piece.
  #[test]
  fn dictations_go_first_and_cancel_stops_after_the_piece() {
    let models = FakeModels::new("text").window_ms(10_000);
    let f = Fake::start("engine-queue", &models, None);
    let gate = models.hold();
    f.engine.transcribe(1, vec![0.0; 25 * SECOND], None, true);
    f.wait(Phase::Running);
    f.engine.transcribe(2, vec![0.0; 1000], None, false);
    f.engine.transcribe(3, vec![0.0; 2000], None, false);
    f.engine.cancel(3);
    drop(gate);
    assert_eq!(f.done(), (3, Err(EngineError::Cancelled)));
    assert_eq!(f.done(), (2, Ok("text".into())));
    assert_eq!(f.done(), (1, Ok("text text text".into())));
    let runs = models.runs();
    assert_eq!((runs.len(), runs[1]), (5, 1000), "{runs:?}");

    let gate = models.hold();
    f.engine.transcribe(4, vec![0.0; 25 * SECOND], None, false);
    f.wait(Phase::Running);
    f.engine.cancel(4);
    drop(gate);
    assert_eq!(f.done(), (4, Err(EngineError::Cancelled)));
    assert_eq!(models.runs().len(), 6, "the rest never ran");
  }

  /// A preview goes after dictations and before background jobs, a newer one takes a queued
  /// one's place, and a preview's run leaves the status's phase alone.
  #[test]
  fn previews_go_between_dictations_and_the_background_and_the_newest_wins() {
    let models = FakeModels::new("text");
    let f = Fake::start("engine-preview", &models, None);
    assert_eq!(f.run(1, 1000), Ok("text".into()));
    let gate = models.hold();
    f.engine.transcribe(2, vec![0.0; 2000], None, false);
    f.wait(Phase::Running);
    f.engine.transcribe(3, vec![0.0; 3000], None, true);
    f.engine.preview(4, vec![0.0; 4000], None);
    f.engine.preview(5, vec![0.0; 5000], None);
    f.engine.transcribe(6, vec![0.0; 6000], None, false);
    drop(gate);
    assert_eq!(f.done(), (4, Err(EngineError::Cancelled)), "replaced while queued");
    let order: Vec<u64> = (0..4).map(|_| f.done().0).collect();
    assert_eq!(order, [2, 6, 5, 3]);
    assert_eq!(&models.runs()[1..], [2000, 6000, 5000, 3000]);

    let changed = || std::iter::from_fn(|| f.events.try_recv().ok()).count();
    changed();
    f.engine.preview(7, vec![0.0; 1000], None);
    assert_eq!(f.done(), (7, Ok("text".into())));
    assert_eq!(changed(), 0, "no status change for a preview");
  }

  /// With an unload right away a prewarmed model still waits for its job; a release ends that.
  #[test]
  fn an_idle_engine_unloads_after_a_prewarm_waited_for_its_job() {
    let models = FakeModels::new("text");
    let f = Fake::start("engine-unload", &models, Some(Duration::ZERO));
    f.engine.prewarm();
    f.wait(Phase::Idle);
    thread::sleep(Duration::from_millis(50));
    assert_eq!(f.engine.status().phase, Phase::Idle, "held for its recording");
    assert_eq!(f.run(1, SECOND).unwrap(), "text");
    f.wait(Phase::Stopped);
    assert_eq!(models.live(), 0);

    f.engine.prewarm();
    f.wait(Phase::Idle);
    f.engine.release();
    f.wait(Phase::Stopped);
    assert_eq!(models.loads(), 2);
  }

  /// A Neural Engine load that compiles again runs the job on the GPU; the next one goes to the
  /// Neural Engine, and the GPU's model is gone.
  #[test]
  fn a_slow_neural_engine_load_leaves_the_job_to_the_gpu() {
    let models = FakeModels::new("text").on_ane(Duration::from_millis(800));
    let f = Fake::start_on("engine-ane-slow", &models, true, None);
    f.engine.prewarm();
    let started = Instant::now();
    assert_eq!(f.run(1, SECOND).unwrap(), "text");
    assert!(started.elapsed() < Duration::from_millis(700), "{:?}", started.elapsed());
    poll("the Neural Engine's model", Duration::from_secs(10), || {
      (models.loads() == 2 && models.live() == 1).then_some(())
    });
    assert_eq!(f.run(2, SECOND).unwrap(), "text");
    assert_eq!(models.jobs_on_ane(), [false, true]);
  }

  /// From Core ML's cache the Neural Engine's model comes in time: no GPU model at all, prewarmed
  /// or not.
  #[test]
  fn a_cached_neural_engine_load_needs_no_gpu() {
    let models = FakeModels::new("text").on_ane(Duration::from_millis(50));
    let f = Fake::start_on("engine-ane-cached", &models, true, None);
    f.engine.prewarm();
    assert_eq!(f.run(1, SECOND).unwrap(), "text");
    f.engine.unload();
    f.wait(Phase::Stopped);
    assert_eq!(f.run(2, SECOND).unwrap(), "text");
    assert_eq!((models.ane_loads(), models.jobs_on_ane()), (vec![true; 2], vec![true; 2]));
  }

  /// A Neural Engine load that fails (Core ML refuses the program) leaves the jobs to the GPU for
  /// good: no second GPU model, no further Neural Engine load.
  #[test]
  fn a_failed_neural_engine_load_keeps_the_gpu() {
    let models = FakeModels::new("text").on_ane(Duration::from_millis(500));
    models.ane_load_fails();
    let f = Fake::start_on("engine-ane-failed", &models, true, None);
    f.engine.prewarm();
    assert_eq!(f.run(1, SECOND).unwrap(), "text");
    poll("the Neural Engine's load to fail", Duration::from_secs(10), || {
      (models.ane_loads().len() == 2).then_some(())
    });
    assert_eq!(f.run(2, SECOND).unwrap(), "text");
    assert_eq!((models.ane_loads(), models.jobs_on_ane()), (vec![true, false], vec![false; 2]));
    assert_eq!((models.loads(), models.live()), (1, 1));
  }

  /// An unload while the Neural Engine's model loads drops the GPU's at once, and the Neural
  /// Engine's once its load ends.
  #[test]
  fn an_unload_during_a_neural_engine_load_drops_both() {
    let models = FakeModels::new("text").on_ane(Duration::from_millis(500));
    let f = Fake::start_on("engine-ane-unload", &models, true, None);
    assert_eq!(f.run(1, SECOND).unwrap(), "text");
    f.engine.unload();
    f.wait(Phase::Stopped);
    poll("both models gone", Duration::from_secs(10), || {
      (models.loads() == 2 && models.live() == 0).then_some(())
    });
    assert_eq!(f.engine.status().device, None);
  }

  // MARK: Real models

  const MAX_WER: f64 = 0.15;

  /// Each fixture after a warm-up run; prints WER and timings.
  fn check_wer(model: PathBuf, cases: &[(&str, Option<&str>)]) {
    let name = model.file_stem().unwrap().to_string_lossy().into_owned();
    let (tx, events) = unbounded();
    let engine = Engine::start(Arc::new(Wavo), model, false, None, tx);
    let mut failed = Vec::new();
    for (id, &(fixture_name, lang)) in cases.iter().cycle().take(cases.len() + 1).enumerate() {
      let f = fixture(fixture_name);
      let started = Instant::now();
      engine.transcribe(id as u64, f.input().pcm, lang.map(str::to_owned), false);
      let heard = loop {
        if let Event::Done(_, result, _) = events.recv().unwrap() {
          break result.unwrap();
        }
      };

      // Its words read as its text, within the audio.
      let (text, words) = (&heard.text, &heard.words);
      let joined: Vec<_> = words.iter().map(|w| w.text.as_str()).collect();
      assert_eq!(wer(text, &joined.join(" ")), 0.0, "{text:?}: {joined:?}");
      let ms = f.input().pcm.len() as u64 / 16;
      assert!(words.iter().all(|w| w.start_ms < w.end_ms && w.end_ms <= ms + 1000), "{words:?}");
      let w = wer(&f.text, text);
      let took = started.elapsed();
      eprintln!("{name} {fixture_name}: WER {:.1}% in {took:.2?}\n  {text}", w * 100.0);
      if id > 0 && w > MAX_WER {
        failed.push(fixture_name);
      }
    }

    assert!(failed.is_empty(), "{name}: WER above {:.0}% on {failed:?}", MAX_WER * 100.0);
  }

  #[test]
  #[ignore = "needs models: make test-models"]
  fn gigaam_ru_wer() {
    check_wer(model_ru(), &[("ru-short", None), ("ru-typical", None)]);
  }

  #[test]
  #[ignore = "needs models: make test-models"]
  fn whisper_ru_en_wer() {
    let cases = [
      ("ru-short", Some("ru")),
      ("ru-typical", None),
      ("en-short", Some("en")),
      ("en-paragraph", None),
      ("en-short-44k", None),
    ];
    check_wer(model_en(), &cases);
  }
}
