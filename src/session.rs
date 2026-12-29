// Copyright (c) vladkens | MIT License | https://github.com/vladkens/wavo-app

//! Dictation session: one "session" thread owns the state [`Machine`], the recorder, the engine,
//! the history and the text output. The engine runs on its own thread, so the session answers in
//! milliseconds in every state.
//!
//! - A recording with speech gets its entry (busy, without text) before the engine has it: a crash
//!   leaves an entry to transcribe again, which the next start recovers before any recording.
//! - Text is optional: no model, an engine error or nothing recognized leave the entry without
//!   text. Such entries are transcribed by themselves once another model can transcribe: one at a
//!   time, behind dictations, each by a model that has not tried it yet (`tried_model`).
//! - A chosen model not on disk gives way to the first one found, with a warning; the choice stays.
//! - With `clean_text` a dictation is [cleaned](cleanup::clean), and its paste ends with a space
//!   and [goes on](cleanup::going_on) the sentence a paste into the same target just left open.
//! - Kept until Wavo quits ([Retention::UntilQuit]), the history is in memory: a dictation is
//!   recorded into memory only, and its entry is kept only for its text, as no recording is there
//!   to transcribe again. A switch takes the other history once no dictation runs, so the next one
//!   goes there; the one in memory is dropped then, and the saved one is left as it is.
//! - The saved history goes only when the person asks ([Request::DeleteSaved]), the one in use or
//!   the one left on disk, once no dictation nor a transcription again runs: none of them writes
//!   into it meanwhile.
//! - A [Meeting] records the microphone and the system's audio until it stops. A dictation during
//!   it records through the meeting's microphone, and its span, app and text go into the meeting's
//!   manifest. A meeting Wavo died recording waits for the person's Finish or Delete.
//! - A meeting's tracks are transcribed while it records, a chunk at a time as they are written,
//!   when no dictation runs; a stopped meeting is transcribed the rest of the way in the
//!   background, the oldest first, by its own model or the dictation's engine when that is the same
//!   model; a quit goes on from the last chunk at the next start.

use std::collections::BTreeMap;
use std::fmt::{self, Display};
use std::path::{Path, PathBuf};
use std::sync::Arc;
use std::thread::{self, JoinHandle};
use std::time::{Duration, Instant};
use std::{fs, mem};

use anyhow::{Context, Result, anyhow, bail, ensure};
use crossbeam_channel::{Receiver, Sender, at, bounded, never, select, unbounded};
use nimbo::hotkey::Edge;
use nimbo::{Hotkey, Localized, t};
use tracing::{debug, info, warn};
use wavo::hub::{self, Hub, ModelInfo};

use crate::audio::{self, Clip, Meter, Recorder, Source};
use crate::engine::{self, Engine, EngineError, Heard, Loader, Wavo, Word};
use crate::history::{self, Entry, History, Retention, now_ms};
use crate::live::{self, Preview};
use crate::meeting::{self, Chunk, Failed, Manifest, Meeting, Transcribing, Unfinished};
use crate::meeting_text::{Options, Part};
use crate::mic_start::{SlowStart, Start};
use crate::settings::{self, Activation, Settings, language_name};
use crate::window::pretty;
use crate::{cleanup, system_audio};

/// The microphone stays open at least this long after the stop, for the end of a word the key-up
/// cut.
const POST_ROLL: Duration = Duration::from_millis(150);
/// While the voice goes on after the stop, the microphone stays open until it pauses this long
/// ([tail_end]): the end of a word. The VAD's scores fall below a pause 50–100 ms after the
/// speech, and its count runs about 40 ms behind the microphone.
const TAIL_PAUSE: Duration = Duration::from_millis(120);
/// The microphone closes this long after the stop at the latest: after speech the VAD takes a
/// breath or a fan's hiss for voice for seconds.
const TAIL_MAX: Duration = Duration::from_millis(450);
const REQUEST_TIMEOUT: Duration = Duration::from_secs(5);
/// A meeting's warnings and its files' health are looked at this often.
const TICK: Duration = Duration::from_secs(1);
/// The tracks of the meeting recording are looked at for a chunk to transcribe this often.
const LIVE_STEP: Duration = Duration::from_secs(1);
/// While the history in memory could not open: dictations are kept nowhere, the saved one being
/// what the person turned off.
const NOT_IN_MEMORY: Localized =
  t!("couldn’t stop saving the history: dictations aren’t kept, see the log");
/// A delete of the saved history waits for the dictation, the export or the import to end.
pub const DELETE_WAITS: Localized =
  t!("the saved history is deleted once the dictation, export or import ends");
/// While the saved history could not open: the one in memory goes on.
const NOT_SAVED: Localized =
  t!("couldn’t open the saved history: dictations are kept until Wavo quits");
/// A paste goes on the sentence the one before it left open, into the same target, only this soon.
const GOING_ON: Duration = Duration::from_secs(20);

// MARK: Machine

/// In [`Activation::HoldOrToggle`], a press held at least this long is push-to-talk; a shorter
/// one is a tap that latches the recording on.
pub const HOLD_THRESHOLD: Duration = Duration::from_millis(300);
/// A press this soon after the previous one, with no release in between, is autorepeat even when
/// the platform does not flag it (macOS repeats a key after at most ~1.8 s): a lost release costs
/// at most this long.
pub const REPEAT_WINDOW: Duration = Duration::from_secs(2);

/// Why nothing was inserted: no dictation in this run had a text.
pub const NOTHING: &str = "there is no dictation to insert";

/// Number of a dictation, from 1.
pub type Take = u64;

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum State {
  Idle,
  Recording { take: Take, hold: Hold },
  Transcribing { take: Take },
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum Hold {
  /// The hotkey that started the recording is down since then: its release decides.
  Held(Instant),
  /// Records until the next press: a tap or toggle mode started it.
  Latched,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Input {
  KeyDown {
    at: Instant,
    repeat: bool,
  },
  KeyUp {
    at: Instant,
  },
  /// Another key went down while the hotkey, a modifier alone, was held: the press was a chord
  /// (⌥E). A recording it started is dropped without a trace.
  KeyAborted,
  /// Cancels a recording or its transcription.
  Escape,
  /// Starts a recording that runs until the next one, or stops it: `wavo-app toggle`, for a
  /// desktop's own shortcut where Wavo's hotkey can't be (GNOME before 48 on Wayland).
  Toggle,
  /// The microphone did not open.
  RecordingFailed {
    take: Take,
  },
  /// The microphone stopped by itself: what it recorded is transcribed.
  MicStopped {
    take: Take,
  },
  /// The dictation ended, delivered or not.
  Finished {
    take: Take,
  },
}

impl Input {
  /// What a hotkey's edge means to the session; none for an edge it doesn't know.
  pub fn from_edge(edge: Edge) -> Option<Self> {
    Some(match edge {
      Edge::Down { at, repeat, .. } => Input::KeyDown { at, repeat },
      Edge::Up { at, .. } => Input::KeyUp { at },
      Edge::Escape => Input::Escape,
      Edge::Aborted { .. } => Input::KeyAborted,
      _ => return None,
    })
  }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum Effect {
  StartRecording(Take),
  StopRecording(Take),
  CancelRecording(Take),
  /// Like a cancel, without a word: the press was no hotkey press.
  AbortRecording(Take),
  CancelTranscription(Take),
}

/// A pure reducer: hotkey edges and what came of earlier effects in, the effect to carry out out.
#[derive(Debug)]
struct Machine {
  activation: Activation,
  state: State,
  last_take: Take,
  /// The last press or repeat of the hotkey, if no release came after it.
  key_down: Option<Instant>,
  /// The take the press in progress started, until its release.
  pressed: Option<Take>,
}

impl Machine {
  fn new(activation: Activation) -> Self {
    Self { activation, state: State::Idle, last_take: 0, key_down: None, pressed: None }
  }

  fn handle(&mut self, input: Input) -> Option<Effect> {
    use State::{Idle, Recording, Transcribing};
    match (self.state, self.track_key(input)) {
      (_, Input::KeyDown { repeat: true, .. }) => None,
      (Idle, Input::KeyDown { at, .. }) => {
        let hold = match self.activation {
          Activation::Toggle => Hold::Latched,
          Activation::HoldOrToggle | Activation::PushToTalk => Hold::Held(at),
        };

        self.last_take += 1;
        self.pressed = Some(self.last_take);
        self.state = Recording { take: self.last_take, hold };
        Some(Effect::StartRecording(self.last_take))
      }
      // A second press before the release: the release to come decides.
      (Recording { hold: Hold::Held(_), .. }, Input::KeyDown { .. }) => None,
      (Recording { take, hold: Hold::Latched }, Input::KeyDown { .. }) => self.stop(take),
      (Recording { take, hold: Hold::Held(since) }, Input::KeyUp { at }) => {
        let tap = at.saturating_duration_since(since) < HOLD_THRESHOLD;
        if self.activation == Activation::HoldOrToggle && tap {
          self.state = Recording { take, hold: Hold::Latched };
          return None;
        }

        self.stop(take)
      }
      (_, Input::KeyDown { .. } | Input::KeyUp { .. }) => None,

      (Idle, Input::Toggle) => {
        self.last_take += 1;
        self.state = Recording { take: self.last_take, hold: Hold::Latched };
        Some(Effect::StartRecording(self.last_take))
      }
      (Recording { take, .. }, Input::Toggle) => self.stop(take),
      (Transcribing { .. }, Input::Toggle) => None,

      (Recording { take, .. }, Input::KeyAborted) if self.pressed == Some(take) => {
        (self.state, self.pressed) = (Idle, None);
        Some(Effect::AbortRecording(take))
      }
      (_, Input::KeyAborted) => {
        self.pressed = None;
        None
      }

      (Recording { take, .. }, Input::Escape) => {
        self.state = Idle;
        Some(Effect::CancelRecording(take))
      }
      (Transcribing { take }, Input::Escape) => {
        self.state = Idle;
        Some(Effect::CancelTranscription(take))
      }
      (Idle, Input::Escape) => None,

      (Recording { take, .. }, Input::RecordingFailed { take: t })
      | (Transcribing { take }, Input::Finished { take: t })
        if t == take =>
      {
        self.state = Idle;
        None
      }
      (Recording { take, .. }, Input::MicStopped { take: t }) if t == take => self.stop(take),
      // Late news of a take that is no longer current.
      (_, Input::RecordingFailed { .. } | Input::MicStopped { .. } | Input::Finished { .. }) => {
        None
      }
    }
  }

  /// Flags an unflagged autorepeat (see [`REPEAT_WINDOW`]).
  fn track_key(&mut self, input: Input) -> Input {
    match input {
      Input::KeyDown { at, repeat } => {
        let held = self.key_down.is_some_and(|t| at.saturating_duration_since(t) < REPEAT_WINDOW);
        self.key_down = Some(at);
        Input::KeyDown { at, repeat: repeat || held }
      }
      Input::KeyUp { .. } => {
        (self.key_down, self.pressed) = (None, None);
        input
      }
      Input::KeyAborted => {
        self.key_down = None;
        input
      }
      _ => input,
    }
  }

  fn stop(&mut self, take: Take) -> Option<Effect> {
    self.state = State::Transcribing { take };
    Some(Effect::StopRecording(take))
  }
}

// MARK: Output

/// Delivers dictated text to the app the person is typing in.
pub trait TextOutput: Send + 'static {
  /// Where the person is typing: the frontmost app and its focused window.
  type Target: Send + 'static;

  /// Taken when a recording starts.
  fn target(&mut self) -> Self::Target;

  /// The focus moved from one target to the other.
  fn moved(from: &Self::Target, to: &Self::Target) -> bool;

  /// Pastes `text` into `target`, unless the focus has moved since or pasting there is unsafe. The
  /// clipboard is restored afterwards unless `keep_in_clipboard`.
  fn paste(
    &mut self,
    text: &str,
    target: &Self::Target,
    keep_in_clipboard: bool,
  ) -> Result<(), NotPasted>;

  fn copy(&mut self, text: &str) -> Result<()>;

  /// The app of `target`, by the name the person reads; `None` when unknown.
  fn app(target: &Self::Target) -> Option<String>;

  /// `target` is one of this app's own windows (Permissions' field to try the key in, a search): a
  /// dictation there is pasted, but kept in no history and counted nowhere.
  fn own(&self, target: &Self::Target) -> bool;

  /// False on a Mac account that isn't an administrator and has no Accessibility.
  fn can_paste(&self) -> bool;

  /// Pasting is allowed now: Accessibility on macOS, always elsewhere.
  fn pastes(&self) -> bool;
}

/// Why a text was not pasted. It is in the history either way.
#[derive(Debug, Clone, PartialEq, Eq, thiserror::Error)]
pub enum NotPasted {
  #[error("the focus moved to another window during the dictation")]
  FocusChanged,
  #[error("the focused field is a password field")]
  SecureField,
  /// The app, by its name, can't be typed into until the person opens it again.
  #[error("{REOPEN}{0}")]
  Reopen(String),
  #[error("{0}")]
  Failed(String),
}

/// How [NotPasted::Reopen] begins, its app after it: the HUD reads it back from the history's text.
pub const REOPEN: &str = "to be opened again before it can be typed into: ";

/// What follows a refusal's reason when its text was copied, or couldn't be, the error after it.
pub const COPIED: &str = "; the text is on the clipboard";
pub const NOT_COPIED: &str = ", and copying failed: ";

// MARK: Status

#[derive(Clone)]
pub struct Config {
  /// Settings, history and recordings.
  pub home: PathBuf,
  pub hub: Hub,
  pub loader: Arc<dyn Loader>,
  /// A WAV file played instead of the microphone (`WAVO_FAKE_MIC`).
  pub fake_mic: Option<PathBuf>,
  /// A WAV file played instead of the system's audio (`WAVO_FAKE_SYSTEM`).
  pub fake_system: Option<PathBuf>,
  /// What the time between pastes is measured by.
  pub clock: Arc<dyn Fn() -> Instant + Send + Sync>,
}

impl Config {
  pub fn from_env() -> Self {
    Self {
      home: crate::home(),
      hub: Hub::new(),
      loader: Arc::new(Wavo),
      fake_mic: audio::fake_mic(),
      fake_system: system_audio::fake(),
      clock: Arc::new(Instant::now),
    }
  }
}

#[derive(Debug, Clone, Default, PartialEq)]
pub struct Status {
  pub state: Phase,
  pub recording: Option<RecordingStatus>,
  pub engine: EngineStatus,
  pub last: Option<Last>,
  /// The text of the last dictation that had one: the menu's Copy Last Dictation and the insert
  /// shortcut take it.
  pub last_text: Option<String>,
  /// The insert shortcut's last press.
  pub inserted: Option<Inserted>,
  /// The entry of the dictation in progress, recording or transcribing.
  pub current: Option<i64>,
  /// With [settings::KEYBOARD], the language of the dictation in progress: the layout's while it
  /// records, then the one it is transcribed in; `None` for a layout without one.
  pub language: Option<String>,
  /// With [Settings::live_preview], what the dictation in progress said so far, until its text.
  pub preview: Option<live::Text>,
  /// Entries being transcribed again.
  pub retranscribing: Vec<i64>,
  /// Entries transcribed again in this run, whose first text a restore puts back.
  pub restorable: Vec<i64>,
  /// The last problem that is no entry's: the microphone did not open, a failed retranscription…
  pub error: Option<String>,
  /// Settings problems, the model fallback, and the current or last dictation's.
  pub warnings: Vec<String>,
  /// Why no model can transcribe now: recordings are kept for later.
  pub no_model: Option<NoModel>,
  /// The history in use is the one in memory, kept until Wavo quits.
  pub in_memory: bool,
  /// The meeting being recorded.
  pub meeting: Option<MeetingStatus>,
  pub meetings: Meetings,
}

#[derive(Debug, Clone, PartialEq)]
pub struct MeetingStatus {
  /// Its time is the time since then.
  pub began: Instant,
  pub dir: PathBuf,
  /// The devices "Me" and "Them" record; empty while none is open.
  pub mic: String,
  pub system: String,
  pub mic_paused: bool,
  pub warnings: Vec<String>,
  /// What was said so far ([Meeting::parts]); `None` while nothing transcribes it as it records
  /// (no model, no voice activity detector).
  pub live: Option<Arc<Vec<Part>>>,
  /// Speech waits for its words in [MeetingStatus::live] ([Meeting::next_chunk]).
  pub hearing: bool,
}

/// The meetings recorded before.
#[derive(Debug, Clone, Default, PartialEq)]
pub struct Meetings {
  /// Wavo died while they recorded: each waits for the person's Finish or Delete.
  pub unfinished: Vec<Unfinished>,
  /// The meeting being transcribed, and how much of it is done, in percent.
  pub transcribing: Option<(PathBuf, u8)>,
  /// A stopped meeting waits for a model of meetings to download: the voice activity detector
  /// ([engine::detector]), or the diarizer ([engine::diarizer]).
  pub waits_for: Option<&'static ModelInfo>,
  /// Their transcription failed: each waits for the person's Try Again or Delete.
  pub failed: Vec<Failed>,
  /// The last one's transcript.
  pub last: Option<PathBuf>,
}

/// Why no model transcribes; said in the app's language.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum NoModel {
  NoneDownloaded,
  Gone { model: String },
  LoadFailed { model: String, error: String },
}

impl Display for NoModel {
  fn fmt(&self, f: &mut fmt::Formatter) -> fmt::Result {
    match self {
      Self::NoneDownloaded => t!("no model is downloaded").fmt(f),
      Self::Gone { model } => f.write_str(&t!("{model} is not on disk", model)),
      Self::LoadFailed { model, error } => {
        f.write_str(&t!("{model} could not be loaded: {error}", model, error))
      }
    }
  }
}

impl std::error::Error for NoModel {}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Default)]
pub enum Phase {
  #[default]
  Idle,
  Recording,
  Transcribing,
}

#[derive(Debug, Clone, PartialEq)]
pub struct RecordingStatus {
  pub device: String,
  pub seconds: f64,
}

#[derive(Debug, Clone, PartialEq, Default)]
pub struct EngineStatus {
  /// Model file name without extension, once an engine has one.
  pub model: Option<String>,
  pub phase: engine::Phase,
  /// Where the loaded model runs.
  pub device: Option<String>,
  /// The loaded model runs on a GPU emulated on the CPU.
  pub software_gpu: bool,
  /// Finished and planned pieces of the job in progress.
  pub progress: Option<(usize, usize)>,
}

/// How a dictation ended, shown once; the history keeps none of it.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Default)]
pub enum Outcome {
  Done,
  /// The engine failed (the entry is kept without text) or the recording did not close.
  #[default]
  Failed,
  /// Speech of which the engine made no text: a language the model does not know, most likely.
  NoText,
  /// Speech recorded while no model could transcribe it: kept without text.
  NoModel,
  /// No speech: the engine was not called, nothing is kept.
  NoSpeech,
  Cancelled,
}

#[derive(Debug, Clone, Default, PartialEq)]
pub struct Last {
  pub take: Take,
  pub entry: Option<i64>,
  pub outcome: Outcome,
  pub text: String,
  pub error: Option<String>,
  pub pasted: bool,
  pub not_pasted: Option<String>,
  /// From the stop to the text, pasted or not.
  pub took_ms: Option<u64>,
}

/// What came of a press of the insert shortcut.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Inserted {
  /// Its number, from 1.
  pub press: u64,
  pub refused: Option<String>,
}

/// What a platform shell shows, sent to the [`Observer`] after every change.
#[derive(Debug, Clone)]
pub struct Update {
  pub status: Status,
  pub settings: Settings,
  /// The level of the recording in progress.
  pub meter: Option<Meter>,
  /// Moves on every change of the history: a history window reloads then.
  pub history: u64,
}

/// Called on the session thread; it must return at once.
pub type Observer = Box<dyn FnMut(Update) + Send>;

// MARK: Session

/// Dropping it ends the session thread: a recording in progress is closed and kept (the next
/// start adopts it).
pub struct Session {
  handle: Handle,
  thread: Option<JoinHandle<()>>,
}

#[derive(Clone)]
pub struct Handle(Sender<Msg>);

#[derive(Debug, Clone, PartialEq, Eq)]
pub enum Request {
  /// Transcribe an entry's recording again with a model (wavo's name, or a file's path), else
  /// the dictations'; new text replaces the text.
  Retranscribe(i64, Option<String>),
  /// Put back the text an entry had before it was transcribed again in this run.
  Restore(i64),
  /// Delete entries with their recordings, none of them while one is being transcribed.
  Delete(Vec<i64>),
  /// An export or an import ended: the update after it carries the history's change, and a
  /// delete of the saved history that waited for it runs.
  Transferred,
  /// Delete the history saved on disk, in use or left there while the history is kept until Wavo
  /// quits: once no dictation nor a transcription again runs, nor an export or an import of it.
  DeleteSaved,
  /// The app quits for an update: no dictation runs, as the session stands after what was sent
  /// before it, and none starts from then on; an error while one runs, which ends as usual, or
  /// while a meeting records.
  Close,
  /// Record a meeting: one at a time, none once closed.
  StartMeeting,
  StopMeeting,
  /// "Me" is zeros while paused, its microphone open.
  PauseMic(bool),
  /// An unfinished meeting goes on as one stopped: it is transcribed.
  FinishMeeting(PathBuf),
  /// A meeting's folder goes: not the one recording nor one waiting to be transcribed.
  DeleteMeeting(PathBuf),
  /// A meeting whose transcription failed goes on from where it stopped; with a model, a failed or
  /// transcribed one is transcribed again from the start by it, its voices kept.
  RetryMeeting(PathBuf, Option<String>),
}

enum Msg {
  Input(Input),
  /// An edge of the insert shortcut ([Handle::insert_key]).
  InsertKey(Input),
  Request(Request, Sender<Result<(), String>>),
  Edit(Box<dyn FnOnce(&mut Settings) + Send>),
  CheckModel,
  /// A microphone came or went ([SlowStart::inputs_changed]).
  InputsChanged,
  /// The keyboard layout's language now ([Handle::keyboard]).
  Keyboard(Option<String>),
  /// The model at this path is prepared for the Neural Engine now.
  Prepared(PathBuf),
  /// The computer goes to sleep, or woke ([Handle::asleep]).
  Asleep(bool),
  /// The meeting in this folder had its "Them" diarized, or why not.
  Diarized(PathBuf, Result<(), String>),
  Quit,
}

impl Session {
  /// Loads the settings and the history in `config.home` and starts the session thread; the
  /// observer's first update comes once the history is recovered.
  pub fn start<O: TextOutput>(config: Config, output: O, observer: Observer) -> Result<Self> {
    fs::create_dir_all(&config.home)
      .with_context(|| format!("create {}", config.home.display()))?;
    let file = config.home.join(settings::FILE);
    if !file.exists() && !output.can_paste() {
      Settings::without_paste().save(&file)?;
    }

    // A file from before the copy switch: copied, as it was, where nothing is pasted.
    let old =
      fs::read(&file).ok().and_then(|b| serde_json::from_slice::<serde_json::Value>(&b).ok());
    let old = old.is_some_and(|v| v.get("copy_unpasted").is_none());
    let (mut settings, warning) = Settings::load(&file);
    if let Some(w) = &warning {
      warn!("{w}");
    }

    if old && (!settings.auto_paste || !output.pastes()) {
      settings.copy_unpasted = true;
      if let Err(e) = settings.save(&file) {
        warn!("settings: {e:#}");
      }
    }

    // The star's ask counts from the first start that has it.
    if settings.star_since.is_none() && settings.star_due() && warning.is_none() {
      settings.star_since = Some(now_ms());
      if let Err(e) = settings.save(&file) {
        warn!("settings: {e:#}");
      }
    }

    let history = History::open_as(&config.home, settings.history_retention.in_memory())?;
    let (tx, rx) = unbounded();
    let (events_tx, events) = unbounded();
    let controller = Controller {
      tx: tx.clone(),
      machine: Machine::new(settings.activation),
      settings,
      history,
      output,
      config,
      engine: None,
      events_tx,
      events,
      next_job: 0,
      dictation: None,
      pasted: None,
      last: None,
      last_text: None,
      inserted: None,
      insert_down: None,
      last_warnings: Vec::new(),
      retranscribing: Vec::new(),
      originals: BTreeMap::new(),
      untried: false,
      delete_saved: false,
      saved_deletes: 0,
      switch_failed: None,
      closed: false,
      model_path: None,
      model_error: None,
      model_fallback: None,
      keyboard: None,
      error: None,
      settings_warning: warning,
      slow_start: SlowStart::default(),
      meeting: None,
      live: Live::new(),
      live_engine: None,
      unfinished: Vec::new(),
      stopped: Vec::new(),
      transcription: None,
      meeting_next: false,
      waits_for: None,
      meeting_engine: None,
      again_engine: None,
      failed: Vec::new(),
      last_meeting: None,
      tick: Instant::now(),
      observer,
      published: None,
    };

    let spawn = thread::Builder::new().name("session".into()).spawn(move || controller.run(rx));
    let thread = spawn.context("spawn the session thread")?;
    Ok(Self { handle: Handle(tx), thread: Some(thread) })
  }

  pub fn handle(&self) -> Handle {
    self.handle.clone()
  }
}

impl Drop for Session {
  fn drop(&mut self) {
    let _ = self.handle.0.send(Msg::Quit);
    if let Some(thread) = self.thread.take() {
      let _ = thread.join();
    }
  }
}

impl Handle {
  pub fn input(&self, input: Input) {
    let _ = self.0.send(Msg::Input(input));
  }

  /// An edge of the shortcut that inserts the last dictation.
  pub fn insert_key(&self, input: Input) {
    let _ = self.0.send(Msg::InsertKey(input));
  }

  /// Edits apply in order to the latest settings, which are saved and used from then on.
  pub fn edit_settings(&self, edit: impl FnOnce(&mut Settings) + Send + 'static) {
    let _ = self.0.send(Msg::Edit(Box::new(edit)));
  }

  /// The models on disk changed: which one transcribes is looked at again.
  pub fn check_model(&self) {
    let _ = self.0.send(Msg::CheckModel);
  }

  /// A microphone came or went, or the system's default or the lid changed: one unplugged starts
  /// fast once plugged in again, and a meeting's microphone opens what the setting picks now.
  pub fn inputs_changed(&self) {
    let _ = self.0.send(Msg::InputsChanged);
  }

  /// The computer goes to sleep (`true`), or woke: a meeting's clock stands still meanwhile.
  pub fn asleep(&self, asleep: bool) {
    let _ = self.0.send(Msg::Asleep(asleep));
  }

  /// The keyboard layout's language (`ru`), at the start and on every change; `None` for a layout
  /// without one. With [settings::KEYBOARD] a dictation goes by the one told last when its
  /// recording closes.
  pub fn keyboard(&self, language: Option<String>) {
    let _ = self.0.send(Msg::Keyboard(language));
  }

  pub fn request(&self, request: Request) -> Result<(), String> {
    let (reply, rx) = bounded(1);
    if self.0.send(Msg::Request(request, reply)).is_err() {
      return Err("the session has stopped".into());
    }

    rx.recv_timeout(REQUEST_TIMEOUT).unwrap_or_else(|_| Err("the session did not answer".into()))
  }
}

// MARK: Controller

/// The engine for the model that transcribes now.
struct Loaded {
  /// The model file's name without extension.
  name: String,
  /// wavo's, unless the model is a file of the person's own.
  info: Option<&'static ModelInfo>,
  path: PathBuf,
  engine: Engine,
  /// The load ([engine::Ran::load]) whose job on the GPU asked for a prepare ([Controller::heal]).
  healed: Option<u64>,
}

struct Job {
  id: u64,
  model: String,
  /// wavo's, unless the model is a file of the person's own.
  info: Option<&'static ModelInfo>,
  language: Option<String>,
  /// The one it runs on, which a model change may have replaced since.
  engine: Engine,
}

impl Job {
  /// The language of its text, when known: its model's only one, whatever the setting says, as
  /// such a model isn't told another, else the one it was told.
  fn text_language(&self) -> Option<&str> {
    let only = self.info.and_then(|m| if let [code] = m.langs { Some(*code) } else { None });
    only.or(self.language.as_deref())
  }
}

/// An entry's text before it was transcribed again.
struct Original {
  text: String,
  model: Option<String>,
  language: Option<String>,
}

struct Retranscription {
  job: Job,
  entry: i64,
  /// Started by itself, not asked for: its failure is no news.
  auto: bool,
}

/// When a recording stopped at `stopped` closes, its voice pausing for `pause` at `now`: once the
/// pause reaches [TAIL_PAUSE], but not before [POST_ROLL] nor after [TAIL_MAX] from the stop. A
/// word the person finishes after the release is kept; silence costs only the post-roll.
fn tail_end(stopped: Instant, now: Instant, pause: Duration) -> Instant {
  let quiet = now + TAIL_PAUSE.saturating_sub(pause);
  quiet.clamp(stopped + POST_ROLL, stopped + TAIL_MAX)
}

/// The last paste, which a next one may go on from.
struct Pasted<T> {
  target: T,
  /// By [Config::clock].
  at: Instant,
  /// Its text didn't end its sentence.
  open: bool,
}

/// A stopped meeting being transcribed, and its chunk with the engine.
struct MeetingText {
  files: Transcribing,
  chunk: Option<(Chunk, Job)>,
  /// Its "Them" is being diarized on a thread of its own ([Msg::Diarized]).
  diarizing: bool,
}

/// The text of the meeting recording ([Controller::transcribe_live]).
struct Live {
  /// Its chunk with the engine.
  chunk: Option<(Chunk, Job)>,
  /// When its tracks are looked at next for one.
  next: Instant,
  /// [MeetingStatus::live]
  parts: Option<Arc<Vec<Part>>>,
  /// Speech waits for its words, as the tracks were last looked at.
  speech: bool,
  /// It stopped on an error: the stop transcribes the rest.
  failed: bool,
}

impl Live {
  fn new() -> Self {
    Self { chunk: None, next: Instant::now(), parts: None, speech: false, failed: false }
  }
}

/// A dictation's span in the meeting recording meanwhile, on the meeting's clock.
struct InMeeting {
  dir: PathBuf,
  from_ms: u64,
  /// Once its recorder closed, or the meeting stopped.
  to_ms: Option<u64>,
}

impl InMeeting {
  /// Its end, now: its recorder closed.
  fn close(&mut self, meeting: Option<&Meeting>) {
    if let Some(m) = meeting.filter(|m| m.dir() == self.dir) {
      self.to_ms.get_or_insert(m.elapsed().as_millis() as u64);
    }
  }
}

struct Dictation<T> {
  /// How it ends, as it goes.
  last: Last,
  target: Option<T>,
  /// The target's app.
  app: Option<String>,
  /// The target is this app's own window ([TextOutput::own]): no entry, no recording kept.
  own: bool,
  /// Through the microphone of a meeting, not paused.
  meeting: Option<InMeeting>,
  /// Unix ms.
  created_at: i64,
  /// Its recording's name; `None` in memory.
  audio: Option<String>,
  started: Instant,
  /// When it started by [Config::clock], which the last paste's time is measured to.
  began: Instant,
  /// The tail ([tail_end]) runs from then until the recorder closes.
  stopped: Option<Instant>,
  recorder: Option<Recorder>,
  /// The engine loads the model for it.
  prewarmed: bool,
  /// With [Settings::live_preview]: the text so far, and when it asks the engine next.
  preview: Option<(Preview, Instant)>,
  /// When the preview's last job went to the engine.
  asked: Instant,
  job: Option<Job>,
  duration_ms: i64,
  warnings: Vec<String>,
}

struct Controller<O: TextOutput> {
  /// Its own inbox, for what background threads tell it.
  tx: Sender<Msg>,
  config: Config,
  machine: Machine,
  settings: Settings,
  history: History,
  output: O,
  engine: Option<Loaded>,
  events_tx: Sender<engine::Event>,
  events: Receiver<engine::Event>,
  next_job: u64,
  dictation: Option<Dictation<O::Target>>,
  pasted: Option<Pasted<O::Target>>,
  last: Option<Last>,
  /// [Status::last_text]
  last_text: Option<String>,
  inserted: Option<Inserted>,
  /// The insert shortcut's last press or repeat, if no release came after it.
  insert_down: Option<Instant>,
  last_warnings: Vec<String>,
  retranscribing: Vec<Retranscription>,
  originals: BTreeMap<i64, Original>,
  /// Entries without text may wait for the model now found.
  untried: bool,
  /// The saved history goes once nothing runs ([Request::DeleteSaved]).
  delete_saved: bool,
  /// How many times it went: the update's history revision moves with it, so a window counts it
  /// again also while the history in use is the one in memory.
  saved_deletes: u64,
  /// The retention whose history could not be opened: the one in use stays.
  switch_failed: Option<Retention>,
  /// The app quits for an update ([Request::Close]): no dictation starts.
  closed: bool,
  /// The model [`Controller::check_model`] last found.
  model_path: Option<PathBuf>,
  model_error: Option<NoModel>,
  /// The warning of a chosen model not on disk while another one transcribes.
  model_fallback: Option<String>,
  /// The keyboard layout's language, as the app told it last.
  keyboard: Option<String>,
  error: Option<String>,
  settings_warning: Option<String>,
  slow_start: SlowStart,
  meeting: Option<Meeting>,
  live: Live,
  /// The engine of the meeting recording's model when the dictation's is another one.
  live_engine: Option<Loaded>,
  unfinished: Vec<Unfinished>,
  /// Stopped meetings to transcribe, the oldest first; the first one is being transcribed.
  stopped: Vec<PathBuf>,
  transcription: Option<MeetingText>,
  /// A chunk without speech was done: the loop comes back at once for the next, after what waits.
  meeting_next: bool,
  /// [Meetings::waits_for]
  waits_for: Option<&'static ModelInfo>,
  /// The engine of the meetings' model when it is another than the dictation's.
  meeting_engine: Option<Loaded>,
  /// The engine of a model picked to transcribe entries again, another than the dictations':
  /// until it has none left ([Controller::again_engine]).
  again_engine: Option<Loaded>,
  failed: Vec<Failed>,
  /// The last meeting's transcript.
  last_meeting: Option<PathBuf>,
  /// A meeting's next look at its warnings and files ([TICK]).
  tick: Instant,
  observer: Observer,
  /// The last update's status (without the recording's time), settings and history changes.
  published: Option<(Status, Settings, u64)>,
}

impl<O: TextOutput> Controller<O> {
  fn run(mut self, rx: Receiver<Msg>) {
    // What a crash left, before any recording makes new files; the model found now is no new one.
    let _ = self.check_model();
    self.untried = false;
    self.prepare();
    if let Err(e) = self.history.recover(now_ms()) {
      warn!("history recovery: {e:#}");
    }

    self.cleanup();
    self.unfinished = meeting::recover(&self.config.home);
    let pending = meeting::pending(&self.config.home);
    (self.stopped, self.failed, self.last_meeting) =
      (pending.stopped, pending.failed, pending.last);
    self.transcribe_meetings();
    self.publish();
    let events = self.events.clone();
    loop {
      let recorder = self.dictation.as_ref().and_then(|d| Some((d.recorder.as_ref()?, d.stopped)));
      let failures = recorder.map_or_else(never, |(r, _)| r.failures().clone());
      let tail = match recorder {
        Some((r, Some(stopped))) => at(tail_end(stopped, Instant::now(), r.meter().pause())),
        _ => never(),
      };
      let preview = match (recorder, self.dictation.as_ref().and_then(|d| d.preview.as_ref())) {
        (Some((_, None)), Some((p, next))) if p.job().is_none() => at(*next),
        _ => never(),
      };
      let listed = !self.unfinished.is_empty() || !self.failed.is_empty();
      let tick = if self.meeting.is_some() || listed { at(self.tick) } else { never() };
      let next = if mem::take(&mut self.meeting_next) { at(Instant::now()) } else { never() };
      let live = match &self.live {
        l if self.meeting.is_some()
          && self.dictation.is_none()
          && l.chunk.is_none()
          && !l.failed =>
        {
          at(l.next)
        }
        _ => never(),
      };

      select! {
        recv(rx) -> msg => match msg {
          Ok(Msg::Quit) | Err(_) => break,
          Ok(msg) => self.on_msg(msg),
        },
        recv(failures) -> failure => self.on_mic_failure(failure.unwrap_or_default()),
        recv(tail) -> _ => self.on_tail(),
        recv(preview) -> _ => self.preview(),
        recv(events) -> event => self.on_engine(event.unwrap()),
        recv(tick) -> _ => self.meeting_tick(),
        recv(next) -> _ => {}
        recv(live) -> _ => {}
      }

      self.attach_meeting_mic();
      self.switch_history();
      self.delete_saved_history();
      self.transcribe_untried();
      self.transcribe_meetings();
      self.transcribe_live();
      self.publish();
    }

    // Quit while a meeting records stops it: what was recorded is transcribed on the next start.
    if self.meeting.is_some() {
      let _ = self.stop_meeting();
    }

    // A delete of the saved history that waited: once more, else the log says it did not happen.
    self.switch_history();
    self.delete_saved_history();
    if self.delete_saved {
      warn!("history: quit before the saved history could be deleted: it stays on disk");
    }

    // Quit in the middle of a transcription: the entry is not tried, the next start takes it.
    let dictation = self.dictation.as_ref().filter(|d| d.job.is_some()).and_then(|d| d.last.entry);
    for id in dictation.into_iter().chain(self.retranscribing.iter().map(|r| r.entry)) {
      log_history(self.history.db.mark_untried(id));
    }
  }

  fn publish(&mut self) {
    let status = self.status();
    let mut key = status.clone();
    if let Some(r) = key.recording.as_mut() {
      r.seconds = 0.0;
    }

    let key = (key, self.settings.clone(), self.history.db.changes() + self.saved_deletes);
    if self.published.as_ref() == Some(&key) {
      return;
    }

    let history = key.2;
    self.published = Some(key);
    let meter = self.dictation.as_ref().and_then(|d| d.recorder.as_ref()).map(Recorder::meter);
    (self.observer)(Update { status, settings: self.settings.clone(), meter, history });
  }

  fn on_msg(&mut self, msg: Msg) {
    match msg {
      Msg::Input(Input::KeyDown { .. } | Input::Toggle) if self.closed => {}
      Msg::Input(input) => {
        // A press is a new attempt: the last one's error goes.
        if matches!(input, Input::KeyDown { repeat: false, .. }) && self.error.take().is_some() {
          self.publish();
        }

        self.feed(input);
      }
      Msg::InsertKey(input) => {
        if self.insert_pressed(input) {
          self.insert_last();
        }
      }
      Msg::Request(request, reply) => {
        let _ = reply.send(self.on_request(request).map_err(|e| format!("{e:#}")));
      }
      Msg::Edit(edit) => {
        let mut settings = self.settings.clone();
        edit(&mut settings);
        self.apply_settings(settings);
      }
      Msg::CheckModel => {
        let path = self.check_model().ok().map(|(path, _)| path);
        if self.engine.as_ref().is_some_and(|l| Some(&l.path) != path.as_ref()) {
          self.engine = None;
        }

        self.prepare();
      }
      Msg::InputsChanged => {
        self.slow_start.inputs_changed(&audio::devices());
        self.reopen_meeting_mic();
      }
      Msg::Keyboard(language) => {
        let before = self.route();
        self.keyboard = language;
        if self.route() == before {
          return;
        }

        self.restart_preview();
        if self.route().0 == before.0 {
          return;
        }

        // As a change of the Model: its thread finishes its jobs, then drops the model, and its
        // load error goes with it.
        self.engine = None;
        let _ = self.check_model();
        self.prepare();
        // A recording loads the model it now goes to while the person speaks.
        let recording = self.dictation.as_ref().is_some_and(|d| d.prewarmed && d.job.is_none());
        if recording && let Ok(loaded) = self.engine() {
          loaded.engine.prewarm();
        }
      }
      Msg::Prepared(path) => {
        // Loaded on the GPU meanwhile: the next job loads it on the Neural Engine, in ~0.1 s.
        let on_gpu = |l: &Loaded| {
          let device = l.engine.status().device.unwrap_or_default();
          l.path == path && !device.contains("Neural Engine")
        };

        if self.settings.neural_engine && self.engine.as_ref().is_some_and(on_gpu) {
          self.engine = None;
        }
      }
      Msg::Asleep(asleep) => match (&mut self.meeting, asleep) {
        (Some(m), true) => m.sleep(),
        (Some(m), false) => m.wake(),
        (None, _) => {}
      },
      Msg::Diarized(dir, result) => {
        let Some(t) = self.transcription.as_mut().filter(|t| t.files.dir == dir) else { return };
        t.diarizing = false;
        if let Err(e) = result {
          self.meeting_failed(e);
        }
      }
      Msg::Quit => unreachable!("handled by the loop"),
    }
  }

  fn on_request(&mut self, request: Request) -> Result<()> {
    match request {
      Request::Retranscribe(id, model) => {
        let entry =
          self.history.db.get_entry(id)?.ok_or_else(|| anyhow!("no history entry {id}"))?;
        self.retranscribe(entry, model.as_deref(), false)
      }
      Request::Restore(id) => {
        if self.is_busy(id) {
          bail!("entry {id} is being transcribed");
        }

        let Some(o) = self.originals.get(&id) else { bail!("entry {id} has no text before") };
        let (model, language) = (o.model.as_deref(), o.language.as_deref());
        self.history.db.update_text(id, &o.text, model, language)?;
        // Kept until the text is back: a failed write can be tried again.
        self.originals.remove(&id);
        Ok(())
      }
      Request::Delete(ids) => self.delete(&ids),
      Request::Transferred => Ok(()),
      Request::DeleteSaved => {
        self.delete_saved = true;
        Ok(())
      }
      Request::Close => {
        if self.dictation.is_some() {
          bail!("a dictation runs");
        }

        if self.meeting.is_some() {
          bail!("a meeting is being recorded");
        }

        info!("closed for the update: no dictation starts");
        self.closed = true;
        Ok(())
      }
      Request::StartMeeting => self.start_meeting(),
      Request::StopMeeting => self.stop_meeting(),
      Request::PauseMic(paused) => {
        let Some(m) = &mut self.meeting else { bail!("no meeting is being recorded") };
        info!("meeting: the microphone {}", if paused { "paused" } else { "on again" });
        m.pause_mic(paused);
        Ok(())
      }
      Request::FinishMeeting(dir) => {
        self.find_unfinished(&dir)?;
        ensure!(!self.forget_gone(&dir), "{} is gone", dir.display());
        meeting::finish(&dir)?;
        info!("meeting: {} finished", dir.display());
        self.unfinished.retain(|u| u.dir != dir);
        self.stopped.push(dir);
        Ok(())
      }
      Request::DeleteMeeting(dir) => {
        let ours = dir.parent() == Some(self.config.home.join(meeting::FOLDER).as_path());
        ensure!(ours, "{} is no meeting", dir.display());
        let recording = self.meeting.as_ref().is_some_and(|m| m.dir() == dir);
        ensure!(!recording, "{} is being recorded", dir.display());
        ensure!(!self.stopped.contains(&dir), "{} is being transcribed", dir.display());
        if !self.forget_gone(&dir) {
          meeting::delete(&dir)?;
          info!("meeting: {} deleted", dir.display());
          self.unfinished.retain(|u| u.dir != dir);
          self.failed.retain(|f| f.dir != dir);
          self.last_meeting.take_if(|p| p.starts_with(&dir));
        }

        Ok(())
      }
      Request::RetryMeeting(dir, model) => {
        let failed = self.failed.iter().any(|f| f.dir == dir);
        ensure!(failed || model.is_some(), "{} has not failed", dir.display());
        ensure!(!self.stopped.contains(&dir), "{} is being transcribed", dir.display());
        ensure!(!self.forget_gone(&dir), "{} is gone", dir.display());
        meeting::retry(&dir, model.as_deref())?;
        info!("meeting: {} transcribed again by {model:?}", dir.display());
        self.failed.retain(|f| f.dir != dir);
        self.stopped.push(dir);
        Ok(())
      }
    }
  }

  fn feed(&mut self, input: Input) {
    let Some(effect) = self.machine.handle(input) else { return };
    debug!(?input, ?effect, "session");
    match effect {
      Effect::StartRecording(take) => self.start_recording(take),
      Effect::StopRecording(_) => self.stop_recording(),
      Effect::CancelRecording(_) => self.cancel(),
      Effect::AbortRecording(_) => {
        // The last dictation and its warnings stay the ones before.
        let (last, warnings) = (self.last.take(), mem::take(&mut self.last_warnings));
        self.cancel();
        (self.last, self.last_warnings) = (last, warnings);
      }
      Effect::CancelTranscription(_) => self.cancel(),
    }
  }

  fn apply_settings(&mut self, new: Settings) {
    if new == self.settings {
      return;
    }

    if let Err(e) = new.save(&self.config.home.join(settings::FILE)) {
      warn!("{e:#}");
      self.error = Some(t!("could not save the settings: {e}", e = format!("{e:#}")));
    }

    let old = mem::replace(&mut self.settings, new);
    if old.microphone != self.settings.microphone {
      self.slow_start.chosen();
      self.reopen_meeting_mic();
    }

    self.machine.activation = self.settings.activation;
    let keyboard = self.keyboard.as_deref();
    let (was, route) = (old.route(keyboard), self.settings.route(keyboard));
    let model_changed = was.0 != route.0;
    if was != route {
      self.restart_preview();
    }

    if model_changed
      || old.unload_after_minutes != self.settings.unload_after_minutes
      || old.neural_engine != self.settings.neural_engine
    {
      // Its thread finishes its jobs, then drops the model.
      self.engine = None;
    }

    if model_changed {
      let _ = self.check_model();
    }

    if model_changed || old.neural_engine != self.settings.neural_engine {
      self.prepare();
    }

    if old.history_retention != self.settings.history_retention {
      // Each change tries the switch again, also to a choice that failed before.
      self.switch_failed = None;
      self.cleanup();
    }
  }

  // MARK: Models

  /// The model choice and the language for a dictation now: by the keyboard layout's language
  /// with [settings::KEYBOARD].
  fn route(&self) -> (Option<String>, Option<String>) {
    self.settings.route(self.keyboard.as_deref())
  }

  /// The model to transcribe with, from the files on disk and the choice, without loading it, and
  /// wavo's info on it; or why there is none.
  fn check_model(&mut self) -> Result<(PathBuf, Option<&'static ModelInfo>), NoModel> {
    let chosen = self.route().0;
    if let Some(chosen) = &chosen
      && let Ok(path) = engine::resolve(&self.config.hub, chosen)
    {
      (self.model_error, self.model_fallback) = (None, None);
      let info = engine::lookup_in(&self.config.hub, chosen).ok();
      return Ok((self.found_model(path), info));
    }

    let error = match (engine::downloaded(&self.config.hub).into_iter().next(), chosen) {
      (Some((info, path)), chosen) => {
        let note = chosen.map(|c| {
          t!(
            "{chosen} is not on disk: {model} transcribes instead",
            chosen = shown(&c),
            model = shown(info.name)
          )
        });
        (self.model_error, self.model_fallback) = (None, note);
        return Ok((self.found_model(path), Some(info)));
      }
      (None, Some(chosen)) => NoModel::Gone { model: shown(&chosen) },
      (None, None) => NoModel::NoneDownloaded,
    };

    (self.model_path, self.model_fallback) = (None, None);
    self.model_error = Some(error.clone());
    Err(error)
  }

  /// Another model than before may transcribe the entries without text.
  fn found_model(&mut self, path: PathBuf) -> PathBuf {
    if self.model_path.as_ref() != Some(&path) {
      self.untried = true;
      self.model_path = Some(path.clone());
    }

    path
  }

  /// The model found, prepared for the Neural Engine ahead of its first dictation, as the app
  /// starts or another model is found, and after a job on the GPU ([Controller::heal]): a new app
  /// binary compiles it again once.
  fn prepare(&self) {
    let Some(path) = &self.model_path else { return };
    if !self.settings.neural_engine {
      return;
    }

    let (tx, prepared) = (self.tx.clone(), path.clone());
    self.config.loader.prepare(path, Box::new(move || _ = tx.send(Msg::Prepared(prepared))));
  }

  /// None on disk, or one that does not load.
  fn no_model(&self) -> Option<NoModel> {
    self.model_error.clone().or_else(|| {
      let loaded = self.engine.as_ref()?;
      let error = loaded.engine.status().load_error?;
      Some(NoModel::LoadFailed { model: loaded_label(loaded.info, &loaded.name), error })
    })
  }

  /// The engine of the model to transcribe with: one of another model goes.
  fn engine(&mut self) -> Result<&Loaded, NoModel> {
    let (path, info) = self.check_model()?;
    if self.engine.as_ref().is_some_and(|l| l.path != path) {
      self.engine = None;
    }

    if self.engine.is_none() {
      self.engine = Some(self.start_engine(path, info));
    }

    Ok(self.engine.as_ref().unwrap())
  }

  fn start_engine(&self, path: PathBuf, info: Option<&'static ModelInfo>) -> Loaded {
    let name = file_stem(&path);
    info!("model {name} ({})", path.display());
    let (loader, ane) = (self.config.loader.clone(), self.settings.neural_engine);
    let (unload_after, events) = (self.settings.unload_after(), self.events_tx.clone());
    let engine = Engine::start(loader, path.clone(), ane, unload_after, events);
    Loaded { name, info, path, engine, healed: None }
  }

  fn next_job(&mut self, model: String, language: Option<String>) -> Job {
    self.next_job += 1;
    let Loaded { info, engine, .. } = self.engine.as_ref().unwrap();
    Job { id: self.next_job, model, info: *info, language, engine: engine.clone() }
  }

  fn on_engine(&mut self, event: engine::Event) {
    let engine::Event::Done(id, result, ran) = event else { return };
    let chunk = self.transcription.as_ref().and_then(|t| t.chunk.as_ref());
    if chunk.is_some_and(|(_, job)| job.id == id) {
      return self.on_chunk(result);
    }

    if self.live.chunk.as_ref().is_some_and(|(_, job)| job.id == id) {
      return self.on_live_chunk(result);
    }

    let result = result.map(|heard| heard.text);
    if let Some((p, _)) = self.dictation.as_mut().and_then(|d| d.preview.as_mut())
      && p.job() == Some(id)
    {
      return self.on_preview(id, result);
    }

    let dictation = self.dictation.as_ref().and_then(|d| d.job.as_ref()).filter(|j| j.id == id);
    let retranscription = self.retranscribing.iter().map(|r| &r.job).find(|j| j.id == id);
    // A job of an engine replaced since tells nothing of the one now.
    let current = dictation
      .or(retranscription)
      .is_some_and(|j| self.engine.as_ref().is_some_and(|l| l.engine.same(&j.engine)));
    if self.dictation.as_ref().and_then(|d| d.job.as_ref()).is_some_and(|j| j.id == id) {
      self.on_transcribed(result);
    } else if let Some(at) = self.retranscribing.iter().position(|r| r.job.id == id) {
      let r = self.retranscribing.remove(at);
      self.on_retranscribed(r, result);
    }

    if current && let Some(ran) = ran {
      self.heal(ran);
    }
  }

  /// A job ran on the GPU with the Neural Engine on: the model is prepared again, after the text
  /// went out. Its mark of this app binary may have gone stale (another build of the app, an OS
  /// update), and then every load goes to the GPU; the prepare loads and marks it (~0.1 s), and
  /// [Msg::Prepared] moves the next job to the Neural Engine. Asked once per load of the model: a
  /// prepare that fails is not tried after every job, and a mark that goes stale later is still
  /// healed after the next load.
  fn heal(&mut self, ran: engine::Ran) {
    let Some(loaded) = self.engine.as_mut() else { return };
    if ran.device.contains("Neural Engine") || loaded.healed == Some(ran.load) {
      return;
    }

    loaded.healed = Some(ran.load);
    self.prepare();
  }

  /// The outcome, text and error of the result of `loaded`'s engine.
  fn outcome(
    loaded: Option<&Loaded>,
    result: Result<String, EngineError>,
  ) -> (Outcome, String, Option<String>) {
    match result {
      Ok(text) if text.trim().is_empty() => {
        let note = loaded.and_then(|l| l.info).and_then(understands_only);
        (Outcome::NoText, String::new(), note)
      }
      Ok(text) => (Outcome::Done, text.trim().to_owned(), None),
      Err(EngineError::Load(error)) => {
        let model = loaded.map_or(t!("the model").to_string(), |l| loaded_label(l.info, &l.name));
        (Outcome::NoModel, String::new(), Some(NoModel::LoadFailed { model, error }.to_string()))
      }
      Err(e) => (Outcome::Failed, String::new(), Some(e.to_string())),
    }
  }

  // MARK: Dictation

  /// The microphone first, and the shell shows the recording at once; then the focus check (up to
  /// a second) and the engine loads the model while the person speaks.
  fn start_recording(&mut self, take: Take) {
    let started = Instant::now();
    let created_at = now_ms();
    let recordings = self.history.recordings.as_ref().filter(|_| self.kept());
    let file = recordings.map(|r| r.new_file(created_at));
    // A meeting's microphone is open: never a second stream of the device.
    let shared = self.meeting.as_ref().and_then(Meeting::mic);
    let source = shared.map_or_else(|| self.mic_source(), Source::Shared);
    let recorder = match Recorder::start(&source, file.as_ref().map(|(_, wav)| wav.as_path())) {
      Ok(recorder) => recorder,
      Err(e) => {
        let error = t!("could not start recording: {e}", e = format!("{e:#}"));
        warn!("dictation {take}: {error}");
        self.error = Some(error);
        // Its day folder goes if nothing else is in it.
        if let Some((audio, _)) = &file {
          let _ = self.history.remove_recording(audio);
        }

        return self.feed(Input::RecordingFailed { take });
      }
    };

    info!("dictation {take}: recording from {:?}", recorder.device());
    // While paused it isn't in the meeting: its audio there is zeros.
    let meeting = self.meeting.as_ref().filter(|m| recorder.shared() && !m.mic_paused());
    let meeting = meeting.map(|m| InMeeting {
      dir: m.dir().to_owned(),
      from_ms: m.elapsed().as_millis() as u64,
      to_ms: None,
    });
    self.dictation = Some(Dictation {
      last: Last { take, ..Last::default() },
      target: None,
      app: None,
      own: false,
      meeting,
      created_at,
      audio: file.map(|(audio, _)| audio),
      started,
      began: (self.config.clock)(),
      stopped: None,
      warnings: recorder.warning().map(str::to_owned).into_iter().collect(),
      recorder: Some(recorder),
      prewarmed: false,
      preview: self.settings.live_preview.then(|| (Preview::default(), started + live::STEP)),
      asked: started,
      job: None,
      duration_ms: 0,
    });
    // A chunk on the meetings' own engine stops after its piece, as a background job on the
    // dictation's yields, and goes again after the dictation; so does the meeting recording's,
    // whose next waits for the dictation's end.
    let chunk = self.transcription.as_ref().and_then(|t| t.chunk.as_ref());
    if let Some((_, job)) = chunk
      && self.meeting_engine.as_ref().is_some_and(|l| l.engine.same(&job.engine))
    {
      job.engine.cancel(job.id);
    }

    if let Some((_, job)) = &self.live.chunk {
      job.engine.cancel(job.id);
    }

    self.publish();

    let target = self.output.target();
    let own = self.output.own(&target);
    debug!("dictation {take}: focus noted after {:.0?}", started.elapsed());
    if own {
      info!("dictation {take}: into {}'s own window, kept in no history", crate::INFO.name());
    }

    let d = self.dictation.as_mut().unwrap();
    (d.app, d.target, d.own) = (O::app(&target), Some(target), own);
    match self.engine() {
      Ok(loaded) => loaded.engine.prewarm(),
      Err(e) => return info!("dictation {take}: recording without a model: {e}"),
    }

    self.dictation.as_mut().unwrap().prewarmed = true;
  }

  /// The preview starts over in another model or language, with the same model too: the words
  /// and pieces are the other one's, and a job of it still running is not its own any more.
  fn restart_preview(&mut self) {
    if let Some((p, next)) = self.dictation.as_mut().and_then(|d| d.preview.as_mut()) {
      (*p, *next) = (Preview::default(), Instant::now());
    }
  }

  /// The live preview's step: the recording since its fixed pieces to the engine, while the
  /// person speaks and no step runs. A model dropped meanwhile (prepared for the Neural Engine,
  /// another chosen) is loaded again, as the dictation's job would.
  fn preview(&mut self) {
    let Some((_, next)) = self.dictation.as_mut().and_then(|d| d.preview.as_mut()) else { return };
    *next = Instant::now() + live::STEP;
    if self.engine.is_none() && self.engine().is_err() {
      return;
    }

    let language = self.route().1;
    let Some(d) = self.dictation.as_mut() else { return };
    let (Some(recorder), Some((p, _))) = (&d.recorder, &mut d.preview) else { return };
    let after = recorder.meter().since(p.from());
    let Some(Loaded { engine, .. }) = &self.engine else { return };
    self.next_job += 1;
    if let Some(pcm) = p.next(self.next_job, after) {
      d.asked = Instant::now();
      engine.preview(self.next_job, pcm, language);
    }
  }

  fn on_preview(&mut self, id: u64, result: Result<String, EngineError>) {
    let clean = self.settings.clean_text;
    let language = self.route().1;
    let Some(d) = self.dictation.as_mut() else { return };
    let Some((p, next)) = d.preview.as_mut() else { return };
    let before = p.from();
    let result = result.map(|text| match clean {
      true => cleanup::clean(&text, language.as_deref()),
      false => text,
    });

    // The tail after a fixed piece at once: its words would wait a step.
    let now = Instant::now();
    if p.done(id, result) && p.fixed_since(before) {
      *next = now;
    }

    // A slow engine rests as long as the job took: the preview keeps it busy half the time at
    // most, and the dictation's job waits less for one at the stop.
    *next = (*next).max(now + now.duration_since(d.asked));
  }

  fn stop_recording(&mut self) {
    let d = self.dictation.as_mut().unwrap();
    d.stopped = Some(Instant::now());
    if d.recorder.as_ref().is_some_and(Recorder::failed) {
      self.transcribe();
    }
  }

  /// The tail's timer: the recording ends once [tail_end] is due, else the timer is set again.
  fn on_tail(&mut self) {
    let d = self.dictation.as_ref().unwrap();
    let (Some(recorder), Some(stopped)) = (&d.recorder, d.stopped) else { return };
    let (now, pause) = (Instant::now(), recorder.meter().pause());
    if tail_end(stopped, now, pause) <= now {
      // Without the pause the cap ended it.
      let capped = if pause < TAIL_PAUSE { ", at its cap" } else { "" };
      let tail = (now - stopped).as_millis();
      info!("dictation {}: the tail ran {tail} ms after the stop{capped}", d.last.take);
      self.transcribe();
    }
  }

  fn on_mic_failure(&mut self, failure: String) {
    let d = self.dictation.as_ref().unwrap();
    let take = d.last.take;
    warn!("dictation {take}: the recording stopped: {failure}");
    match d.stopped {
      Some(_) => self.transcribe(),
      None => self.feed(Input::MicStopped { take }),
    }
  }

  /// Closes the microphone and hands the recording to the engine: with speech, its entry first.
  fn transcribe(&mut self) {
    let kept = self.kept();
    let d = self.dictation.as_mut().unwrap();
    let take = d.last.take;
    let recorder = d.recorder.take().unwrap();
    if let Some(m) = &mut d.meeting {
      m.close(self.meeting.as_ref());
    }

    let preview = d.preview.as_ref().and_then(|(p, _)| p.job());
    if let (Some(id), Some(loaded)) = (preview, &self.engine) {
      loaded.engine.cancel(id);
    }

    self.slow_start.note(take, Start::of(&recorder, false));
    let rec = match recorder.stop() {
      Ok(rec) => rec,
      Err(e) => {
        self.discard();
        let error = t!("the recording failed: {e}", e = format!("{e:#}"));
        return self.end(Outcome::Failed, Some(error));
      }
    };

    for w in rec.warnings {
      if !d.warnings.contains(&w) {
        warn!("dictation {take}: {w}");
        d.warnings.push(w);
      }
    }

    d.duration_ms = rec.clip.duration_ms();
    let Some(input) = rec.clip.engine_input() else {
      self.discard();
      return self.end(Outcome::NoSpeech, None);
    };

    let (file, own) = (d.audio.is_some(), d.own);
    if file && !rec.saved {
      // Transcribed and pasted all the same, but no entry keeps a broken file.
      warn!("dictation {take}: its recording could not be saved: no entry");
      self.discard();
    } else if file && own {
      self.discard();
    } else if file && !kept {
      info!("dictation {take}: the history is not saved any more: its recording goes");
      self.discard();
    }

    let language = self.route().1;
    let model = self.engine().map(|l| l.name.clone());
    // In memory an entry is kept for its text only: none comes without a model.
    let entry = match (file, &model) {
      _ if !kept || own => None,
      (true, _) if rec.saved => self.add_entry(model.as_deref().ok()),
      (false, Ok(model)) => self.add_entry(Some(model)),
      _ => None,
    };
    self.dictation.as_mut().unwrap().last.entry = entry;
    let model = match model {
      Ok(model) => model,
      Err(e) => return self.end(Outcome::NoModel, Some(e.to_string())),
    };

    let job = self.next_job(model, language.clone());
    job.engine.transcribe(job.id, input.pcm, language, false);
    self.dictation.as_mut().unwrap().job = Some(job);
  }

  /// The entry of the dictation: without text, busy if a model transcribes it.
  fn add_entry(&self, model: Option<&str>) -> Option<i64> {
    let d = self.dictation.as_ref().unwrap();
    let entry = Entry {
      created_at: d.created_at,
      duration_ms: d.duration_ms,
      audio_path: d.audio.clone(),
      tried_model: model.map(str::to_owned),
      busy: model.is_some(),
      ..Entry::default()
    };

    // The text still reaches the person; the recording becomes an entry on the next start.
    let ids = self.history.db.insert(&[entry]).inspect_err(|e| warn!("history: {e:#}"));
    ids.ok().map(|ids| ids[0])
  }

  fn on_transcribed(&mut self, result: Result<String, EngineError>) {
    let (outcome, text, error) = Self::outcome(self.engine.as_ref(), result);
    let d = self.dictation.as_mut().unwrap();
    let job = d.job.take().unwrap();
    let text = match self.settings.clean_text {
      true => cleanup::clean(&text, job.text_language()),
      false => text,
    };

    match (outcome, d.last.entry) {
      (Outcome::Done, Some(id)) => {
        let language = job.language.as_deref();
        log_history(self.history.db.update_text(id, &text, Some(&job.model), language));
      }
      // In memory, without a recording, nothing transcribes it again.
      (_, Some(id)) if self.history.in_memory() => {
        log_history(self.history.db.delete_entries(&[id]));
        d.last.entry = None;
      }
      // The model did not load: it tried nothing, and takes the entry by itself once it does.
      (Outcome::NoModel, Some(id)) => {
        log_history(self.history.db.mark_untried(id));
        self.untried = true;
      }
      (_, Some(id)) => log_history(self.history.db.mark_idle(id)),
      (_, None) => {}
    }

    if let Some(e) = &error {
      warn!("dictation {}: {outcome:?}: {e}", d.last.take);
    }

    (d.last.outcome, d.last.text, d.last.error) = (outcome, text, error);
    if outcome == Outcome::Done {
      self.deliver();
    }

    let take = self.dictation.as_ref().unwrap().last.take;
    self.feed(Input::Finished { take });
    self.complete();
  }

  /// As the switches say: pasted where it can be with auto-paste on, and a text not pasted copied
  /// with `copy_unpasted`, or where the history keeps none (it would be lost).
  /// With `clean_text` the text ends with a space, and goes on the sentence a paste into the same
  /// target left open less than [GOING_ON] before the recording started; the clipboard gets it so,
  /// pasted or not, the last dictation and the history get neither.
  fn deliver(&mut self) {
    let d = self.dictation.as_mut().unwrap();
    let auto_paste = self.settings.auto_paste;
    let (text, target, began) = (d.last.text.clone(), d.target.take(), d.began);
    let copy = self.settings.copy_unpasted || d.last.entry.is_none();
    let refused = self.put(&text, target, began, auto_paste, copy);

    let d = self.dictation.as_mut().unwrap();
    if let Some(why) = &refused {
      info!("dictation {}: not pasted: {why}", d.last.take);
    }

    (d.last.pasted, d.last.not_pasted) = (refused.is_none(), refused);
    if let Some(id) = d.last.entry {
      // Without auto-paste nothing was refused: the history keeps no reason.
      let why = d.last.not_pasted.as_deref().filter(|_| auto_paste);
      log_history(self.history.db.mark_pasted(id, d.last.pasted, why));
    }
  }

  /// `said` as [Controller::deliver] says, into `target`, where the person was at `began`; why
  /// not, when it was not pasted.
  fn put(
    &mut self,
    said: &str,
    target: Option<O::Target>,
    began: Instant,
    paste: bool,
    copy: bool,
  ) -> Option<String> {
    let keep = self.settings.keep_in_clipboard;
    let mut text = said.to_owned();
    if self.settings.clean_text {
      let open = |p: &Pasted<O::Target>| {
        p.open && target.as_ref().is_some_and(|target| !O::moved(&p.target, target))
      };
      if self.pasted.as_ref().is_some_and(|p| open(p) && began - p.at < GOING_ON) {
        text = cleanup::going_on(&text);
      }

      text = format!("{} ", text.trim_end());
    }

    let refused = match (&target, paste) {
      (Some(target), true) => self.output.paste(&text, target, keep).err().map(|e| e.to_string()),
      (None, true) => Some("the app in focus when the dictation started is unknown".into()),
      (_, false) => Some("auto-paste is off".into()),
    };
    let refused = refused.map(|why| match copy {
      false => why,
      true => match self.output.copy(&text) {
        Ok(()) => format!("{why}{COPIED}"),
        Err(e) => format!("{why}{NOT_COPIED}{e:#}"),
      },
    });

    // A text not pasted, or pasted as written, is none a next paste goes on from.
    let open = !cleanup::ends_sentence(said);
    let at = (self.config.clock)();
    self.pasted = match (&refused, target) {
      (None, Some(target)) if self.settings.clean_text => Some(Pasted { target, at, open }),
      _ => None,
    };

    refused
  }

  /// The insert shortcut's `input` is its press: a chord's at once, not its autorepeat; a modifier
  /// key alone's as a tap, once it is up, as with another key it is the person's own chord (⌥E).
  fn insert_pressed(&mut self, input: Input) -> bool {
    let hotkey = self.settings.insert_hotkey.as_deref().map(Hotkey::parse);
    let lone = matches!(hotkey, Some(Ok(Hotkey::Modifier(_))));
    let since = |at: Instant, down: Option<Instant>| down.map(|t| at.saturating_duration_since(t));
    match input {
      Input::KeyDown { at, repeat } => {
        let held = since(at, self.insert_down.replace(at)).is_some_and(|t| t < REPEAT_WINDOW);
        !lone && !repeat && !held
      }
      Input::KeyUp { at } => {
        let held = since(at, self.insert_down.take());
        lone && held.is_some_and(|t| t < HOLD_THRESHOLD)
      }
      _ => {
        self.insert_down = None;
        false
      }
    }
  }

  /// The last dictation's text again, where the person types now, whatever auto-paste says: they
  /// asked. Not while a dictation runs: it goes on.
  fn insert_last(&mut self) {
    if self.dictation.is_some() {
      info!("insert: a dictation runs");
      return;
    }

    let refused = match self.last_text.clone() {
      Some(text) => {
        let (target, now) = (self.output.target(), (self.config.clock)());
        self.put(&text, Some(target), now, true, self.settings.copy_unpasted)
      }
      None => Some(NOTHING.into()),
    };
    match &refused {
      Some(why) => info!("insert: not inserted: {why}"),
      None => info!("insert: the last dictation inserted"),
    }

    let press = self.inserted.as_ref().map_or(0, |i| i.press) + 1;
    self.inserted = Some(Inserted { press, refused });
  }

  /// Ends the dictation before it reached the engine.
  fn end(&mut self, outcome: Outcome, error: Option<String>) {
    let d = self.dictation.as_mut().unwrap();
    if let Some(e) = &error {
      warn!("dictation {}: {e}", d.last.take);
    }

    (d.last.outcome, d.last.error) = (outcome, error);
    let take = d.last.take;
    self.feed(Input::Finished { take });
    self.complete();
  }

  /// The person cancelled, while recording or transcribing: nothing of the dictation is kept.
  fn cancel(&mut self) {
    let d = self.dictation.as_mut().unwrap();
    d.meeting = None;
    if let Some(recorder) = d.recorder.take() {
      self.slow_start.note(d.last.take, Start::of(&recorder, true));
      let _ = recorder.stop();
    }

    if let Some(job) = d.job.take() {
      job.engine.cancel(job.id);
    }

    d.last.outcome = Outcome::Cancelled;
    self.discard();
    self.complete();
  }

  /// Nothing of the dictation is kept: its entry, if it has one, and its recording go.
  fn discard(&mut self) {
    let d = self.dictation.as_mut().unwrap();
    if let Some(audio) = &d.audio
      && let Err(e) = self.history.remove_recording(audio)
    {
      warn!("dictation {}: {e:#}", d.last.take);
    }

    if let Some(id) = d.last.entry.take() {
      log_history(self.history.db.delete_entries(&[id]));
    }
  }

  /// The dictation becomes the last one, and the retention runs.
  fn complete(&mut self) {
    let mut d = self.dictation.take().unwrap();
    d.last.took_ms = d.stopped.map(|s| s.elapsed().as_millis() as u64);
    if d.last.outcome != Outcome::NoSpeech {
      self.note_dictation(&d);
    }

    if d.prewarmed
      && let Some(loaded) = &self.engine
    {
      loaded.engine.release();
    }

    let after_stop = d.stopped.map(|s| format!(", {} ms after the stop", s.elapsed().as_millis()));
    let seconds = d.duration_ms as f64 / 1000.0;
    let (take, outcome) = (d.last.take, d.last.outcome);
    info!("dictation {take}: {outcome:?} ({seconds:.1} s{})", after_stop.unwrap_or_default());
    if !d.last.text.is_empty() {
      self.last_text = Some(d.last.text.clone());
    }

    (self.last, self.last_warnings) = (Some(d.last), d.warnings);
    self.cleanup();
  }

  // MARK: Meetings

  /// The microphone the settings pick, or the fake one.
  fn mic_source(&self) -> Source {
    Source::new(self.config.fake_mic.clone(), self.settings.microphone.clone())
  }

  /// The system's audio at once; the microphone now, or once a dictation's recorder lets it go.
  fn start_meeting(&mut self) -> Result<()> {
    ensure!(!self.closed, "the app is closing for an update");
    ensure!(self.meeting.is_none(), "a meeting is being recorded");
    let held = self.dictation.as_ref().is_some_and(|d| d.recorder.is_some());
    let mic = (!held).then(|| self.mic_source());
    let system = Source::System(self.config.fake_system.clone());
    let meeting = Meeting::start(&self.config.home, mic, system).inspect_err(|e| {
      warn!("meeting: {e:#}");
      self.error = Some(t!("could not record the meeting: {e}", e = format!("{e:#}")));
    })?;
    self.meeting = Some(meeting);
    self.live = Live::new();
    self.tick = Instant::now() + TICK;
    Ok(())
  }

  /// A dictation in the meeting keeps its microphone until its recorder closes, its span ending
  /// here. One the disk didn't take as stopped (a full one) is unfinished, as after a crash: the
  /// person finishes it once the disk has room, or deletes it.
  fn stop_meeting(&mut self) -> Result<()> {
    let Some(meeting) = self.meeting.take() else { bail!("no meeting is being recorded") };
    if let Some(m) = self.dictation.as_mut().and_then(|d| d.meeting.as_mut()) {
      m.close(Some(&meeting));
    }

    // A chunk with the engine is transcribed again after the stop, with the rest.
    if let Some((_, job)) = mem::replace(&mut self.live, Live::new()).chunk {
      job.engine.cancel(job.id);
    }

    self.live_engine = None;

    let dir = meeting.dir().to_owned();
    let stopped = meeting.stop().map(drop).inspect_err(|e| {
      warn!("meeting: {e:#}");
      self.error = Some(t!("the meeting's recording failed: {e}", e = format!("{e:#}")));
    });
    match stopped.is_err().then(|| meeting::unfinished(&dir)).flatten() {
      Some(unfinished) => self.unfinished.push(unfinished),
      None => self.stopped.push(dir),
    }

    stopped
  }

  /// A file that can't be written stops the meeting: what was written is kept. An unfinished or
  /// failed meeting whose folder was deleted by hand (the Meetings tab says to) leaves the menu.
  fn meeting_tick(&mut self) {
    self.tick = Instant::now() + TICK;
    let listed = self.unfinished.iter().map(|u| &u.dir).chain(self.failed.iter().map(|f| &f.dir));
    for dir in listed.cloned().collect::<Vec<_>>() {
      self.forget_gone(&dir);
    }

    if let Some(e) = self.meeting.as_ref().and_then(Meeting::error) {
      let _ = self.stop_meeting();
      self.error = Some(t!("the meeting's recording failed: {e}", e));
    }
  }

  /// The meeting's microphone opens once no dictation's recorder holds the device.
  fn attach_meeting_mic(&mut self) {
    let held = self.dictation.as_ref().is_some_and(|d| d.recorder.is_some());
    if held || self.meeting.as_ref().is_none_or(|m| m.mic().is_some()) {
      return;
    }

    let source = self.mic_source();
    if let Err(e) = self.meeting.as_mut().unwrap().attach_mic(source) {
      warn!("meeting: {e:#}");
      self.error = Some(t!("could not record the microphone: {e}", e = format!("{e:#}")));
    }
  }

  /// The meeting's microphone is the one the setting picks now: opened again if it is another.
  fn reopen_meeting_mic(&self) {
    if let Some(tee) = self.meeting.as_ref().and_then(Meeting::mic) {
      tee.reopen(self.mic_source());
    }
  }

  /// A dictation through a meeting's microphone into its manifest: the meeting's own while it
  /// records, else the one on disk.
  fn note_dictation(&mut self, d: &Dictation<O::Target>) {
    let Some(span) = &d.meeting else { return };
    let dictation = meeting::Dictation {
      from_ms: span.from_ms,
      to_ms: span.to_ms.unwrap_or(span.from_ms),
      at: d.created_at,
      app: d.app.clone(),
      text: d.last.text.clone(),
    };
    if let Some(m) = self.meeting.as_ref().filter(|m| m.dir() == span.dir) {
      return m.add_dictation(dictation);
    }

    // Its manifest is the transcription's while one runs.
    let saved = match self.transcription.as_mut().filter(|t| t.files.dir == span.dir) {
      Some(t) => {
        t.files.manifest.dictations.push(dictation);
        t.files.manifest.save(&span.dir)
      }
      None => Manifest::load(&span.dir).and_then(|mut m| {
        m.dictations.push(dictation);
        m.save(&span.dir)
      }),
    };
    if let Err(e) = saved {
      warn!("meeting: {e:#}");
    }
  }

  fn find_unfinished(&self, dir: &Path) -> Result<()> {
    let found = self.unfinished.iter().any(|u| u.dir == dir);
    ensure!(found, "{} is no unfinished meeting", dir.display());
    Ok(())
  }

  /// Whether a meeting's folder was deleted by hand: then its unfinished or failed entry goes.
  fn forget_gone(&mut self, dir: &Path) -> bool {
    if !gone(dir) {
      return false;
    }

    info!("meeting: {} is gone", dir.display());
    self.unfinished.retain(|u| u.dir != dir);
    self.failed.retain(|f| f.dir != dir);
    true
  }

  /// The model a meeting is transcribed with: its `own` (the one it began with, or Transcribe
  /// Again's) while on disk, else the dictation's `model`, else the first one on disk.
  fn meeting_model(&self, own: Option<&str>) -> Option<(PathBuf, Option<&'static ModelInfo>)> {
    let hub = &self.config.hub;
    for chosen in [own, self.settings.model.as_deref()].into_iter().flatten() {
      if let Ok(path) = engine::resolve(hub, chosen) {
        return Some((path, engine::lookup_in(hub, chosen).ok()));
      }
    }

    engine::downloaded(hub).into_iter().next().map(|(info, path)| (path, Some(info)))
  }

  /// The oldest stopped meeting's next chunk goes to the engine as a background job cut by the
  /// voice activity detector, one at a time: the dictation's engine when it has the meetings'
  /// model, else their own, which gets none while a dictation runs and ends with the meeting's
  /// text. A chunk without speech is done as it is, one a turn of the loop. Its "Them" is diarized
  /// last ([Controller::diarized]). Without a model, the detector or the diarizer it waits.
  fn transcribe_meetings(&mut self) {
    self.waits_for = None;
    while self.transcription.as_ref().is_none_or(|t| t.chunk.is_none()) && !self.meeting_next {
      let Some(dir) = self.stopped.first().cloned() else { return };
      let own = match &self.transcription {
        Some(t) => t.files.manifest.model.clone(),
        None => Manifest::load(&dir).ok().and_then(|m| m.model),
      };
      let Some((path, info)) = self.meeting_model(own.as_deref()) else { return };
      let Some(vad) = self.config.hub.find(engine::detector().name) else {
        self.waits_for = Some(engine::detector());
        return;
      };
      let diarizer = self.config.hub.find(engine::diarizer().name);
      if self.settings.meetings_speakers && diarizer.is_none() {
        self.waits_for = Some(engine::diarizer());
        return;
      }

      let shared = self.engine().is_ok_and(|l| l.path == path);
      if !shared && self.dictation.is_some() {
        return;
      }

      if self.transcription.is_none() {
        match Transcribing::open(&dir) {
          Ok(files) => {
            self.transcription = Some(MeetingText { files, chunk: None, diarizing: false })
          }
          Err(e) => {
            self.meeting_failed(format!("{e:#}"));
            continue;
          }
        }
      }

      let files = &mut self.transcription.as_mut().unwrap().files;
      let chunk = match files.next() {
        // One a turn of the loop: an hour of silence is 120 of them, each read and saved.
        Ok(Some(chunk)) if chunk.pcm.is_empty() => {
          self.meeting_next = true;
          files.done(&chunk, Vec::new()).map(|()| None)
        }
        Ok(Some(chunk)) => Ok(Some(chunk)),
        Ok(None) if !self.diarized(diarizer.as_deref()) => return,
        Ok(None) if self.meeting_transcribed() => continue,
        Ok(None) => return,
        Err(e) => Err(e),
      };

      let chunk = match chunk {
        Ok(Some(chunk)) => chunk,
        Ok(None) => continue,
        Err(e) => {
          self.meeting_failed(format!("{e:#}"));
          continue;
        }
      };

      if !shared && self.meeting_engine.as_ref().is_none_or(|l| l.path != path) {
        self.meeting_engine = Some(self.start_engine(path, info));
      }

      let loaded = if shared { &self.engine } else { &self.meeting_engine };
      let Loaded { name, info, engine, .. } = loaded.as_ref().unwrap();
      self.next_job += 1;
      // Its language detected: a model meant for one language knows it.
      let language = None;
      let (model, engine) = (name.clone(), engine.clone());
      let job = Job { id: self.next_job, model, info: *info, language, engine };
      job.engine.transcribe_speech(job.id, chunk.pcm.clone(), job.language.clone(), vad);
      self.transcription.as_mut().unwrap().chunk = Some((chunk, job));
      return;
    }
  }

  /// A chunk's words into its track's file; an engine's error fails the meeting.
  fn on_chunk(&mut self, result: Result<Heard, EngineError>) {
    let t = self.transcription.as_mut().unwrap();
    let (chunk, job) = t.chunk.take().unwrap();
    let model = job.info.map_or(job.model, |m| m.name.to_owned());
    (t.files.manifest.model, t.files.manifest.language) = (Some(model), job.language);
    let done = match result {
      Ok(heard) => t.files.done(&chunk, heard.words).map_err(|e| format!("{e:#}")),
      // Stopped for a dictation: the same chunk again after it.
      Err(EngineError::Cancelled) => Ok(()),
      Err(e) => Err(e.to_string()),
    };

    if let Err(e) = done {
      self.meeting_failed(e);
    }
  }

  /// The meeting recording's next chunk ([Meeting::next_chunk]) to the engine while no dictation
  /// runs, one at a time, [LIVE_STEP] apart while none is written, at once after one: by the
  /// meeting's model, cut by the voice activity detector, as a stopped meeting's, on the
  /// dictation's engine when it has that model, else on one of the recording's own. A chunk
  /// without speech is done as it is, one a turn of the loop. Without a model or the detector
  /// the stop transcribes it all.
  fn transcribe_live(&mut self) {
    let now = Instant::now();
    let Some(m) = &self.meeting else { return };
    if self.live.chunk.is_some()
      || self.live.failed
      || self.dictation.is_some()
      || now < self.live.next
    {
      return;
    }

    self.live.next = now + LIVE_STEP;
    let model = self.meeting_model(m.model().as_deref());
    let vad = self.config.hub.find(engine::detector().name);
    let (Some((path, info)), Some(vad)) = (model, vad) else {
      self.live.parts = None;
      return;
    };

    self.live.parts.get_or_insert_default();
    let chunk = match m.next_chunk() {
      Ok((chunk, speech)) => {
        self.live.speech = speech;
        chunk
      }
      Err(e) => return self.live_failed(format!("{e:#}")),
    };
    let Some(chunk) = chunk else { return };

    if chunk.pcm.is_empty() {
      self.meeting_next = true;
      self.live.next = now;
      return self.live_heard(&chunk, Vec::new(), None);
    }

    let shared = self.engine().is_ok_and(|l| l.path == path);
    if !shared && self.live_engine.as_ref().is_none_or(|l| l.path != path) {
      self.live_engine = Some(self.start_engine(path, info));
    }

    let loaded = if shared { &self.engine } else { &self.live_engine };
    let Loaded { name, info, engine, .. } = loaded.as_ref().unwrap();
    self.next_job += 1;
    let (model, engine) = (name.clone(), engine.clone());
    let job = Job { id: self.next_job, model, info: *info, language: None, engine };
    job.engine.transcribe_speech(job.id, chunk.pcm.clone(), None, vad);
    self.live.chunk = Some((chunk, job));
  }

  /// The meeting recording's chunk heard: its words in; one stopped for a dictation goes again
  /// after it.
  fn on_live_chunk(&mut self, result: Result<Heard, EngineError>) {
    let (chunk, job) = self.live.chunk.take().unwrap();
    self.live.next = Instant::now();
    match result {
      Ok(heard) => {
        let model = job.info.map_or(job.model, |m| m.name.to_owned());
        self.live_heard(&chunk, heard.words, Some(model));
      }
      Err(EngineError::Cancelled) => {}
      Err(e) => self.live_failed(e.to_string()),
    }
  }

  /// A chunk of the meeting recording done with its `words`, in `model`: the parts again.
  fn live_heard(&mut self, chunk: &Chunk, words: Vec<Word>, model: Option<String>) {
    let m = self.meeting.as_mut().unwrap();
    match m.chunk_done(chunk, words, model) {
      Ok(()) => self.live.parts = Some(Arc::new(m.parts())),
      Err(e) => self.live_failed(format!("{e:#}")),
    }
  }

  /// The meeting recording's text stops: what it has stays, the stop transcribes the rest.
  fn live_failed(&mut self, error: String) {
    warn!("meeting: no more text while it records: {error}");
    self.live.failed = true;
  }

  /// The meeting's "Them" is told apart by voice as [Settings::meetings_speakers] asks: its turns
  /// are on disk, or it needs none (no words); else the diarizer's `model` runs over it on a thread
  /// of its own, which a dictation needn't wait for.
  fn diarized(&mut self, model: Option<&Path>) -> bool {
    let t = self.transcription.as_mut().unwrap();
    let model = model.filter(|_| self.settings.meetings_speakers && t.files.needs_turns());
    let Some(path) = model.map(Path::to_owned) else { return true };

    if !mem::replace(&mut t.diarizing, true) {
      let (dir, loader, tx) = (t.files.dir.clone(), self.config.loader.clone(), self.tx.clone());
      let diarize = move || {
        let result = engine::guarded(|| meeting::diarize(&dir, &*loader, &path));
        let _ = tx.send(Msg::Diarized(dir, result));
      };
      thread::Builder::new().name("diarize".into()).spawn(diarize).expect("spawn the diarizer");
    }

    false
  }

  /// Both tracks are transcribed: the meeting is done, unless a dictation in it has yet to go
  /// into its manifest.
  fn meeting_transcribed(&mut self) -> bool {
    let dir = &self.transcription.as_ref().unwrap().files.dir;
    if self.dictation.as_ref().and_then(|d| d.meeting.as_ref()).is_some_and(|m| m.dir == *dir) {
      return false;
    }

    let mut t = self.transcription.take().unwrap();
    let s = &self.settings;
    let options = Options {
      echo: s.meetings_echo,
      dictations: s.meetings_dictations,
      speakers: s.meetings_speakers,
    };
    match t.files.finish(options) {
      Ok(path) => self.last_meeting = Some(path),
      Err(e) => {
        self.meeting_failed(format!("{e:#}"));
        return true;
      }
    }

    info!("meeting: {} transcribed", t.files.dir.display());
    self.stopped.remove(0);
    self.meeting_engine = None;
    true
  }

  /// The meeting being transcribed failed: it waits for Try Again or Delete. One whose folder was
  /// deleted by hand meanwhile is no more.
  fn meeting_failed(&mut self, error: String) {
    let dir = self.stopped.remove(0);
    self.transcription = None;
    self.meeting_engine = None;
    if gone(&dir) {
      info!("meeting: {} is gone: {error}", dir.display());
      return;
    }

    warn!("meeting: {} failed: {error}", dir.display());
    self.failed.push(meeting::fail(&dir, &error));
  }

  // MARK: History

  fn is_busy(&self, id: i64) -> bool {
    let current = self.dictation.as_ref().is_some_and(|d| d.last.entry == Some(id));
    current || self.retranscribing.iter().any(|r| r.entry == id)
  }

  /// `entry`'s recording through the engine again, behind dictations: of `model` (wavo's name,
  /// or a file's path) when one is picked, else of the dictations' model. One without text whose
  /// recording has no speech (or is gone) is deleted: there is nothing to keep.
  fn retranscribe(&mut self, entry: Entry, model: Option<&str>, auto: bool) -> Result<()> {
    let id = entry.id;
    if entry.busy || self.is_busy(id) {
      bail!("entry {id} is being transcribed");
    }

    let clip = match self.history.audio_file(&entry) {
      Some(wav) => audio::read_wav(&wav).map(Clip::analyze),
      None => Err(anyhow!("the recording of entry {id} is gone")),
    };

    let Some(input) = clip.as_ref().ok().and_then(Clip::engine_input) else {
      let why = clip.map_or_else(|e| format!("{e:#}"), |_| "no speech in its recording".into());
      if !entry.text.is_empty() {
        bail!("entry {id}: {why}; it stays as it is");
      }

      info!("entry {id}: {why}; it goes");
      return self.delete(&[id]);
    };

    // The language as a dictation's: one the model can't be told, it goes by the speech.
    let language = self.route().1;
    let loaded = self.again_engine(model)?;
    let (model, info, engine) = (loaded.name.clone(), loaded.info, loaded.engine.clone());
    // Marked tried before it runs: a crash or a failure is not tried again by the same model.
    self.history.db.mark_busy(id, &model)?;
    info!("entry {id}: transcribing {:.1} s again with {model}", input.seconds());
    self.next_job += 1;
    let job = Job { id: self.next_job, model, info, language: language.clone(), engine };
    job.engine.transcribe(job.id, input.pcm, language, true);
    self.retranscribing.push(Retranscription { job, entry: id, auto });
    Ok(())
  }

  /// The engine to transcribe an entry again with: the dictations' for their model, or with none
  /// picked; else one of `model`'s own, kept while it has entries to transcribe, as the one
  /// picked before it is.
  fn again_engine(&mut self, model: Option<&str>) -> Result<&Loaded> {
    let Some(choice) = model else { return Ok(self.engine()?) };
    let Ok(path) = engine::resolve(&self.config.hub, choice) else {
      bail!("{} is not on disk", shown(choice));
    };

    if self.check_model().is_ok_and(|(dictations, _)| dictations == path) {
      return Ok(self.engine()?);
    }

    if self.again_engine.as_ref().is_none_or(|l| l.path != path) {
      let info = engine::lookup_in(&self.config.hub, choice).ok();
      self.again_engine = Some(self.start_engine(path, info));
    }

    Ok(self.again_engine.as_ref().unwrap())
  }

  /// One entry without text at a time, when no dictation runs, by a model that has not tried it;
  /// while the model does not load they wait, for the next dictation that loads it.
  fn transcribe_untried(&mut self) {
    while self.untried
      && self.dictation.is_none()
      && self.retranscribing.is_empty()
      && self.no_model().is_none()
    {
      let Some(model) = self.model_path.as_deref().map(file_stem) else { return };
      let entry = self.history.db.get_untried(&model).inspect_err(|e| warn!("history: {e:#}"));
      let Some(entry) = entry.ok().flatten() else {
        self.untried = false;
        return;
      };

      let id = entry.id;
      if let Err(e) = self.retranscribe(entry, None, true) {
        warn!("entry {id}: {e:#}");
        self.untried = false;
      }
    }
  }

  fn on_retranscribed(&mut self, r: Retranscription, result: Result<String, EngineError>) {
    // The model that ran it: a model picked, or the dictations'.
    let picked = self.again_engine.as_ref().filter(|l| l.engine.same(&r.job.engine));
    let (outcome, text, error) = Self::outcome(picked.or(self.engine.as_ref()), result);
    // A model picked goes with its last entry: its thread drops it once done.
    let picked = self.again_engine.as_ref().map(|l| &l.engine);
    if picked.is_some_and(|e| !self.retranscribing.iter().any(|x| x.job.engine.same(e))) {
      self.again_engine = None;
    }

    info!("entry {}: transcribed again: {outcome:?}", r.entry);
    match outcome {
      Outcome::Done => {
        // The text it had first, for a restore while the app runs.
        if let Ok(Some(e)) = self.history.db.get_entry(r.entry)
          && !e.text.is_empty()
        {
          let original = Original { text: e.text, model: e.model, language: e.language };
          self.originals.entry(r.entry).or_insert(original);
        }

        let language = r.job.language.as_deref();
        let update = self.history.db.update_text(r.entry, &text, Some(&r.job.model), language);
        log_history(update);
      }
      // Tried again by itself once the model loads (see transcribe_untried).
      Outcome::NoModel if r.auto => log_history(self.history.db.mark_untried(r.entry)),
      _ => log_history(self.history.db.mark_idle(r.entry)),
    }

    if r.auto {
      self.cleanup();
    } else if outcome != Outcome::Done {
      let why = match (outcome, error) {
        (Outcome::NoText, None) => t!("nothing recognized").to_string(),
        (Outcome::NoText, Some(note)) => t!("nothing recognized: {note}", note),
        (_, error) => error.unwrap_or_default(),
      };

      let entry = r.entry;
      self.error = Some(t!("entry {entry} could not be transcribed again: {why}", entry, why));
    }
  }

  /// Deletes entries `ids` with their recordings; the last dictation's text goes with its own.
  fn delete(&mut self, ids: &[i64]) -> Result<()> {
    if let Some(id) = ids.iter().find(|&&id| self.is_busy(id)) {
      bail!("entry {id} is being transcribed");
    }

    let found = self.history.delete(ids)?;
    if found.is_empty() {
      bail!("no history entry {ids:?}");
    }

    info!("entries {found:?}: deleted with their recordings");
    for id in &found {
      self.originals.remove(id);
    }

    if self.last.as_ref().is_some_and(|l| l.entry.is_some_and(|id| found.contains(&id))) {
      self.last = None;
    }

    Ok(())
  }

  /// The retention spares entries without text while no model can transcribe them, or while they
  /// are being transcribed by themselves.
  fn cleanup(&mut self) {
    // Also those waiting for the model found (a start, an unload in the middle of them).
    let model = self.model_path.as_deref().map(file_stem);
    let waiting = model.is_some_and(|m| self.history.db.get_untried(&m).ok().flatten().is_some());
    let spare = self.no_model().is_some() || self.untried || waiting;
    match self.history.cleanup(self.settings.history_retention, now_ms(), spare) {
      Ok(0) => {}
      Ok(n) => info!("history: {n} old entries removed"),
      Err(e) => warn!("history cleanup: {e:#}"),
    }
  }

  /// The history where the settings keep it, once no dictation runs.
  fn switch_history(&mut self) {
    if self.dictation.is_some() {
      return;
    }

    let retention = self.settings.history_retention;
    if retention.in_memory() != self.history.in_memory() && self.switch_failed != Some(retention) {
      match History::open_as(&self.config.home, retention.in_memory()) {
        Ok(history) => self.use_history(history),
        Err(e) => {
          warn!("history: {e:#}");
          self.error = Some(t!("could not open the history: {e}", e = format!("{e:#}")));
          // Not tried again until the next change.
          self.switch_failed = Some(retention);
        }
      }
    }
  }

  /// The saved history goes, as the person asked ([Request::DeleteSaved]), once no dictation nor a
  /// transcription again runs, so that none adds or fills an entry in it meanwhile, nor an export
  /// or an import of it. In use, what this run knows of its entries goes with them.
  fn delete_saved_history(&mut self) {
    if !self.delete_saved || self.dictation.is_some() || !self.retranscribing.is_empty() {
      return;
    }

    match History::delete_saved(&self.config.home) {
      // Once the export or the import ends: the session hears of it (Request::Transferred).
      Ok(None) => return debug!("history: the saved history waits for its export or import"),
      Ok(Some(n)) => info!("history: the saved history deleted, {n} entries"),
      Err(e) => {
        warn!("history: delete the saved history: {e:#}");
        self.error = Some(t!("could not delete the saved history: {e}", e = format!("{e:#}")));
      }
    }

    self.delete_saved = false;
    self.saved_deletes += 1;
    if !self.history.in_memory() {
      self.originals.clear();
      self.untried = false;
      if self.last.as_ref().is_some_and(|l| l.entry.is_some()) {
        self.last = None;
      }
    }
  }

  /// A dictation is kept: not while the history in use is saved though the settings say it isn't
  /// (the switch waits for the dictation, or failed).
  fn kept(&self) -> bool {
    self.history.in_memory() || !self.settings.history_retention.in_memory()
  }

  /// `history` in place of the one in use: transcriptions again stop, to be taken up by
  /// themselves, and a switch to the saved one drops the one in memory.
  fn use_history(&mut self, history: History) {
    for r in mem::take(&mut self.retranscribing) {
      r.job.engine.cancel(r.job.id);
      log_history(self.history.db.mark_untried(r.entry));
    }

    let old = mem::replace(&mut self.history, history);
    if old.in_memory() {
      log_history(old.db.delete_all().map(drop));
    }

    // Its ids are the other history's.
    self.originals.clear();
    if let Some(last) = &mut self.last {
      last.entry = None;
    }

    let kept = if self.history.in_memory() { "in memory until Wavo quits" } else { "on disk" };
    info!("history: kept {kept}");
    // What a crash left while it was in memory, unless an import works on it now.
    if !self.history.in_memory() {
      let recovered =
        history::without_transfer(&self.config.home, || self.history.recover(now_ms()));
      match recovered {
        Some(result) => log_history(result),
        None => info!("history: recovered on the next start: an import runs"),
      }
    }

    self.switch_failed = None;
    self.untried = true;
    self.cleanup();
  }

  fn status(&self) -> Status {
    let d = self.dictation.as_ref();
    let mut warnings: Vec<String> =
      self.settings_warning.iter().chain(&self.model_fallback).cloned().collect();
    warnings.extend(d.map_or(&self.last_warnings, |d| &d.warnings).iter().cloned());
    warnings.extend(self.slow_start.warning());
    if self.delete_saved {
      warnings.push(DELETE_WAITS.to_string());
    }

    if let Some(r) = self.switch_failed {
      warnings.push(if r.in_memory() { NOT_IN_MEMORY } else { NOT_SAVED }.to_string());
    }

    let engine = self.engine.as_ref().map_or_else(EngineStatus::default, |l| {
      let s = l.engine.status();
      let model = Some(l.name.clone());
      let (phase, device, software_gpu, progress) = (s.phase, s.device, s.software_gpu, s.progress);
      EngineStatus { model, phase, device, software_gpu, progress }
    });

    Status {
      state: match self.machine.state {
        State::Idle => Phase::Idle,
        State::Recording { .. } => Phase::Recording,
        State::Transcribing { .. } => Phase::Transcribing,
      },
      recording: d.and_then(|d| {
        let device = d.recorder.as_ref()?.device().to_owned();
        Some(RecordingStatus { device, seconds: d.started.elapsed().as_secs_f64() })
      }),
      engine,
      last: self.last.clone(),
      last_text: self.last_text.clone(),
      inserted: self.inserted.clone(),
      current: d.and_then(|d| d.last.entry),
      language: d.filter(|_| self.settings.follows_keyboard()).and_then(|d| match &d.job {
        Some(job) => job.language.clone(),
        None => self.keyboard.clone(),
      }),
      preview: d.and_then(|d| d.preview.as_ref()).map(|(p, _)| p.text.clone()),
      retranscribing: self.retranscribing.iter().map(|r| r.entry).collect(),
      restorable: self.originals.keys().copied().collect(),
      error: self.error.clone(),
      warnings,
      no_model: self.no_model(),
      in_memory: self.history.in_memory(),
      meeting: self.meeting.as_ref().map(|m| MeetingStatus {
        began: m.began(),
        dir: m.dir().to_owned(),
        mic: m.mic().map(|t| t.opened().device).unwrap_or_default(),
        system: m.system().opened().device,
        mic_paused: m.mic_paused(),
        warnings: m.warnings(),
        live: self.live.parts.clone(),
        hearing: self.live.speech && self.live.parts.is_some() && !self.live.failed,
      }),
      meetings: Meetings {
        unfinished: self.unfinished.clone(),
        transcribing: self.transcription.as_ref().map(|t| (t.files.dir.clone(), t.files.percent())),
        waits_for: self.waits_for,
        failed: self.failed.clone(),
        last: self.last_meeting.clone(),
      },
    }
  }
}

/// Not there for sure: deleted, not unreadable for a moment.
fn gone(path: &Path) -> bool {
  matches!(path.try_exists(), Ok(false))
}

fn log_history(result: Result<()>) {
  if let Err(e) = result {
    warn!("history: {e:#}");
  }
}

/// A model file's name without extension, as entries keep it: `gigaam-v3-e2e-rnnt-Q8_0`.
fn file_stem(path: &Path) -> String {
  path.file_stem().map_or_else(|| path.display().to_string(), |s| s.to_string_lossy().into())
}

/// What a model choice (wavo's name, a custom model's included, or a file's path) is called, also
/// once its file is gone: wavo's short name (`parakeet-v3`), as Models shows it, also for its
/// file's name as History keeps it (`gigaam-v3-e2e-rnnt-Q8_0`), else the file's name without
/// `.gguf`, a custom model's too (`GigaAM-Tuned-Q8_0`).
pub fn label(choice: &str) -> String {
  if let Ok(info) = engine::lookup(choice) {
    return info.name.into();
  }

  let file = Path::new(choice).file_name().and_then(|f| f.to_str()).unwrap_or(choice);
  let file = file.strip_suffix(".gguf").unwrap_or(file);
  let wavo = hub::MODELS.iter().find(|m| m.file().strip_suffix(".gguf") == Some(file));
  wavo.map_or_else(|| file.to_owned(), |m| m.name.to_owned())
}

/// A model choice's name to read, as the window and the menu say it: [pretty] where wavo knows
/// it (`Parakeet v3`), else its [label].
pub fn shown(choice: &str) -> String {
  engine::lookup(&label(choice)).map_or_else(|_| label(choice), pretty)
}

/// The model an engine loaded, to read: by wavo's `info`, else its file's `name`.
fn loaded_label(info: Option<&ModelInfo>, name: &str) -> String {
  info.map_or_else(|| name.to_owned(), pretty)
}

/// `Parakeet v2 understands English only`, for a model meant for one language.
fn understands_only(info: &ModelInfo) -> Option<String> {
  let [code] = info.langs else { return None };
  let model = pretty(info);
  Some(t!("{model} understands {lang} only", model, lang = language_name(code)))
}

#[cfg(test)]
mod tests {
  use std::process::{Command, Stdio};
  use std::sync::Mutex;

  use super::*;
  use crate::audio::{SAMPLE_RATE, read_wav};
  use crate::history::{DB_FILE, RECORDINGS_DIR, Transferring};
  use crate::meeting::Side;
  use crate::menu;
  use crate::testing::{
    FakeModels, TempDir, bursts, download, entry_ids, poll, sounds, tone, wav_count, write_wav,
  };
  use crate::window::Pick;

  // MARK: Machine

  struct Drive {
    m: Machine,
    t0: Instant,
  }

  impl Drive {
    fn new(activation: Activation) -> Self {
      Self { m: Machine::new(activation), t0: Instant::now() }
    }

    fn down(&mut self, ms: u64) -> Option<Effect> {
      let at = self.t0 + Duration::from_millis(ms);
      self.m.handle(Input::KeyDown { at, repeat: false })
    }

    fn repeat(&mut self, ms: u64) -> Option<Effect> {
      let at = self.t0 + Duration::from_millis(ms);
      self.m.handle(Input::KeyDown { at, repeat: true })
    }

    fn up(&mut self, ms: u64) -> Option<Effect> {
      self.m.handle(Input::KeyUp { at: self.t0 + Duration::from_millis(ms) })
    }

    fn latched(&self) -> bool {
      matches!(self.m.state, State::Recording { hold: Hold::Latched, .. })
    }

    fn finish(&mut self, take: Take) {
      assert_eq!(self.m.handle(Input::Finished { take }), None);
      assert_eq!(self.m.state, State::Idle);
    }
  }

  use Effect::{
    AbortRecording, CancelRecording, CancelTranscription, StartRecording, StopRecording,
  };

  #[test]
  fn hold_or_toggle_holds_or_latches_on_a_tap() {
    let mut d = Drive::new(Activation::HoldOrToggle);
    assert_eq!(d.down(0), Some(StartRecording(1)));
    assert_eq!(d.up(300), Some(StopRecording(1)), "a hold of the threshold");
    d.finish(1);
    assert_eq!(d.down(1_000), Some(StartRecording(2)));
    assert_eq!(d.up(1_299), None, "a tap latches");
    assert!(d.latched());
    assert_eq!(d.down(4_000), Some(StopRecording(2)), "the next press stops");
    assert_eq!(d.up(6_000), None);
  }

  #[test]
  fn push_to_talk_and_toggle() {
    let mut d = Drive::new(Activation::PushToTalk);
    assert_eq!(d.down(0), Some(StartRecording(1)));
    assert_eq!(d.up(40), Some(StopRecording(1)), "however short");

    let mut d = Drive::new(Activation::Toggle);
    assert_eq!(d.down(0), Some(StartRecording(1)));
    assert_eq!(d.up(2_000), None, "a long hold changes nothing");
    assert_eq!(d.down(5_000), Some(StopRecording(1)));
    assert_eq!(d.down(5_100), None, "transcribing ignores the hotkey");
  }

  /// Whatever the activation, a toggle starts and the next one stops; the hotkey stops it too.
  #[test]
  fn a_toggle_latches_in_every_activation() {
    for activation in [Activation::HoldOrToggle, Activation::PushToTalk, Activation::Toggle] {
      let mut d = Drive::new(activation);
      assert_eq!(d.m.handle(Input::Toggle), Some(StartRecording(1)), "{activation:?}");
      assert!(d.latched());
      assert_eq!(d.m.handle(Input::Toggle), Some(StopRecording(1)));
      assert_eq!(d.m.handle(Input::Toggle), None, "transcribing ignores it");
    }

    let mut d = Drive::new(Activation::HoldOrToggle);
    d.m.handle(Input::Toggle);
    assert_eq!(d.down(1_000), Some(StopRecording(1)));
  }

  #[test]
  fn autorepeat_flagged_or_not_is_ignored() {
    let mut d = Drive::new(Activation::Toggle);
    d.down(0);
    assert_eq!(d.repeat(600), None);
    for ms in (700..4_000).step_by(33) {
      assert_eq!(d.down(ms), None, "unflagged repeat at {ms} ms");
    }

    assert!(d.latched());
    d.up(4_000);
    assert_eq!(d.down(4_200), Some(StopRecording(1)), "a press after a release counts");

    // A release that never came costs at most the window.
    let mut d = Drive::new(Activation::Toggle);
    d.down(0);
    assert_eq!(d.down(1_000), None);
    let later = REPEAT_WINDOW.as_millis() as u64 + 1_000;
    assert_eq!(d.down(later), Some(StopRecording(1)));
  }

  #[test]
  fn escape_cancels_a_recording_or_its_transcription_and_late_news_is_ignored() {
    let mut d = Drive::new(Activation::HoldOrToggle);
    assert_eq!(d.m.handle(Input::Escape), None);
    d.down(0);
    assert_eq!(d.m.handle(Input::Escape), Some(CancelRecording(1)));
    assert_eq!(d.up(500), None, "the release after a cancel");
    d.down(1_000);
    d.up(2_000);
    assert_eq!(d.m.handle(Input::Escape), Some(CancelTranscription(2)));
    d.down(3_000);
    for late in [Input::Finished { take: 2 }, Input::MicStopped { take: 2 }] {
      assert_eq!(d.m.handle(late), None);
    }

    assert_eq!(d.m.handle(Input::MicStopped { take: 3 }), Some(StopRecording(3)));
  }

  #[test]
  fn a_press_that_was_a_chord_drops_the_recording_it_started() {
    let mut d = Drive::new(Activation::HoldOrToggle);
    d.down(0);
    assert_eq!(d.m.handle(Input::KeyAborted), Some(AbortRecording(1)));
    assert_eq!(d.up(80), None);

    // A press that stopped a latched recording: what it stopped stays stopped.
    let mut d = Drive::new(Activation::Toggle);
    d.down(0);
    d.up(100);
    assert_eq!(d.m.handle(Input::KeyAborted), None, "after the release the press is over");
    assert_eq!(d.down(3_000), Some(StopRecording(1)));
    assert_eq!(d.m.handle(Input::KeyAborted), None);
  }

  // MARK: Session

  /// nimbo's refusal without Accessibility.
  const NO_ACCESS: &str = "no Accessibility access: ⌘V can't be sent";

  /// Where a dictation's text went.
  #[derive(Debug, PartialEq)]
  enum Went {
    Pasted,
    Clipboard,
    HistoryOnly,
  }
  use Went::*;

  #[derive(Clone, Default)]
  struct FakeOutput(Arc<Mutex<FakeLog>>);

  #[derive(Default)]
  struct FakeLog {
    /// Targets taken so far; a target is its number.
    targets: u32,
    /// `(text, target, keep_in_clipboard)` of each paste.
    pasted: Vec<(String, u32, bool)>,
    copied: Vec<String>,
    refuse: Option<NotPasted>,
    /// A Mac account that isn't an administrator, without Accessibility.
    no_paste: bool,
    /// Dictations stay in the first target.
    keep_target: bool,
    /// The targets are the app's own window.
    own: bool,
  }

  impl FakeOutput {
    fn log(&self) -> std::sync::MutexGuard<'_, FakeLog> {
      self.0.lock().unwrap()
    }

    /// Where the last dictation's "hello there" went, with the space a clean text ends with;
    /// forgets it for the next one.
    fn went(&self) -> Went {
      let mut log = self.log();
      let (pasted, copied) = (mem::take(&mut log.pasted), mem::take(&mut log.copied));
      let text = "hello there ";
      match (&pasted[..], &copied[..]) {
        ([], []) => HistoryOnly,
        ([], [t]) if t == text => Clipboard,
        ([(t, at, false)], []) if t == text && *at == log.targets => Pasted,
        _ => panic!("pasted {pasted:?}, copied {copied:?}"),
      }
    }
  }

  impl TextOutput for FakeOutput {
    type Target = u32;

    fn app(target: &u32) -> Option<String> {
      Some(format!("app {target}"))
    }

    fn own(&self, _: &u32) -> bool {
      self.log().own
    }

    fn target(&mut self) -> u32 {
      let mut log = self.log();
      if !log.keep_target || log.targets == 0 {
        log.targets += 1;
      }

      log.targets
    }

    fn moved(from: &u32, to: &u32) -> bool {
      from != to
    }

    fn paste(&mut self, text: &str, target: &u32, keep: bool) -> Result<(), NotPasted> {
      let mut log = self.log();
      // As nimbo's paste without Accessibility: refused before the clipboard is touched.
      if log.no_paste {
        return Err(NotPasted::Failed(NO_ACCESS.into()));
      }

      if let Some(refused) = log.refuse.clone() {
        return Err(refused);
      }

      log.pasted.push((text.to_owned(), *target, keep));
      Ok(())
    }

    fn copy(&mut self, text: &str) -> Result<()> {
      self.log().copied.push(text.to_owned());
      Ok(())
    }

    fn can_paste(&self) -> bool {
      !self.log().no_paste
    }

    fn pastes(&self) -> bool {
      !self.log().no_paste
    }
  }

  /// A session in a temp home recording `mic`, with `models` of wavo's, its voice activity detector
  /// and its diarizer in its Hugging Face cache.
  struct InProcess {
    home: TempDir,
    hub: Hub,
    models: FakeModels,
    output: FakeOutput,
    /// How far the session's clock runs ahead.
    ahead: Arc<Mutex<Duration>>,
    handle: Handle,
    first: Update,
    updates: Receiver<Update>,
    _session: Session,
  }

  impl InProcess {
    fn start(
      name: &str,
      settings: &Settings,
      mic: Option<&[f32]>,
      text: &str,
      models: &[&str],
    ) -> Self {
      Self::start_in(TempDir::new(name), settings, mic, FakeModels::new(text), models)
    }

    /// A session in `home`, as another start of the app; the system's audio is its `system.wav`.
    fn start_in(
      home: TempDir,
      settings: &Settings,
      mic: Option<&[f32]>,
      fake: FakeModels,
      models: &[&str],
    ) -> Self {
      let hub = Hub::at(home.path().join("hub"));
      for name in models.iter().chain(&[engine::detector().name, engine::diarizer().name]) {
        download(&hub, name);
      }

      settings.save(&home.path().join(settings::FILE)).unwrap();
      let mic_path = home.path().join("mic.wav");
      if let Some(pcm) = mic {
        write_wav(&mic_path, pcm);
      }

      let models = fake;
      let ahead = Arc::new(Mutex::new(Duration::ZERO));
      let by = ahead.clone();
      let config = Config {
        home: home.path().to_owned(),
        hub: hub.clone(),
        loader: Arc::new(models.clone()),
        fake_mic: Some(mic_path),
        fake_system: Some(home.path().join("system.wav")),
        clock: Arc::new(move || Instant::now() + *by.lock().unwrap()),
      };

      let output = FakeOutput::default();
      let (tx, updates) = unbounded();
      let observer = Box::new(move |update| _ = tx.send(update));
      let session = Session::start(config, output.clone(), observer).unwrap();
      let mut first = updates.recv_timeout(Duration::from_secs(10)).expect("the first update");
      let handle = session.handle();
      // The fixed settings aren't in the file: the session takes them as the test has them.
      if first.settings != *settings {
        let wanted = settings.clone();
        handle.edit_settings(move |s| *s = wanted);
        while first.settings != *settings {
          first = updates.recv_timeout(Duration::from_secs(10)).expect("the test's settings");
        }
      }

      Self { home, hub, models, output, ahead, handle, first, updates, _session: session }
    }

    fn update_where(&self, what: &str, matches: impl Fn(&Update) -> bool) -> Update {
      loop {
        let update = self.updates.recv_timeout(Duration::from_secs(10));
        let update = update.unwrap_or_else(|_| panic!("no update: {what}"));
        if matches(&update) {
          return update;
        }
      }
    }

    /// Sets auto-paste and copying when not pasted; an edit that changes nothing sends no update.
    fn switch(&self, paste: bool, copy: bool) {
      let now = |u: &Update| (u.settings.auto_paste, u.settings.copy_unpasted) == (paste, copy);
      self.handle.edit_settings(move |s| (s.auto_paste, s.copy_unpasted) = (paste, copy));
      self.update_where("the switches", now);
    }

    fn press(&self) {
      self.handle.input(Input::KeyDown { at: Instant::now(), repeat: false });
      self.handle.input(Input::KeyUp { at: Instant::now() });
    }

    /// Starts a recording and waits until its audio arrives.
    fn record(&self, level: f32) {
      self.press();
      let recording = self.update_where("recording", |u| u.status.state == Phase::Recording);
      let meter = recording.meter.unwrap();
      poll("the level", Duration::from_secs(10), || (meter.level() > level).then_some(()));
    }

    fn finished(&self, take: Take) -> Status {
      let done = |u: &Update| u.status.last.as_ref().is_some_and(|l| l.take == take);
      self
        .update_where("the end of the dictation", |u| u.status.state == Phase::Idle && done(u))
        .status
    }

    /// Records the tone for a moment as dictation `take`.
    fn dictate(&self, take: Take) -> Last {
      self.record(0.3);
      thread::sleep(Duration::from_millis(300));
      self.press();
      self.finished(take).last.unwrap()
    }

    fn history(&self) -> History {
      History::open(self.home.path()).unwrap()
    }

    fn entry(&self, id: i64) -> Option<Entry> {
      self.history().db.get_entry(id).unwrap()
    }

    fn recordings(&self) -> usize {
      wav_count(&self.home.path().join(RECORDINGS_DIR))
    }

    /// Each paste's text so far.
    fn pasted(&self) -> Vec<String> {
      self.output.log().pasted.iter().map(|p| p.0.clone()).collect()
    }

    /// The history entry of `last`, which keeps its recording.
    fn kept(&self, last: &Last) -> Entry {
      let entry = self.entry(last.entry.expect("an entry")).unwrap();
      assert!(self.history().audio_file(&entry).is_some(), "the recording is kept");
      entry
    }

    /// Entry `id` transcribed again with `model`, else the dictations'.
    fn retranscribed(&self, id: i64, model: Option<&str>) -> Entry {
      self.handle.request(Request::Retranscribe(id, model.map(str::to_owned))).unwrap();
      poll("transcribed again", Duration::from_secs(10), || self.entry(id).filter(|e| !e.busy))
    }

    /// An entry with `text` and a recording of `pcm` (16 kHz), `age_ms` old.
    fn add_entry(&self, age_ms: i64, text: &str, pcm: &[f32]) -> i64 {
      let history = self.history();
      let created_at = now_ms() - age_ms;
      let (name, path) = history.recordings.as_ref().unwrap().new_file(created_at);
      write_wav(&path, pcm);
      let duration_ms = pcm.len() as i64 * 1000 / i64::from(SAMPLE_RATE);
      let text = text.to_owned();
      let entry =
        Entry { created_at, duration_ms, audio_path: Some(name), text, ..Entry::default() };
      history.db.insert(&[entry]).unwrap()[0]
    }
  }

  fn loud(seconds: f64) -> Vec<f32> {
    tone(seconds, 0.5)
  }

  /// A session that hears speech for 10 s and transcribes it as "hello there".
  fn hello(name: &str) -> InProcess {
    InProcess::start(name, &Settings::default(), Some(&loud(10.0)), "hello there", &["parakeet-v3"])
  }

  /// Taken for speech by the VAD; dictations of it are transcribed, kept and delivered where they
  /// started, as the switches say: pasted when on and possible, and copied when not pasted with
  /// the copy switch on, else only in the history.
  #[test]
  fn dictations_are_transcribed_kept_and_delivered() {
    let s = hello("session-done");
    // (auto-paste, copy when not pasted, can paste): where the text went. Each row flips a switch.
    let cases = [
      (true, true, true, Pasted),
      (false, true, true, Clipboard),
      (false, false, true, HistoryOnly),
      (true, false, true, Pasted),
      (true, true, false, Clipboard),
      (true, false, false, HistoryOnly),
      (false, true, false, Clipboard),
      (false, false, false, HistoryOnly),
    ];
    for (i, (paste, copy, can_paste, went)) in cases.into_iter().enumerate() {
      let take = i as Take + 1;
      s.switch(paste, copy);
      s.output.log().no_paste = !can_paste;

      let last = s.dictate(take);
      let entry = s.kept(&last);
      assert_eq!((last.outcome, last.text.as_str()), (Outcome::Done, "hello there"), "{take}");
      assert_eq!((entry.text.as_str(), entry.busy), ("hello there", false), "{take}");
      assert_eq!(entry.model.as_deref(), Some("parakeet-tdt-0.6b-v3-Q8_0"));
      assert_eq!(s.output.went(), went, "{take}");

      let pasted = went == Pasted;
      assert_eq!((last.pasted, entry.pasted, last.not_pasted.is_some()), (pasted, pasted, !pasted));
      assert_eq!(entry.not_pasted.is_some(), paste && !pasted, "{take}: a refused paste");
    }
  }

  /// A dictation into the app's own window (Permissions' field, a search) is pasted there as any,
  /// and kept nowhere: no entry, no recording, in the history saved or in memory; the next one
  /// elsewhere is kept again.
  #[test]
  fn a_dictation_into_the_apps_own_window_is_not_kept() {
    for retention in [Retention::Unlimited, Retention::UntilQuit] {
      let settings = Settings { history_retention: retention, ..Settings::default() };
      let s = InProcess::start(
        "session-own",
        &settings,
        Some(&loud(10.0)),
        "hello there",
        &["parakeet-v3"],
      );
      let entries = || s.history().db.get_total().unwrap().0;
      s.output.log().own = true;
      let last = s.dictate(1);
      assert_eq!((last.outcome, last.text.as_str()), (Outcome::Done, "hello there"));
      assert_eq!((last.entry, last.pasted), (None, true), "{retention:?}");
      assert_eq!(s.output.went(), Pasted);
      assert_eq!((entries(), s.recordings()), (0, 0), "{retention:?}");

      s.output.log().own = false;
      let last = s.dictate(2);
      assert!(last.entry.is_some(), "{retention:?}");
      assert_eq!(s.output.went(), Pasted);
      let saved = retention != Retention::UntilQuit;
      assert_eq!((entries(), s.recordings()), (usize::from(saved), usize::from(saved)));
    }
  }

  /// A dictation that isn't pasted says why; the history keeps why only for a refused paste. With
  /// the copy switch off the clipboard is left alone, the text in the history, unless the history
  /// keeps none; on, the text is copied.
  #[test]
  fn a_dictation_not_pasted_says_why() {
    let s = hello("session-why");
    s.output.log().refuse = Some(NotPasted::FocusChanged);
    let moved = "the focus moved to another window during the dictation";

    let last = s.dictate(1);
    assert_eq!(last.not_pasted.as_deref(), Some(moved));
    assert_eq!(s.kept(&last).not_pasted.as_deref(), Some(moved));
    assert_eq!(s.output.went(), HistoryOnly);

    // Into the app's own window the text is kept in no history: copied, not lost.
    s.output.log().own = true;
    let last = s.dictate(2);
    assert_eq!(
      (last.entry, last.not_pasted),
      (None, Some(format!("{moved}; the text is on the clipboard")))
    );
    assert_eq!(s.output.went(), Clipboard);
    s.output.log().own = false;

    s.switch(false, true);
    let last = s.dictate(3);
    assert_eq!(last.not_pasted.as_deref(), Some("auto-paste is off; the text is on the clipboard"));
    assert_eq!(s.kept(&last).not_pasted, None, "nothing was refused");
    assert_eq!(s.output.went(), Clipboard);
  }

  /// The insert shortcut puts the last text where the person is at the press, as often as it is
  /// pressed, whatever auto-paste says; its autorepeat and a press while a dictation runs do
  /// nothing, and a dictation cancelled since keeps the text.
  #[test]
  fn the_last_dictation_is_inserted_where_the_person_is() {
    let s = hello("session-insert");
    let down = |repeat| s.handle.insert_key(Input::KeyDown { at: Instant::now(), repeat });
    let up = || s.handle.insert_key(Input::KeyUp { at: Instant::now() });
    let press = |n| {
      down(false);
      up();
      let told = |u: &Update| u.status.inserted.as_ref().is_some_and(|i| i.press == n);
      s.update_where("the insert", told).status
    };

    let status = press(1);
    assert_eq!((status.last_text, s.pasted().len()), (None, 0));
    assert_eq!(status.inserted.unwrap().refused.as_deref(), Some(NOTHING));

    s.output.log().refuse = Some(NotPasted::FocusChanged);
    let last = s.dictate(1);
    assert!(!last.pasted);
    s.output.log().refuse = None;
    s.switch(false, false);
    let status = press(2);
    assert_eq!((status.last_text.as_deref(), status.state), (Some("hello there"), Phase::Idle));
    assert_eq!(status.inserted.unwrap().refused, None);
    // Into the target taken at the press, the clipboard given back.
    assert_eq!(s.output.went(), Pasted);

    // Held: once. Then again.
    down(false);
    (0..3).for_each(|_| down(true));
    down(false);
    up();
    press(4);
    assert_eq!(s.pasted().len(), 2);
    assert!(s.output.log().copied.is_empty());

    // While recording: not inserted, and the dictation ends as ever.
    s.output.log().pasted.clear();
    s.record(0.3);
    down(false);
    up();
    thread::sleep(Duration::from_millis(300));
    s.press();
    let status = s.finished(2);
    assert_eq!((status.last.unwrap().outcome, s.pasted().len()), (Outcome::Done, 0));
    assert_eq!(status.inserted.unwrap().press, 4);

    s.record(0.3);
    s.handle.input(Input::Escape);
    let status = s.finished(3);
    assert_eq!(status.last.unwrap().text, "");
    assert_eq!(status.last_text.as_deref(), Some("hello there"));

    // Refused: why, and the text on the clipboard as the switch says.
    s.output.log().refuse = Some(NotPasted::SecureField);
    let secure = Some("the focused field is a password field".to_string());
    assert_eq!(press(5).inserted.unwrap().refused, secure);
    assert!(s.output.log().copied.is_empty());
  }

  /// A modifier key alone inserts once it is up again after a tap: with another key it is the
  /// person's own chord, and a hold is none.
  #[test]
  fn a_modifier_alone_inserts_on_its_tap() {
    let settings = Settings { insert_hotkey: Some("right_option".into()), ..Settings::default() };
    let s = InProcess::start("session-insert-tap", &settings, None, "", &["parakeet-v3"]);
    let at = Instant::now();
    let after = |ms| at + Duration::from_millis(ms);
    let keys = [
      Input::KeyDown { at, repeat: false },
      Input::KeyAborted,
      Input::KeyDown { at: after(1_000), repeat: false },
      Input::KeyUp { at: after(1_500) },
      Input::KeyDown { at: after(2_000), repeat: false },
      Input::KeyUp { at: after(2_100) },
      Input::KeyDown { at: after(3_000), repeat: false },
      Input::KeyUp { at: after(3_100) },
    ];
    keys.into_iter().for_each(|k| s.handle.insert_key(k));
    let first = s.update_where("a tap", |u| u.status.inserted.is_some()).status.inserted.unwrap();
    assert_eq!(first.press, 1);
    s.update_where("the next", |u| u.status.inserted.as_ref().is_some_and(|i| i.press == 2));
    s.handle.edit_settings(|s| s.autostart = true);
    let last = s.update_where("the edit", |u| u.settings.autostart);
    assert_eq!(last.status.inserted.unwrap().press, 2, "two taps");
  }

  /// A first launch where pasting can't work saves its own defaults; settings already there stay.
  /// The star's ask counts from the first launch that has it, and the next keeps that.
  #[test]
  fn a_first_launch_that_cant_paste_takes_its_defaults() {
    let saved = Settings { hotkey: "f5".into(), ..Settings::default() };
    let json = serde_json::to_string(&saved).unwrap();
    // From before the copy switch: copied where nothing can be pasted, or pasting is off.
    let (old, old_off) = (r#"{"hotkey": "f5"}"#, r#"{"hotkey": "f5", "auto_paste": false}"#);
    let copied = Settings { copy_unpasted: true, ..saved.clone() };
    let off = Settings { auto_paste: false, ..copied.clone() };
    for (name, no_paste, before, after) in [
      ("session-first-no-paste", true, None, Settings::without_paste()),
      ("session-first", false, None, Settings::default()),
      ("session-saved-no-paste", true, Some(json.as_str()), saved.clone()),
      ("session-old-no-paste", true, Some(old), copied),
      ("session-old", false, Some(old), saved.clone()),
      ("session-old-off", false, Some(old_off), off),
    ] {
      let home = TempDir::new(name);
      let file = home.path().join(settings::FILE);
      if let Some(s) = before {
        fs::write(&file, s).unwrap();
      }

      let start = || {
        let config = Config {
          home: home.path().to_owned(),
          hub: Hub::at(home.path().join("hub")),
          loader: Arc::new(FakeModels::new("")),
          fake_mic: None,
          fake_system: None,
          clock: Arc::new(Instant::now),
        };
        let output = FakeOutput::default();
        output.log().no_paste = no_paste;
        let (tx, updates) = unbounded();
        let session = Session::start(config, output, Box::new(move |u| _ = tx.send(u))).unwrap();
        let first = updates.recv_timeout(Duration::from_secs(10)).expect("the first update");
        drop(session);
        (first.settings, Settings::load(&file).0)
      };

      let started = now_ms();
      let (mut shown, mut kept) = start();
      let since = shown.star_since.take();
      assert!(since.is_some_and(|ms| (started..=now_ms()).contains(&ms)), "{name}: {since:?}");
      assert_eq!(kept.star_since.take(), since, "{name}");
      assert_eq!((shown, kept), (after.clone(), after), "{name}");
      assert_eq!(start().0.star_since, since, "{name}: the next launch");
    }
  }

  #[test]
  fn silence_is_no_speech_and_never_reaches_the_engine() {
    let s = InProcess::start(
      "session-silence",
      &Settings::default(),
      Some(&tone(10.0, 0.001)),
      "",
      &["parakeet-v3"],
    );
    s.record(0.0);
    s.press();
    let status = s.finished(1);
    let last = status.last.unwrap();
    assert_eq!((last.outcome, last.pasted, last.entry), (Outcome::NoSpeech, false, None));
    assert_eq!((s.models.runs().len(), s.recordings()), (0, 0), "nothing kept");
    assert_eq!(s.output.log().targets, 1, "focus noted at the start");
  }

  /// Escape while recording or transcribing keeps nothing; the next dictation has the same warm
  /// engine.
  /// The update closes the session before the app quits: a dictation that runs, or whose key came
  /// first, ends first; once closed, no key starts one.
  #[test]
  fn closing_waits_for_the_dictation_then_starts_none() {
    let s = InProcess::start("session-close", &Settings::default(), Some(&loud(20.0)), "hi", &[]);
    s.press();
    assert!(s.handle.request(Request::Close).is_err(), "the key came first");
    s.handle.input(Input::Escape);
    s.finished(1);
    assert_eq!(s.handle.request(Request::Close), Ok(()));
    s.press();
    s.handle.input(Input::Toggle);
    assert_eq!(s.handle.request(Request::Close), Ok(()), "no dictation started");
  }

  #[test]
  fn escape_keeps_nothing() {
    let s = InProcess::start(
      "session-cancel",
      &Settings::default(),
      Some(&loud(20.0)),
      "hello there",
      &["parakeet-v3"],
    );
    s.record(0.3);
    s.handle.input(Input::Escape);
    assert_eq!(s.finished(1).last.unwrap().outcome, Outcome::Cancelled);

    let gate = s.models.hold();
    // Enough of the tone for speech: the tail no longer adds it.
    s.record(0.3);
    thread::sleep(Duration::from_millis(300));
    s.press();
    s.update_where("a run", |u| u.status.engine.phase == engine::Phase::Running);
    s.handle.input(Input::Escape);
    let last = s.finished(2).last.unwrap();
    assert_eq!((last.outcome, last.entry), (Outcome::Cancelled, None));
    drop(gate);
    assert_eq!(s.dictate(3).text, "hello there");
    assert_eq!((s.recordings(), s.models.loads(), s.output.log().pasted.len()), (1, 1, 1));
  }

  /// With the setting, the text so far comes with the recording, the engine's every step; the
  /// text pasted is still the whole recording's, and the preview goes with the dictation. Without
  /// it, none.
  #[test]
  fn the_live_preview_comes_while_recording() {
    let live = Settings { live_preview: true, ..Settings::default() };
    let s =
      InProcess::start("session-live", &live, Some(&loud(10.0)), "hello there", &["parakeet-v3"]);
    s.record(0.3);
    let said = |u: &Update| u.status.preview.as_ref().is_some_and(|p| !p.tail.is_empty());
    let shown = s.update_where("the text so far", said).status.preview.unwrap();
    assert_eq!(shown.tail.to_lowercase(), "hello there", "{shown:?}");
    s.press();
    assert!(s.finished(1).preview.is_none());
    assert_eq!(s.pasted(), ["hello there "]);

    let off = Settings { live_preview: false, ..Settings::default() };
    let s =
      InProcess::start("session-no-live", &off, Some(&loud(10.0)), "hello there", &["parakeet-v3"]);
    s.record(0.3);
    thread::sleep(live::STEP * 2);
    s.press();
    let none = |u: &Update| {
      assert!(u.status.preview.is_none());
      u.status.state == Phase::Idle
    };
    s.update_where("the end of the dictation", none);
  }

  /// A switch of layout starts the preview over, with the same model too, and so does another
  /// model chosen while recording, which loads for the next step.
  #[test]
  fn the_live_preview_goes_on_after_a_switch() {
    let settings = Settings {
      language: settings::KEYBOARD.into(),
      model: Some("parakeet-v3".into()),
      live_preview: true,
      ..Settings::default()
    };
    let models = ["gigaam-v3", "parakeet-v3"];
    let s =
      InProcess::start("session-live-switch", &settings, Some(&loud(10.0)), "hi there", &models);
    let shown = |fixed: &'static str| {
      move |u: &Update| {
        u.status.preview.as_ref().is_some_and(|p| p.fixed == fixed && !p.tail.is_empty())
      }
    };
    s.handle.keyboard(Some("en".into()));
    s.press();
    s.update_where("two steps alike", shown("hi"));
    s.handle.keyboard(Some("ru".into()));
    s.update_where("over in Russian", shown(""));
    s.update_where("two steps alike again", shown("hi"));

    s.handle.edit_settings(|s| s.model = Some("gigaam-v3".into()));
    s.update_where("over with the new model", shown(""));
    s.update_where("its next step", shown("hi"));
    s.press();
    assert_eq!(s.finished(1).last.unwrap().outcome, Outcome::Done);
  }

  #[test]
  fn the_tail_waits_for_a_pause() {
    let (stop, ms) = (Instant::now(), Duration::from_millis);
    assert_eq!(tail_end(stop, stop, ms(200)), stop + POST_ROLL, "silent at the stop");
    assert_eq!(tail_end(stop, stop + ms(100), ms(0)), stop + ms(220), "speaking: a pause on");
    assert_eq!(tail_end(stop, stop + ms(250), ms(50)), stop + ms(320));
    assert_eq!(tail_end(stop, stop + ms(400), ms(0)), stop + TAIL_MAX, "at most");
  }

  /// A dictation of `voice` seconds of speech and then silence, stopped `stop` seconds after it
  /// started: how long its recording is.
  fn recorded(name: &str, voice: f64, stop: f64) -> Duration {
    let mut pcm = loud(voice);
    pcm.extend(tone(5.0, 0.0));
    let s = InProcess::start(name, &Settings::default(), Some(&pcm), "hi", &["parakeet-v3"]);
    s.press();
    let started = Instant::now();
    s.update_where("recording", |u| u.status.state == Phase::Recording);
    thread::sleep(Duration::from_secs_f64(stop).saturating_sub(started.elapsed()));
    s.press();
    let last = s.finished(1).last.unwrap();
    Duration::from_millis(s.kept(&last).duration_ms as u64)
  }

  /// `got` within `-early..late` of `want`: the fake microphone starts a little after the press,
  /// and the VAD scores a little behind the audio.
  fn about(got: Duration, want: Duration, what: &str) {
    let (early, late) = (Duration::from_millis(150), Duration::from_millis(350));
    assert!(got + early >= want && got <= want + late, "{what}: {got:?}, not about {want:?}");
  }

  /// A word finished after the stop is kept: the recording goes on until the voice pauses.
  #[test]
  fn the_recording_goes_on_while_the_voice_does() {
    let got = recorded("session-tail-voice", 1.2, 1.0);
    about(got, Duration::from_secs_f64(1.2) + TAIL_PAUSE, "speech 200 ms past the stop");
  }

  #[test]
  fn a_silent_stop_ends_after_the_post_roll() {
    let got = recorded("session-tail-silent", 0.5, 1.0);
    about(got, Duration::from_secs(1) + POST_ROLL, "silent at the stop");
  }

  #[test]
  fn the_tail_ends_at_its_cap() {
    let got = recorded("session-tail-cap", 5.0, 1.0);
    about(got, Duration::from_secs(1) + TAIL_MAX, "speech past the cap");
  }

  /// The tail after real speech, as the session's timer runs on the meter ([audio::pauses]):
  /// stopped as the voice ends, it closes once the word has ended; silent at the stop, after the
  /// post-roll; speaking on, at the cap; a hiss after speech, by the cap at the latest.
  #[test]
  #[ignore = "needs the fixtures: make test-models"]
  fn the_tail_after_speech() {
    let ms = Duration::from_millis;
    // White noise at -40 dBFS RMS: alone the VAD scores it 0.2, after speech above 0.5.
    let mut seed = 0x2545_f491_u32;
    let hiss: Vec<f32> = (0..48_000)
      .map(|_| {
        seed ^= seed << 13;
        seed ^= seed >> 17;
        seed ^= seed << 5;
        (seed as f32 / u32::MAX as f32 * 2.0 - 1.0) * 0.01 * 3f32.sqrt()
      })
      .collect();
    for name in ["ru-short", "en-short", "ru-typical", "en-paragraph"] {
      let speech = crate::testing::fixture_pcm(name);
      let last = speech.iter().rposition(|s| s.abs() > 0.02).unwrap();
      let end = ms(last as u64 * 1000 / u64::from(audio::SAMPLE_RATE));
      let with = |after: &[f32]| [&speech[..last], after].concat();
      let (quiet, hissing) = (audio::pauses(&with(&[0.0; 48_000])), audio::pauses(&with(&hiss)));
      // The first poll at or after the stop at which the tail is due.
      let tail = |pauses: &[(Duration, Duration)], stop: Duration| {
        let at = Instant::now();
        let mut polls = pauses.iter().filter(|(t, _)| *t >= stop);
        let (t, _) = polls.find(|(t, p)| tail_end(at + stop, at + *t, *p) <= at + *t).unwrap();
        *t - stop
      };
      let got = [
        tail(&quiet, end),
        tail(&quiet, end + ms(500)),
        tail(&quiet, end - ms(1000)),
        tail(&hissing, end),
      ];
      println!(
        "{name}: as the voice ends {:?}, silent {:?}, speaking on {:?}, hiss {:?}",
        got[0], got[1], got[2], got[3]
      );
      // A slow voice's scores take up to 200 ms to fall to a pause.
      assert!(got[0] >= TAIL_PAUSE && got[0] < TAIL_MAX, "{name}: {:?}", got[0]);
      assert!(got[1] >= POST_ROLL && got[1] <= POST_ROLL + ms(20), "{name}: {:?}", got[1]);
      assert!(got[2] >= TAIL_MAX, "{name}: {got:?}");
      assert!(got.iter().all(|&t| t <= TAIL_MAX + ms(10)), "{name}: {got:?}");
    }
  }

  /// Escape gets no tail.
  #[test]
  fn escape_ends_at_once() {
    let pcm = loud(10.0);
    let s = InProcess::start("session-tail-esc", &Settings::default(), Some(&pcm), "", &[]);
    s.record(0.3);
    let pressed = Instant::now();
    s.handle.input(Input::Escape);
    assert_eq!(s.finished(1).last.unwrap().outcome, Outcome::Cancelled);
    assert!(pressed.elapsed() < POST_ROLL, "{:?}", pressed.elapsed());
  }

  /// No model: said from the start; the recording is kept without text and transcribed by itself
  /// once one is there, as is an older entry; one without speech goes, one with text stays.
  #[test]
  fn without_a_model_recordings_wait_for_one() {
    let s = InProcess::start(
      "session-no-model",
      &Settings::default(),
      Some(&loud(10.0)),
      "hello there",
      &[],
    );
    assert_eq!(s.first.status.no_model, Some(NoModel::NoneDownloaded));
    let last = s.dictate(1);
    assert_eq!(
      (last.outcome, last.error.as_deref()),
      (Outcome::NoModel, Some("no model is downloaded"))
    );
    let entry = s.kept(&last);
    assert_eq!((entry.text.as_str(), entry.tried_model, entry.busy), ("", None, false));
    let refused = s.handle.request(Request::Retranscribe(entry.id, None)).unwrap_err();
    assert!(refused.contains("no model"), "{refused}");

    let older = s.add_entry(2_000, "", &loud(1.0));
    let silent = s.add_entry(3_000, "", &tone(0.5, 0.0));
    let with_text = s.add_entry(4_000, "текст", &loud(1.0));
    download(&s.hub, "parakeet-v3");
    s.handle.check_model();
    for id in [entry.id, older] {
      let done = poll("transcribed", Duration::from_secs(10), || {
        s.entry(id).filter(|e| !e.text.is_empty() && !e.busy)
      });
      assert_eq!(done.text, "hello there");
    }

    poll("the silent one gone", Duration::from_secs(10), || {
      s.entry(silent).is_none().then_some(())
    });
    assert_eq!(s.entry(with_text).unwrap().tried_model, None, "one with text is left alone");
    assert!(s.output.log().pasted.is_empty());
  }

  /// A model that does not load tries no entry: they wait for a dictation that loads it.
  #[test]
  fn entries_without_text_wait_for_a_model_that_loads() {
    let s = InProcess::start(
      "session-broken-model",
      &Settings::default(),
      Some(&loud(10.0)),
      "hello there",
      &[],
    );
    let waiting = s.add_entry(2_000, "", &loud(1.0));
    let model = download(&s.hub, "parakeet-v3");
    fs::write(&model, b"BROKEN").unwrap();
    s.handle.check_model();
    s.update_where("the load failed", |u| {
      matches!(u.status.no_model, Some(NoModel::LoadFailed { .. }))
        && u.status.retranscribing.is_empty()
    });
    let entry = s.entry(waiting).unwrap();
    assert_eq!((entry.text.as_str(), entry.tried_model, entry.busy), ("", None, false));

    let failed = s.dictate(1);
    assert_eq!(failed.outcome, Outcome::NoModel);
    assert_eq!(s.kept(&failed).tried_model, None);

    fs::write(&model, b"GGUF").unwrap();
    assert_eq!(s.dictate(2).outcome, Outcome::Done);
    for id in [waiting, failed.entry.unwrap()] {
      let done = poll("transcribed", Duration::from_secs(10), || {
        s.entry(id).filter(|e| !e.text.is_empty() && !e.busy)
      });
      assert_eq!(done.text, "hello there");
    }
  }

  /// An entry transcribed again by a model picked, not the dictations': its text is that model's,
  /// which it keeps; that model's engine goes once done, the dictations' not loaded for it. Then
  /// by the dictations' model, picked too; one not on disk is refused.
  #[test]
  fn a_retranscription_goes_by_the_model_picked() {
    let settings = Settings { model: Some("parakeet-v3".into()), ..Settings::default() };
    let models = ["parakeet-v3", "gigaam-v3"];
    let s = InProcess::start("session-again-picked", &settings, None, "hello there", &models);
    let id = s.add_entry(1_000, "текст", &loud(1.0));
    let entry = s.retranscribed(id, Some("gigaam-v3"));
    let model = entry.model.as_deref().map(label);
    assert_eq!((entry.text.as_str(), model.as_deref()), ("hello there", Some("gigaam-v3")));
    poll("its model gone", Duration::from_secs(10), || (s.models.live() == 0).then_some(()));
    assert_eq!(s.models.loads(), 1, "the dictations' model not loaded for it");

    let entry = s.retranscribed(id, Some("parakeet-v3"));
    assert_eq!(entry.model.as_deref().map(label).as_deref(), Some("parakeet-v3"));
    let gone = Request::Retranscribe(id, Some("whisper-tiny".into()));
    let refused = s.handle.request(gone).unwrap_err();
    assert!(refused.contains("Whisper Tiny is not on disk"), "{refused}");
  }

  /// A model picked for a transcription again that fails to load is the one the error names, not
  /// the dictations'.
  #[test]
  fn a_picked_model_that_fails_names_itself() {
    let settings = Settings { model: Some("parakeet-v3".into()), ..Settings::default() };
    let models = ["parakeet-v3", "gigaam-v3"];
    let s = InProcess::start("session-again-broken", &settings, None, "hello there", &models);
    fs::write(download(&s.hub, "gigaam-v3"), b"BROKEN").unwrap();
    let id = s.add_entry(1_000, "текст", &loud(1.0));
    assert_eq!(s.retranscribed(id, Some("gigaam-v3")).text, "текст");
    let error = s.update_where("the error", |u| u.status.error.is_some()).status.error.unwrap();
    let name = |m: &str| shown(m);
    assert!(error.contains(&name("gigaam-v3")), "{error}");
    assert!(!error.contains(&name("parakeet-v3")), "{error}");
  }

  /// A model of someone's own, chosen by wavo's name for it, transcribes as a built-in one does:
  /// wavo reads what it is from its file's header, so its one language is its text's, which
  /// loses its fillers in it. Once its file is gone, it is missing as a built-in one is.
  #[test]
  fn a_custom_model_transcribes_by_its_name() {
    let gguf = crate::testing::tiny_gguf();
    custom_model_transcribes("session-custom", &gguf, ("э-э мы пошли", "мы пошли"));
  }

  /// [a_custom_model_transcribes_by_its_name] with a real model's file, copied from the Hugging
  /// Face cache.
  #[test]
  #[ignore = "needs moonshine-tiny in the Hugging Face cache: make test-models"]
  fn a_custom_model_transcribes_by_its_name_on_a_real_model() {
    let real = Hub::new().find("moonshine-tiny").expect("moonshine-tiny in the Hugging Face cache");
    let gguf = fs::read(real).unwrap();
    custom_model_transcribes("session-custom-real", &gguf, ("Um, we went.", "We went."));
  }

  /// A dictation by the custom model in `gguf`, whose model says `text.0`, pastes `text.1`.
  fn custom_model_transcribes(name: &str, gguf: &[u8], text: (&str, &str)) {
    const CUSTOM: &str = "someone/Custom-GGUF/custom-Q8_0.gguf";
    let home = TempDir::new(name);
    let hub = Hub::at(home.path().join("hub"));
    let file = crate::testing::custom(&hub, "someone/Custom-GGUF", "custom-Q8_0.gguf", gguf);
    let (model, language) = (Some(CUSTOM.to_owned()), "auto".to_owned());
    let settings = Settings { clean_text: true, model, language, ..Settings::default() };
    let s = InProcess::start_in(home, &settings, Some(&loud(10.0)), FakeModels::new(text.0), &[]);
    assert_eq!(s.first.status.no_model, None);
    let last = s.dictate(1);
    assert_eq!((last.outcome, last.text.as_str()), (Outcome::Done, text.1));
    let entry = s.kept(&last);
    assert_eq!(entry.model.as_deref(), Some("custom-Q8_0"));
    let again = s.retranscribed(entry.id, Some(CUSTOM));
    assert_eq!((again.text.as_str(), again.model), (text.0, entry.model));

    fs::remove_file(file).unwrap();
    s.handle.check_model();
    let gone = Some(NoModel::Gone { model: "custom-Q8_0".into() });
    s.update_where("the model gone", |u| u.status.no_model == gone);
  }

  /// A failed retranscription keeps the text and says why; new text replaces it, and a restore
  /// puts back the first text, once.
  #[test]
  fn a_retranscription_replaces_the_text_only_with_text_and_restores() {
    let s = InProcess::start(
      "session-again",
      &Settings::default(),
      None,
      "hello there",
      &["parakeet-v3"],
    );
    let id = s.add_entry(1_000, "текст", &loud(1.0));
    s.models.panic_next();
    assert_eq!(s.retranscribed(id, None).text, "текст");
    let error = s.update_where("the error", |u| u.status.error.is_some()).status.error.unwrap();
    assert!(
      error.starts_with(&format!("entry {id} could not")) && error.contains("panicked"),
      "{error}"
    );

    let restore = || s.handle.request(Request::Restore(id));
    assert!(restore().unwrap_err().contains("no text before"));
    assert_eq!(s.retranscribed(id, None).text, "hello there");
    assert_eq!(
      s.retranscribed(id, None).text,
      "hello there",
      "twice: the first text stays the one"
    );
    s.update_where("restorable", |u| u.status.restorable == [id]);
    restore().unwrap();
    assert_eq!(s.entry(id).unwrap().text, "текст");
    assert!(restore().is_err(), "once");
  }

  /// Several entries go at once with their recordings; none while one of them is transcribed.
  #[test]
  fn deletes_several_but_not_a_busy_one() {
    let s = InProcess::start("session-delete", &Settings::default(), None, "hi", &["parakeet-v3"]);
    let ids: Vec<i64> = (0..3).map(|i| s.add_entry(1_000 * i, "текст", &loud(1.0))).collect();
    let gate = s.models.hold();
    s.handle.request(Request::Retranscribe(ids[2], None)).unwrap();
    let refused = s.handle.request(Request::Delete(vec![ids[0], ids[2]])).unwrap_err();
    assert!(refused.contains("being transcribed"), "{refused}");
    assert_eq!(s.recordings(), 3);

    drop(gate);
    s.handle.request(Request::Delete(vec![ids[0], ids[1]])).unwrap();
    assert_eq!((s.entry(ids[0]), s.entry(ids[1])), (None, None));
    assert_eq!(s.recordings(), 1);
  }

  /// Kept until Wavo quits: a dictation is transcribed, pasted and in the history in memory, and
  /// nothing of it is on disk; one without a model leaves nothing.
  #[test]
  fn in_memory_a_dictation_writes_nothing() {
    let settings = Settings { history_retention: Retention::UntilQuit, ..Settings::default() };
    let pcm = loud(10.0);
    let s =
      InProcess::start("session-memory", &settings, Some(&pcm), "hello there", &["parakeet-v3"]);
    assert!(s.first.status.in_memory);
    let last = s.dictate(1);
    assert_eq!((last.outcome, s.pasted()), (Outcome::Done, vec!["hello there ".to_owned()]));
    let memory = History::open_memory(s.home.path()).unwrap();
    let entry = memory.db.get_entry(last.entry.expect("an entry")).unwrap().unwrap();
    assert_eq!((entry.text.as_str(), entry.audio_path, entry.busy), ("hello there", None, false));
    assert!(!s.home.path().join(DB_FILE).exists(), "no database");
    assert!(!s.home.path().join(RECORDINGS_DIR).exists(), "no recordings");

    let s = InProcess::start("session-memory-no-model", &settings, Some(&pcm), "", &[]);
    let last = s.dictate(1);
    assert_eq!((last.outcome, last.entry), (Outcome::NoModel, None));
    let memory = History::open_memory(s.home.path()).unwrap();
    assert!(memory.db.get_page("", 100).unwrap().is_empty());
    assert!(!s.home.path().join(RECORDINGS_DIR).exists(), "no recordings");
  }

  /// A switch to memory asks nothing of the saved history: it stays as it is, and nothing is added
  /// to it; back on disk, the dictations in memory are dropped and new ones saved.
  #[test]
  fn switching_to_memory_and_back() {
    let pcm = loud(10.0);
    let s =
      InProcess::start("session-switch", &Settings::default(), Some(&pcm), "hi", &["parakeet-v3"]);
    let saved = s.add_entry(1_000, "saved before", &loud(1.0));

    s.handle.edit_settings(|s| s.history_retention = Retention::UntilQuit);
    s.update_where("in memory", |u| u.status.in_memory);
    let last = s.dictate(1);
    assert_eq!((entry_ids(s.home.path()), s.recordings()), (vec![saved], 1), "left as it is");
    let memory = History::open_memory(s.home.path()).unwrap();
    assert!(memory.db.get_entry(last.entry.unwrap()).unwrap().is_some());

    s.handle.edit_settings(|s| s.history_retention = Retention::Unlimited);
    s.update_where("saved", |u| !u.status.in_memory);
    assert!(memory.db.get_page("", 100).unwrap().is_empty(), "the ones in memory are dropped");
    let last = s.dictate(2);
    assert_eq!(entry_ids(s.home.path()), [saved, last.entry.unwrap()]);
    assert_eq!(s.recordings(), 2);
  }

  /// Kept until Wavo quits, the saved history left on disk goes once its export ends, which the
  /// session hears of, and says so meanwhile; the dictations in memory stay.
  #[test]
  fn deleting_the_saved_history_in_memory() {
    let settings = Settings { history_retention: Retention::UntilQuit, ..Settings::default() };
    let pcm = loud(10.0);
    let s =
      InProcess::start("session-delete-memory", &settings, Some(&pcm), "hi", &["parakeet-v3"]);
    let saved = s.add_entry(1_000, "saved before", &loud(1.0));
    let last = s.dictate(1);

    let export = Transferring::begin(s.home.path());
    s.handle.request(Request::DeleteSaved).unwrap();
    let waits = |u: &Update| u.status.warnings.iter().any(|w| w == DELETE_WAITS.as_str());
    let waiting = s.update_where("the delete waits", waits);
    assert_eq!((entry_ids(s.home.path()), s.recordings()), (vec![saved], 1), "not under it");
    drop(export);
    s.handle.request(Request::Transferred).unwrap();
    let done = s.update_where("deleted", |u| !waits(u));
    assert!(done.history != waiting.history, "a window counts it again");
    assert!(entry_ids(s.home.path()).is_empty());
    assert!(!s.home.path().join(RECORDINGS_DIR).exists());
    let memory = History::open_memory(s.home.path()).unwrap();
    let kept: Vec<i64> = memory.db.get_page("", 100).unwrap().iter().map(|e| e.id).collect();
    assert_eq!((kept, done.status.in_memory), (vec![last.entry.unwrap()], true));
    assert_eq!(done.status.last.map(|l| l.text), Some("hi".into()), "its text stays");
  }

  /// Saved, the history in use goes once the dictation that runs ends: its entry with the others,
  /// whole, and its text; nothing of the texts stays in the files; the next one is saved again.
  #[test]
  fn deleting_the_history_in_use_waits_for_the_dictation() {
    let pcm = loud(10.0);
    let secret = "a secret to forget";
    let settings = Settings::default();
    let s =
      InProcess::start("session-delete-saved", &settings, Some(&pcm), secret, &["parakeet-v3"]);
    let first = s.dictate(1);
    assert_eq!(entry_ids(s.home.path()), [first.entry.unwrap()]);

    s.record(0.3);
    s.handle.request(Request::DeleteSaved).unwrap();
    let waits = |u: &Update| u.status.warnings.iter().any(|w| w == DELETE_WAITS.as_str());
    s.update_where("the delete waits", waits);
    thread::sleep(Duration::from_millis(300));
    s.press();
    let done = s.update_where("deleted", |u| u.status.state == Phase::Idle && !waits(u));
    assert_eq!(s.pasted().len(), 2, "the dictation ended as usual");
    assert!(done.status.last.is_none(), "its text went with its entry");
    assert!(entry_ids(s.home.path()).is_empty());
    assert!(!s.home.path().join(RECORDINGS_DIR).exists(), "the recordings");
    assert!(s.history().db.get_page("", 10).unwrap().is_empty(), "Recent");
    for file in [DB_FILE.to_owned(), format!("{DB_FILE}-wal")] {
      let bytes = fs::read(s.home.path().join(&file)).unwrap_or_default();
      assert!(!bytes.windows(6).any(|w| w == b"secret"), "{file}: the text is gone");
    }

    let last = s.dictate(3);
    assert_eq!((entry_ids(s.home.path()), s.recordings()), (vec![last.entry.unwrap()], 1));
  }

  /// Switched to memory during a dictation: it is kept nowhere, its recording goes.
  #[test]
  fn a_dictation_running_at_the_switch_is_not_saved() {
    let pcm = loud(10.0);
    let s = InProcess::start(
      "session-switch-mid",
      &Settings::default(),
      Some(&pcm),
      "hi",
      &["parakeet-v3"],
    );
    s.record(0.3);
    s.handle.edit_settings(|s| s.history_retention = Retention::UntilQuit);
    s.update_where("the setting", |u| u.settings.history_retention == Retention::UntilQuit);
    thread::sleep(Duration::from_millis(300));
    s.press();
    let status = s.finished(1);
    let last = status.last.unwrap();
    assert_eq!((last.outcome, last.entry, status.in_memory), (Outcome::Done, None, true));
    assert_eq!((entry_ids(s.home.path()), s.recordings()), (vec![], 0));
  }

  /// Back to the saved history after a start in memory: what a crash left there is recovered.
  #[test]
  fn the_saved_history_is_recovered_at_the_switch() {
    let settings = Settings { history_retention: Retention::UntilQuit, ..Settings::default() };
    let s = InProcess::start("session-switch-recover", &settings, None, "", &[]);
    let saved = s.history();
    let at = now_ms() - 5_000;
    let busy = Entry { created_at: at, text: "текст".into(), busy: true, ..Entry::default() };
    let busy = saved.db.insert(&[busy]).unwrap()[0];
    let (_, orphan) = saved.recordings.as_ref().unwrap().new_file(now_ms() - 1_000);
    write_wav(&orphan, &loud(1.0));

    s.handle.edit_settings(|s| s.history_retention = Retention::Unlimited);
    s.update_where("saved", |u| !u.status.in_memory);
    assert!(!s.entry(busy).unwrap().busy, "not busy any more");
    assert_eq!(entry_ids(s.home.path()).len(), 2, "the recording adopted");
  }

  /// The saved history that does not open leaves the one in memory in use, says so, and each change
  /// of the setting tries again.
  #[test]
  fn a_switch_that_fails_says_so_and_is_tried_again() {
    let settings = Settings { history_retention: Retention::UntilQuit, ..Settings::default() };
    let s = InProcess::start("session-switch-fails", &settings, None, "", &[]);
    let db = s.home.path().join(DB_FILE);
    fs::write(&db, "not a database, not even close to one, long enough to be read").unwrap();
    s.handle.edit_settings(|s| s.history_retention = Retention::Unlimited);
    let failed =
      s.update_where("the warning", |u| u.status.warnings.iter().any(|w| w == NOT_SAVED.as_str()));
    assert!(failed.status.in_memory);

    fs::remove_file(&db).unwrap();
    s.handle.edit_settings(|s| s.history_retention = Retention::Count(100));
    let saved = s.update_where("saved", |u| !u.status.in_memory);
    assert!(!saved.status.warnings.iter().any(|w| w == NOT_SAVED.as_str()));
  }

  #[test]
  fn a_microphone_that_will_not_open_leaves_nothing_behind() {
    let settings = Settings { history_retention: Retention::Count(1), ..Settings::default() };
    let s = InProcess::start("session-no-mic", &settings, None, "", &[]);
    s.press();
    let failed = s.update_where("the error", |u| u.status.error.is_some()).status;
    assert!(failed.error.unwrap().contains("could not start recording"));
    assert_eq!((failed.state, failed.last), (Phase::Idle, None));
    let dir = s.home.path().join(RECORDINGS_DIR);
    assert_eq!(fs::read_dir(dir).unwrap().count(), 0, "no file, nor its day folder");
  }

  /// A model on a GPU emulated on the CPU says so in the menu, whole: wavo's sentence goes to the
  /// log.
  #[test]
  fn a_software_gpu_warns_in_the_menu() {
    let (settings, pcm) = (&Settings::default(), loud(10.0));
    let s = InProcess::start("session-software-gpu", settings, Some(&pcm), "hi", &["parakeet-v3"]);
    let warning = "llvmpipe (LLVM 15.0.7, 256 bits) is a software GPU, emulated on the CPU: expect \
                   10-50x slower transcription; install the GPU's Vulkan driver";
    s.models.warns(warning);
    s.record(0.3);
    thread::sleep(Duration::from_millis(300));
    s.press();

    let status = s.finished(1);
    let system = menu::System { accessibility: true, ..menu::System::default() };
    let shown = menu::warnings(&system, &status);
    let text = menu::SOFTWARE_GPU.to_string();
    assert_eq!(shown, [menu::Warning { id: menu::Warn::Status, text, action: false }]);
    let mics = (&[][..], &audio::Microphone::Automatic, false);
    let items = menu::menu(None, &status, &shown, mics, (&[], &Pick::default(), false), None)
      .items()
      .to_vec();
    assert_eq!(items[1].label(), format!("⚠︎ {}", menu::SOFTWARE_GPU), "not cut");
  }

  /// A job on the GPU with the Neural Engine on prepares the model again, as when the app binary's
  /// mark went stale: a prepare that fails or finds nothing to do is asked once per load, not after
  /// every job; one that works moves the next job to a fresh engine.
  #[test]
  fn a_job_on_the_gpu_prepares_the_model_again() {
    let s = hello("session-heal-fails");
    assert_eq!(s.models.prepares(), 1, "as the app starts");
    s.dictate(1);
    assert_eq!(s.models.prepares(), 2);
    s.dictate(2);
    assert_eq!((s.models.prepares(), s.models.loads()), (2, 1), "once per load");
    // Another unload time replaces the engine: the next job loads the model again.
    s.handle.edit_settings(|s| s.unload_after_minutes = Some(30));
    s.update_where("unloaded", |u| u.status.engine.phase == engine::Phase::Stopped);
    s.dictate(3);
    assert_eq!((s.models.prepares(), s.models.loads()), (3, 2), "again after a reload");

    let s = hello("session-heal");
    s.models.prepare_works();
    s.dictate(1);
    s.dictate(2);
    assert_eq!((s.models.prepares(), s.models.loads()), (3, 2), "each engine once");

    let settings = Settings { neural_engine: false, ..Settings::default() };
    let s =
      InProcess::start("session-heal-off", &settings, Some(&loud(10.0)), "hi", &["parakeet-v3"]);
    // A fixed setting: the session started with it on, then took the test's.
    let before = s.models.prepares();
    s.dictate(1);
    assert_eq!(s.models.prepares(), before, "the Neural Engine is off");
  }

  /// A job that ends on an engine replaced meanwhile asks for no prepare: the one that transcribes
  /// now loaded its own model.
  #[test]
  fn a_job_of_a_replaced_engine_prepares_nothing() {
    let s = hello("session-heal-replaced");
    let id = s.add_entry(1_000, "текст", &loud(1.0));
    let gate = s.models.hold();
    s.handle.request(Request::Retranscribe(id, None)).unwrap();
    s.update_where("a run", |u| u.status.engine.phase == engine::Phase::Running);
    // Another unload time replaces the engine; its job goes on.
    s.handle.edit_settings(|s| s.unload_after_minutes = Some(30));
    s.update_where("the setting", |u| u.settings.unload_after_minutes == Some(30));
    s.record(0.3);
    s.update_where("the new engine", |u| u.status.engine.phase == engine::Phase::Idle);
    drop(gate);
    s.update_where("transcribed again", |u| u.status.retranscribing.is_empty());
    assert_eq!((s.models.prepares(), s.models.loads()), (1, 2), "only as the app started");

    thread::sleep(Duration::from_millis(300));
    s.press();
    s.finished(1);
    assert_eq!(s.models.prepares(), 2, "the new engine's job");
  }

  // MARK: Clean text

  fn clean() -> Settings {
    let (model, language) = (Some("parakeet-v3".to_owned()), "ru".to_owned());
    Settings { clean_text: true, model, language, ..Settings::default() }
  }

  /// A session with `settings` whose model always answers `text`, its dictations in one target.
  fn cleaning(name: &str, settings: &Settings, text: &str) -> InProcess {
    let models = ["parakeet-v3", "parakeet-v2", "gigaam-v3-rnnt"];
    let s = InProcess::start(name, settings, Some(&loud(20.0)), text, &models);
    s.output.log().keep_target = true;
    s
  }

  /// The paste ends with a space; the last dictation and the history keep the text without it,
  /// cleaned.
  #[test]
  fn a_clean_paste_ends_with_a_space() {
    let s = cleaning("session-clean", &clean(), "Э-э, мы купили яблоки.");
    let last = s.dictate(1);
    assert_eq!(last.text, "Мы купили яблоки.");
    assert_eq!(s.kept(&last).text, last.text);
    assert_eq!(s.pasted(), ["Мы купили яблоки. "]);
  }

  /// A paste after one that left its sentence open goes on with it; after an end mark it keeps its
  /// capital.
  #[test]
  fn a_paste_goes_on_the_sentence_left_open() {
    let s = cleaning("session-open", &clean(), "Потом домой");
    let last: Vec<Last> = (1..=2).map(|take| s.dictate(take)).collect();
    assert_eq!(s.pasted(), ["Потом домой ", "потом домой "]);
    assert_eq!(s.kept(&last[1]).text, "Потом домой", "kept as written");

    let s = cleaning("session-closed", &clean(), "Потом домой.");
    s.dictate(1);
    s.dictate(2);
    assert_eq!(s.pasted(), ["Потом домой. ", "Потом домой. "]);
  }

  /// Another target, a paste 20 s ago or a refused one in between: a sentence of its own.
  #[test]
  fn a_paste_goes_on_only_right_after_one_into_the_same_target() {
    /// What comes between, and the take of the dictation after it.
    type Between = fn(&InProcess) -> Take;
    let cases: [(&str, Between); 3] = [
      ("session-open-moved", |s| {
        s.output.log().keep_target = false;
        2
      }),
      ("session-open-gap", |s| {
        *s.ahead.lock().unwrap() = GOING_ON;
        2
      }),
      ("session-open-refused", |s| {
        s.output.log().refuse = Some(NotPasted::FocusChanged);
        assert!(!s.dictate(2).pasted);
        s.output.log().refuse = None;
        3
      }),
    ];
    for (name, between) in cases {
      let s = cleaning(name, &clean(), "Потом домой");
      s.dictate(1);
      s.dictate(between(&s));
      assert_eq!(s.pasted(), ["Потом домой ", "Потом домой "], "{name}");
    }

    let s = cleaning("session-open-in-gap", &clean(), "Потом домой");
    s.dictate(1);
    *s.ahead.lock().unwrap() = GOING_ON - Duration::from_secs(5);
    s.dictate(2);
    assert_eq!(s.pasted(), ["Потом домой ", "потом домой "]);
  }

  /// The pause is the one before the recording: a long one right after a paste goes on with it.
  #[test]
  fn a_long_recording_right_after_a_paste_goes_on() {
    let s = cleaning("session-open-long", &clean(), "Потом домой");
    s.dictate(1);
    s.record(0.3);
    *s.ahead.lock().unwrap() = GOING_ON * 2;
    thread::sleep(Duration::from_millis(300));
    s.press();
    s.finished(2);
    assert_eq!(s.pasted(), ["Потом домой ", "потом домой "]);
  }

  /// Where nothing is pasted, as without Accessibility, the clipboard gets the text a paste would,
  /// and a text that wasn't pasted is none to go on from.
  #[test]
  fn without_a_paste_the_clipboard_gets_the_clean_text() {
    let settings = Settings { auto_paste: false, copy_unpasted: true, ..clean() };
    let s = cleaning("session-clean-no-paste", &settings, "Э-э, потом домой");
    s.output.log().no_paste = true;
    s.dictate(1);
    s.dictate(2);
    assert_eq!(s.output.log().copied, ["Потом домой ", "Потом домой "]);
    assert!(s.pasted().is_empty());
  }

  /// A paste with the setting off goes on no sentence once it is on: it had no space after it.
  #[test]
  fn a_paste_with_the_setting_off_is_none_to_go_on_from() {
    let settings = Settings { clean_text: false, ..clean() };
    let s = cleaning("session-open-switched", &settings, "Потом домой");
    s.dictate(1);
    s.handle.edit_settings(|s| s.clean_text = true);
    s.update_where("cleaning on", |u| u.settings.clean_text);
    s.dictate(2);
    assert_eq!(s.pasted(), ["Потом домой", "Потом домой "]);
  }

  /// A word in Latin script or with a capital inside keeps its case.
  #[test]
  fn a_latin_word_keeps_its_capital() {
    for (name, text) in
      [("session-open-latin", "Python тоже"), ("session-open-iphone", "iPhone тоже")]
    {
      let s = cleaning(name, &clean(), text);
      s.dictate(1);
      s.dictate(2);
      assert_eq!(s.pasted(), [format!("{text} "), format!("{text} ")], "{name}");
    }
  }

  /// With the setting off the text is pasted as the model wrote it.
  #[test]
  fn with_the_setting_off_the_text_is_as_written() {
    let settings = Settings { clean_text: false, ..clean() };
    let text = "Э-э, мы пошли";
    let s = cleaning("session-clean-off", &settings, text);
    assert_eq!(s.dictate(1).text, text);
    assert_eq!(s.dictate(2).text, text);
    assert_eq!(s.pasted(), [text, text]);
  }

  /// The language is the model's only one, over a setting it isn't told, else the one chosen;
  /// unknown means no step at all, and so does a language without a table.
  #[test]
  fn fillers_go_only_in_a_known_language_with_a_table() {
    let cases = [
      ("session-fillers-only-en", "parakeet-v2", "auto", "Um, we went.", "We went."),
      ("session-fillers-only-ru", "gigaam-v3-rnnt", "", "э-э мы пошли", "мы пошли"),
      ("session-fillers-chosen", "parakeet-v3", "en", "Um, we went.", "We went."),
      ("session-fillers-stale-en", "parakeet-v2", "de", "Um, we went.", "We went."),
      ("session-fillers-stale-ru", "gigaam-v3-rnnt", "en", "Э-э, да", "Да"),
      ("session-fillers-unknown", "parakeet-v3", "auto", "Um, we went.", "Um, we went."),
      ("session-fillers-no-table", "parakeet-v3", "de", "Um, wir gehen.", "Um, wir gehen."),
    ];
    for (name, model, language, text, want) in cases {
      let (model, language) = (Some(model.to_owned()), language.to_owned());
      let s = cleaning(name, &Settings { model, language, ..clean() }, text);
      assert_eq!(s.dictate(1).text, want, "{name}");
    }
  }

  /// Only a dictation is cleaned: transcribing an entry again gives what the model wrote.
  #[test]
  fn transcribing_again_keeps_the_fillers() {
    let raw = "Э-э, мы пошли.";
    let s = cleaning("session-fillers-again", &clean(), raw);
    let last = s.dictate(1);
    assert_eq!(last.text, "Мы пошли.");
    assert_eq!(s.retranscribed(last.entry.unwrap(), None).text, raw);
  }

  #[test]
  fn models_are_labelled_and_a_model_for_one_language_says_which() {
    assert_eq!(label("parakeet-v3"), "parakeet-v3");
    assert_eq!(label("/models/broken.gguf"), "broken");
    assert_eq!(label("gigaam-v3-e2e-rnnt-Q8_0"), "gigaam-v3");
    assert_eq!(label("/hub/parakeet-tdt-0.6b-v3-uk-Q8_0.gguf"), "parakeet-uk");
    // To read, as the menu's warnings say it (#100).
    assert_eq!(shown("gigaam-v3-e2e-rnnt-Q8_0"), "GigaAM v3");
    assert_eq!(shown("/models/broken.gguf"), "broken");
    // TinyASR's, by its name and its file's.
    assert_eq!(label("en-ru-uk.tzf"), "tinyasr-en-ru-uk");
    assert_eq!(shown("en-ru-uk.tzf"), "TinyASR EN-RU-UK");
    assert_eq!(label("someone/GigaAM-Tuned-GGUF/GigaAM-Tuned-Q8_0.gguf"), "GigaAM-Tuned-Q8_0");
    let note = |name| understands_only(hub::lookup(name).unwrap());
    let v2 = "Parakeet v2 understands English only";
    assert_eq!(note("parakeet-v2").as_deref(), Some(v2));
    assert_eq!(note("parakeet-v3"), None);
  }

  // MARK: Keyboard layout

  /// The file stem an entry keeps for wavo's model `name`.
  fn stem(name: &str) -> String {
    file_stem(Path::new(&hub::lookup(name).unwrap().file()))
  }

  /// With Keyboard layout each dictation goes to its layout's model, asked in its language, which
  /// its entry keeps and the status shows; a switch while recording moves the whole recording and
  /// the shown language; a language without a row, or a layout without one, takes the Model's.
  #[test]
  fn dictations_follow_the_keyboard_layout() {
    let rows = BTreeMap::from([("ru".to_owned(), Some("gigaam-v3".to_owned()))]);
    let settings = Settings {
      language: settings::KEYBOARD.into(),
      model: Some("parakeet-v3".into()),
      keyboard_models: rows,
      ..Settings::default()
    };
    let models = ["gigaam-v3", "parakeet-v3"];
    let s = InProcess::start("session-keyboard", &settings, Some(&loud(10.0)), "привет", &models);
    let dictated = |take| {
      let entry = s.kept(&s.dictate(take));
      (entry.model.unwrap(), entry.language)
    };
    let some = |s: &str| Some(s.to_owned());

    s.handle.keyboard(some("ru"));
    assert_eq!(dictated(1), (stem("gigaam-v3"), some("ru")));
    s.handle.keyboard(some("en"));
    assert_eq!(dictated(2), (stem("parakeet-v3"), some("en")));

    s.press();
    let recording = s.update_where("recording", |u| u.status.state == Phase::Recording);
    assert_eq!(recording.status.language, some("en"));
    let meter = recording.meter.unwrap();
    poll("the level", Duration::from_secs(10), || (meter.level() > 0.3).then_some(()));
    s.handle.keyboard(some("ru"));
    s.update_where("the new layout's language", |u| u.status.language == some("ru"));
    thread::sleep(Duration::from_millis(300));
    s.press();
    let entry = s.kept(&s.finished(3).last.unwrap());
    assert_eq!((entry.model.unwrap(), entry.language), (stem("gigaam-v3"), some("ru")));

    s.handle.keyboard(None);
    assert_eq!(dictated(4), (stem("parakeet-v3"), None), "a layout without a language");
  }

  /// A switch of layout away from a model that failed to load takes its error away.
  #[test]
  fn a_switch_of_layout_drops_the_last_models_load_error() {
    let rows = BTreeMap::from([("ru".to_owned(), Some("gigaam-v3".to_owned()))]);
    let settings = Settings {
      language: settings::KEYBOARD.into(),
      model: Some("parakeet-v3".into()),
      keyboard_models: rows,
      ..Settings::default()
    };
    let models = ["gigaam-v3", "parakeet-v3"];
    let s = InProcess::start("session-keyboard-error", &settings, Some(&loud(10.0)), "hi", &models);
    fs::write(download(&s.hub, "gigaam-v3"), b"BROKEN").unwrap();
    s.handle.keyboard(Some("ru".into()));
    assert_eq!(s.dictate(1).outcome, Outcome::NoModel);
    s.handle.keyboard(Some("en".into()));
    s.update_where("no load error", |u| u.status.no_model.is_none());
    assert_eq!(s.dictate(2).outcome, Outcome::Done);
  }

  /// Any other Language: the layout changes nothing, and the status shows no language.
  #[test]
  fn other_languages_ignore_the_keyboard_layout() {
    let rows = BTreeMap::from([("ru".to_owned(), Some("gigaam-v3".to_owned()))]);
    let settings = Settings {
      language: "en".into(),
      model: Some("parakeet-v3".into()),
      keyboard_models: rows,
      ..Settings::default()
    };
    let models = ["gigaam-v3", "parakeet-v3"];
    let s = InProcess::start("session-no-keyboard", &settings, Some(&loud(10.0)), "hi", &models);
    s.handle.keyboard(Some("ru".into()));
    s.press();
    let recording = s.update_where("recording", |u| u.status.state == Phase::Recording);
    assert_eq!(recording.status.language, None);
    let meter = recording.meter.unwrap();
    poll("the level", Duration::from_secs(10), || (meter.level() > 0.3).then_some(()));
    thread::sleep(Duration::from_millis(300));
    s.press();
    let entry = s.kept(&s.finished(1).last.unwrap());
    assert_eq!((entry.model.unwrap(), entry.language), (stem("parakeet-v3"), Some("en".into())));
  }

  // MARK: Meetings

  /// The variable that makes [meeting_child] record a meeting in the home it names.
  const CHILD: &str = "WAVO_TEST_MEETING_CHILD";

  /// A session whose microphone and system play `seconds` of the tone, "hello there" to the model.
  fn meeting(name: &str, seconds: f64) -> InProcess {
    let (settings, pcm) = (Settings::default(), loud(seconds));
    let s = InProcess::start(name, &settings, Some(&pcm), "hello there", &["parakeet-v3"]);
    write_wav(&s.home.path().join("system.wav"), &pcm);
    s
  }

  fn start_meeting(s: &InProcess) -> MeetingStatus {
    s.handle.request(Request::StartMeeting).unwrap();
    s.update_where("the meeting", |u| u.status.meeting.is_some()).status.meeting.unwrap()
  }

  /// Without the live preview, whose jobs would go between the others.
  fn no_preview() -> Settings {
    Settings { live_preview: false, ..Settings::default() }
  }

  /// Records a meeting for `seconds`, then stops it; its folder.
  fn record_meeting(s: &InProcess, seconds: f64) -> PathBuf {
    let m = start_meeting(s);
    thread::sleep(Duration::from_secs_f64(seconds));
    s.handle.request(Request::StopMeeting).unwrap();
    m.dir
  }

  /// The meeting in `dir` once it is transcribed.
  fn transcribed(dir: &Path) -> Manifest {
    poll("the transcription", Duration::from_secs(20), || {
      Manifest::load(dir).ok().filter(|m| m.state == meeting::State::Done)
    })
  }

  /// The starts of a track's words.
  fn word_starts(dir: &Path, side: Side) -> Vec<u64> {
    meeting::words(dir, side).unwrap().iter().map(|w| w.start_ms).collect()
  }

  /// The starts of the sounds in a track's file, as the fake model hears them.
  fn sound_starts(dir: &Path, file: &str) -> Vec<u64> {
    sounds(&read_wav(&dir.join(file)).unwrap(), "").iter().map(|w| w.start_ms).collect()
  }

  /// After Stop each track is transcribed into its words file, at the times its file has the
  /// sounds; the manifest says by which model. A silent track sends the engine nothing. Deleted,
  /// it is the last meeting no more.
  #[test]
  fn a_stopped_meeting_is_transcribed() {
    let mic = bursts(10.0, &[0.5, 1.5]);
    let s =
      InProcess::start("session-meeting-text", &no_preview(), Some(&mic), "hi", &["parakeet-v3"]);
    let dir = record_meeting(&s, 2.5);
    let manifest = transcribed(&dir);
    assert_eq!(word_starts(&dir, Side::Me).len(), 2);
    assert_eq!(word_starts(&dir, Side::Me), sound_starts(&dir, meeting::ME));
    assert!(word_starts(&dir, Side::Them).is_empty());
    assert_eq!(s.models.runs().len(), 2, "\"Me\" alone, a piece per sound");
    assert_eq!(s.models.vad_jobs(), [true], "cut by the voice activity detector");
    let duration = manifest.duration_ms;
    let done = [manifest.tracks.me.done_ms, manifest.tracks.them.done_ms];
    assert!(done.iter().all(|d| d.abs_diff(duration) <= 20), "{done:?} of {duration}");
    assert_eq!(manifest.model.as_deref(), Some("parakeet-v3"));
    let transcript = dir.join(meeting::TRANSCRIPT);
    let text = fs::read_to_string(&transcript).unwrap();
    assert!(text.contains("\n**Me** [00:00:00] hi hi\n"), "{text}");
    let last = |u: &Update| u.status.meetings.last.as_ref() == Some(&transcript);
    let done = s.update_where("the transcript", last);
    assert_eq!(done.status.meetings.transcribing, None);
    s.handle.request(Request::DeleteMeeting(dir.clone())).unwrap();
    assert!(!dir.exists());
    s.update_where("no last meeting", |u| u.status.meetings.last.is_none());
  }

  /// A dictation during a meeting's transcription goes first: the chunk yields after its piece
  /// and starts over after the dictation.
  #[test]
  fn a_dictation_goes_before_the_meetings_text() {
    let fake = FakeModels::new("hello there").window_ms(5000);
    let home = TempDir::new("session-meeting-first");
    let s = InProcess::start_in(home, &no_preview(), Some(&loud(30.0)), fake, &["parakeet-v3"]);
    let gate = s.models.hold();
    let dir = record_meeting(&s, 7.0);
    // The first chunk waits in its first piece meanwhile.
    poll("the first chunk", Duration::from_secs(15), || {
      (!s.models.vad_jobs().is_empty()).then_some(())
    });
    s.record(0.3);
    thread::sleep(Duration::from_millis(300));
    s.press();
    let sent = |u: &Update| u.status.state == Phase::Transcribing && u.status.recording.is_none();
    s.update_where("the dictation's job", sent);
    drop(gate);
    assert_eq!(s.finished(1).last.unwrap().text, "hello there");
    transcribed(&dir);
    let runs = s.models.runs();
    assert!(runs.len() == 4 && runs[0] == runs[2] && runs[1] < runs[0] / 2, "{runs:?}");
    assert_eq!(s.models.vad_jobs(), [true, false, true], "the dictation's without the detector");
  }

  /// `seconds` of speech in phrases: 1.5 s of the tone, a second apart.
  fn talk(seconds: f64) -> Vec<f32> {
    let phrase = [tone(1.5, 0.5), vec![0.0; 16_000]].concat();
    phrase.iter().copied().cycle().take((seconds * f64::from(SAMPLE_RATE)) as usize).collect()
  }

  /// While a meeting records its tracks are transcribed, a chunk at a pause past 6 s, into the
  /// words files and the status as they are said, which says the speech waits before; the stop
  /// transcribes only the rest: the lines before it stay as they were, and each word is there once.
  #[test]
  fn a_meetings_text_comes_while_it_records() {
    let (settings, models) = (no_preview(), ["parakeet-v3"]);
    let s = InProcess::start("session-meeting-live", &settings, Some(&talk(30.0)), "hi", &models);
    let m = start_meeting(&s);
    let live = |u: &Update| u.status.meeting.as_ref().and_then(|m| m.live.clone());
    let hearing = |u: &Update| u.status.meeting.as_ref().is_some_and(|m| m.hearing);
    let waits = s.update_where("the speech waiting for its text", hearing);
    assert!(live(&waits).is_none_or(|p| p.is_empty()), "before the text");
    let said = s.update_where("the text as it is said", |u| live(u).is_some_and(|p| !p.is_empty()));
    let elapsed = m.began.elapsed();
    assert!(elapsed < Duration::from_secs(12), "{elapsed:?}");
    let parts = live(&said).unwrap();
    let Part::Said { side: Side::Me, text, .. } = &parts[0] else { panic!("{parts:?}") };
    assert_eq!(text, "hi hi hi");
    assert_eq!(Manifest::load(&m.dir).unwrap().state, meeting::State::Recording);
    assert_eq!(word_starts(&m.dir, Side::Me), sound_starts(&m.dir, meeting::ME)[..3]);

    thread::sleep(Duration::from_secs(4));
    let words = m.dir.join("me.words.jsonl");
    let before = fs::read_to_string(&words).unwrap();
    s.handle.request(Request::StopMeeting).unwrap();
    transcribed(&m.dir);
    assert!(fs::read_to_string(&words).unwrap().starts_with(&before), "{before}");
    let starts = sound_starts(&m.dir, meeting::ME);
    assert_eq!(word_starts(&m.dir, Side::Me), starts);
    let runs = s.models.runs().len();
    assert!(runs <= starts.len() + 3, "{runs} runs of {} phrases", starts.len());
  }

  /// A dictation during a meeting goes first: no chunk of the meeting's text starts while it
  /// records or is transcribed, and the one under way stops after its piece and goes again after
  /// it, no word twice.
  #[test]
  fn a_dictation_goes_before_the_text_while_it_records() {
    let fake = FakeModels::new("hello there");
    let home = TempDir::new("session-meeting-live-first");
    let s = InProcess::start_in(home, &no_preview(), Some(&talk(60.0)), fake, &["parakeet-v3"]);
    let gate = s.models.hold();
    let m = start_meeting(&s);
    // The first chunk waits in its first piece meanwhile.
    poll("the first chunk", Duration::from_secs(15), || {
      (!s.models.vad_jobs().is_empty()).then_some(())
    });
    s.record(0.3);
    thread::sleep(Duration::from_millis(300));
    s.press();
    let sent = |u: &Update| u.status.state == Phase::Transcribing && u.status.recording.is_none();
    s.update_where("the dictation's job", sent);
    assert_eq!(s.models.vad_jobs(), [true], "no chunk more meanwhile");
    drop(gate);
    assert_eq!(s.finished(1).last.unwrap().text, "hello there");
    poll("the chunk again", Duration::from_secs(10), || (s.models.runs().len() >= 3).then_some(()));
    assert_eq!(s.models.vad_jobs()[..3], [true, false, true]);
    let runs = s.models.runs();
    assert!(runs[0] == runs[2] && runs[1] != runs[0], "its first piece again: {runs:?}");
    s.handle.request(Request::StopMeeting).unwrap();
    transcribed(&m.dir);
    assert_eq!(word_starts(&m.dir, Side::Me), sound_starts(&m.dir, meeting::ME));
  }

  /// Transcribed again by another model, a meeting's chunk is on an engine of its own, and a
  /// dictation goes first too: the chunk stops after its piece and starts over after the
  /// dictation, no word twice.
  #[test]
  fn a_dictation_stops_a_chunk_on_the_meetings_own_engine() {
    let fake = FakeModels::new("hello there").window_ms(5000);
    let home = TempDir::new("session-meeting-own-first");
    let models = ["parakeet-v3", "gigaam-v3"];
    let s = InProcess::start_in(home, &no_preview(), Some(&loud(30.0)), fake, &models);
    let dir = record_meeting(&s, 7.0);
    transcribed(&dir);
    let (gate, before, jobs) = (s.models.hold(), s.models.runs().len(), s.models.vad_jobs().len());
    s.handle.request(Request::RetryMeeting(dir.clone(), Some("gigaam-v3".into()))).unwrap();
    // The first chunk waits in its first piece meanwhile.
    poll("the first chunk", Duration::from_secs(15), || {
      (s.models.vad_jobs().len() > jobs).then_some(())
    });
    s.record(0.3);
    thread::sleep(Duration::from_millis(300));
    s.press();
    let sent = |u: &Update| u.status.state == Phase::Transcribing && u.status.recording.is_none();
    s.update_where("the dictation's job", sent);
    drop(gate);
    assert_eq!(s.finished(1).last.unwrap().text, "hello there");
    assert_eq!(transcribed(&dir).model.as_deref(), Some("gigaam-v3"));
    let runs = s.models.runs()[before..].to_vec();
    let first = runs.iter().max().unwrap();
    assert_eq!(runs.iter().filter(|r| *r == first).count(), 2, "its first piece again: {runs:?}");
    assert_eq!(word_starts(&dir, Side::Me), sound_starts(&dir, meeting::ME));
  }

  /// Quit while a meeting is transcribed: the next start goes on from the last chunk done, and no
  /// word is there twice.
  #[test]
  fn a_meetings_text_goes_on_after_a_quit() {
    let mic = bursts(10.0, &[0.5, 1.5]);
    let s =
      InProcess::start("session-meeting-resume", &no_preview(), Some(&mic), "", &["parakeet-v3"]);
    write_wav(&s.home.path().join("system.wav"), &bursts(10.0, &[1.0]));
    let gate = s.models.hold();
    let dir = record_meeting(&s, 2.5);
    // "Me" through, a piece per sound, "Them" held.
    gate.send(()).unwrap();
    gate.send(()).unwrap();
    poll("\"Me\" done", Duration::from_secs(10), || {
      (Manifest::load(&dir).unwrap().tracks.me.done_ms > 0).then_some(())
    });
    let InProcess { home, _session: session, .. } = s;
    drop(session);
    drop(gate);
    assert_eq!(Manifest::load(&dir).unwrap().state, meeting::State::Transcribing);

    let s = InProcess::start_in(home, &no_preview(), None, FakeModels::new(""), &["parakeet-v3"]);
    transcribed(&dir);
    assert_eq!(s.models.runs().len(), 1, "\"Them\" alone");
    assert_eq!(word_starts(&dir, Side::Me), sound_starts(&dir, meeting::ME));
    assert_eq!(word_starts(&dir, Side::Them), sound_starts(&dir, meeting::THEM));
    assert_eq!(word_starts(&dir, Side::Them).len(), 1);
  }

  /// A meeting is transcribed by the dictation's model; Transcribe Again by another starts it over
  /// on an engine of that model's own, which ends with it. Its voices aren't told apart again:
  /// their turns and names stay. Only a transcribed or failed meeting is, and Try Again is for a
  /// failed one alone.
  #[test]
  fn a_meeting_is_transcribed_again_by_another_model() {
    let (mic, models) = (bursts(10.0, &[0.5]), ["parakeet-v3", "gigaam-v3"]);
    let s = InProcess::start("session-meeting-again", &no_preview(), Some(&mic), "", &models);
    write_wav(&s.home.path().join("system.wav"), &bursts(10.0, &[1.0]));
    let dir = record_meeting(&s, 2.5);
    assert_eq!(transcribed(&dir).model.as_deref(), Some("parakeet-v3"));
    meeting::name_voice(&dir, 0, "Anna").unwrap();
    let turns = fs::read(dir.join(meeting::TURNS)).unwrap();
    let (diarized, loads, live) = (s.models.diarizations(), s.models.loads(), s.models.live());
    assert!(s.handle.request(Request::RetryMeeting(dir.clone(), None)).is_err(), "not failed");

    s.handle.request(Request::RetryMeeting(dir.clone(), Some("gigaam-v3".into()))).unwrap();
    let again = s.handle.request(Request::RetryMeeting(dir.clone(), Some("parakeet-v3".into())));
    assert!(again.is_err(), "being transcribed");
    let manifest = transcribed(&dir);
    assert_eq!(manifest.model.as_deref(), Some("gigaam-v3"));
    assert_eq!(manifest.names.get(&0).map(String::as_str), Some("Anna"));
    assert_eq!(fs::read(dir.join(meeting::TURNS)).unwrap(), turns);
    assert_eq!(s.models.diarizations(), diarized);
    assert_eq!(word_starts(&dir, Side::Me), sound_starts(&dir, meeting::ME), "no word twice");
    assert_eq!(word_starts(&dir, Side::Them), sound_starts(&dir, meeting::THEM));
    assert_eq!(s.models.loads(), loads + 1);
    poll("the model dropped", Duration::from_secs(10), || (s.models.live() == live).then_some(()));
  }

  /// Without a model a stopped meeting waits, and is transcribed once one is there.
  #[test]
  fn a_meeting_waits_for_a_model() {
    let mic = bursts(10.0, &[0.5]);
    let s = InProcess::start("session-meeting-no-model", &no_preview(), Some(&mic), "", &[]);
    let dir = record_meeting(&s, 1.5);
    thread::sleep(Duration::from_millis(300));
    assert_eq!(Manifest::load(&dir).unwrap().state, meeting::State::Stopped);
    download(&s.hub, "parakeet-v3");
    s.handle.check_model();
    transcribed(&dir);
    assert_eq!(word_starts(&dir, Side::Me).len(), 1);
  }

  /// Without the voice activity detector a stopped meeting waits, and says so, until it is there.
  #[test]
  fn a_meeting_waits_for_the_detector() {
    let mic = bursts(10.0, &[0.5]);
    let s =
      InProcess::start("session-meeting-no-vad", &no_preview(), Some(&mic), "", &["gigaam-v3"]);
    fs::remove_file(s.hub.find(engine::detector().name).unwrap()).unwrap();
    let dir = record_meeting(&s, 1.5);
    s.update_where("the wait", |u| u.status.meetings.waits_for == Some(engine::detector()));
    thread::sleep(Duration::from_millis(300));
    assert_eq!(Manifest::load(&dir).unwrap().state, meeting::State::Stopped);
    assert_eq!(s.models.runs().len(), 0);
    download(&s.hub, engine::detector().name);
    s.handle.check_model();
    transcribed(&dir);
    assert_eq!(word_starts(&dir, Side::Me).len(), 1);
    s.update_where("no wait", |u| u.status.meetings.waits_for.is_none());
  }

  /// "Them" told apart by voice: a stopped meeting waits for the diarizer as for the detector, then
  /// its two voices are "Them 1" and "Them 2", "Me" as it was. With the setting off it waits for
  /// nothing, and "Them" is one.
  #[test]
  fn them_is_told_apart_by_voice() {
    let mic = bursts(10.0, &[0.8]);
    let s = InProcess::start("session-speakers", &no_preview(), Some(&mic), "hi", &["parakeet-v3"]);
    // A quieter second voice for the fake diarizer; pauses past 400 ms, which the track keeps.
    let mut them = bursts(10.0, &[0.2, 1.4, 2.6]);
    them[22_400..30_400].iter_mut().for_each(|s| *s *= 0.6);
    write_wav(&s.home.path().join("system.wav"), &them);
    let diarizer = engine::diarizer();
    fs::remove_file(s.hub.find(diarizer.name).unwrap()).unwrap();
    let labels = |dir: &Path| -> Vec<String> {
      let text = fs::read_to_string(dir.join(meeting::TRANSCRIPT)).unwrap();
      let label = |l: &str| Some(l.strip_prefix("**")?.split_once("**")?.0.to_owned());
      text.lines().filter_map(label).collect()
    };

    let dir = record_meeting(&s, 3.2);
    s.update_where("the wait", |u| u.status.meetings.waits_for == Some(diarizer));
    thread::sleep(Duration::from_millis(300));
    assert_eq!(Manifest::load(&dir).unwrap().state, meeting::State::Stopped);
    assert_eq!(s.models.runs().len(), 0);
    download(&s.hub, diarizer.name);
    s.handle.check_model();
    transcribed(&dir);
    assert_eq!(labels(&dir), ["Them 1", "Me", "Them 2", "Them 1"]);
    assert!(dir.join(meeting::TURNS).exists());

    s.handle.edit_settings(|s| s.meetings_speakers = false);
    let dir = record_meeting(&s, 3.2);
    transcribed(&dir);
    assert_eq!(labels(&dir), ["Them", "Me"]);
    assert_eq!(s.models.diarizations(), 1);
  }

  /// Dictations during a meeting go through its microphone: their spans, apps and texts go into
  /// its manifest, but not one while the microphone is paused, when "Me" is zeros. Both files run
  /// from Record to Stop; one meeting at a time, and no quit for an update while it records.
  #[test]
  fn a_meeting_keeps_its_dictations_and_the_pause() {
    let s = meeting("session-meeting", 30.0);
    let m = start_meeting(&s);
    assert!(s.handle.request(Request::StartMeeting).is_err(), "one at a time");
    assert!(s.handle.request(Request::Close).is_err(), "not while it records");
    assert_eq!(s.dictate(1).text, "hello there");
    s.handle.request(Request::PauseMic(true)).unwrap();
    s.update_where("paused", |u| u.status.meeting.as_ref().is_some_and(|m| m.mic_paused));
    assert_eq!(s.dictate(2).text, "hello there", "a dictation as usual");
    s.handle.request(Request::PauseMic(false)).unwrap();
    s.dictate(3);
    s.handle.request(Request::StopMeeting).unwrap();
    s.update_where("stopped", |u| u.status.meeting.is_none());
    assert_eq!(s.handle.request(Request::Close), Ok(()));

    let manifest = transcribed(&m.dir);
    let [paused] = manifest.mic_paused[..] else { panic!("{:?}", manifest.mic_paused) };
    let said = |d: &meeting::Dictation| (d.app.clone(), d.text.clone());
    let said: Vec<_> = manifest.dictations.iter().map(said).collect();
    let hello = |app: &str| (Some(app.to_owned()), "hello there".to_owned());
    assert_eq!(said, [hello("app 1"), hello("app 3")]);
    let [one, three] = &manifest.dictations[..] else { unreachable!() };
    assert!(one.to_ms <= paused[0] && paused[1] <= three.from_ms, "{one:?}, {paused:?}, {three:?}");
    // Recorded 300 ms after its sound came, then the tail.
    for d in [one, three] {
      assert!(d.to_ms >= d.from_ms + 300, "{d:?}");
    }

    let at = |ms: u64| (ms * u64::from(SAMPLE_RATE) / 1000) as usize;
    let me = read_wav(&m.dir.join(meeting::ME)).unwrap();
    for pcm in [&me, &read_wav(&m.dir.join(meeting::THEM)).unwrap()] {
      let want = at(manifest.duration_ms);
      assert!(pcm.len().abs_diff(want) <= 320, "{} samples, {want} wanted", pcm.len());
    }

    // Zeros inside the pause, past the blocks around its ends; the tone in a dictation's span.
    assert!(me[at(paused[0] + 100)..at(paused[1] - 100)].iter().all(|&s| s == 0.0));
    assert!(me[at(one.from_ms)..at(one.to_ms)].iter().any(|s| s.abs() > 0.3));
  }

  /// Record Meeting during a dictation: "Me" opens once the dictation's recorder closes, silence
  /// until then, and that dictation isn't in the meeting.
  #[test]
  fn a_meeting_started_during_a_dictation_opens_the_mic_after_it() {
    let s = meeting("session-meeting-later", 30.0);
    s.record(0.3);
    let m = start_meeting(&s);
    assert_eq!(m.mic, "", "the dictation's recorder holds the device");
    s.press();
    let mic = s.finished(1).meeting.unwrap().mic;
    assert_eq!(mic, "fake mic (mic.wav)", "opened as the recorder closed");
    thread::sleep(Duration::from_millis(500));
    s.handle.request(Request::StopMeeting).unwrap();

    let manifest = Manifest::load(&m.dir).unwrap();
    assert_eq!(manifest.dictations, []);
    let me = &manifest.tracks.me;
    assert!(me.first_ms.is_some_and(|ms| ms >= 150), "after the dictation's tail: {me:?}");
    assert_eq!(manifest.tracks.them.first_ms.map(|ms| ms < 150), Some(true));
  }

  /// A meeting Wavo died recording is unfinished at the next start, until the person finishes it
  /// (it is stopped) or deletes it (its folder goes); nothing else is finished or deleted.
  #[test]
  fn an_unfinished_meeting_is_finished_or_deleted() {
    let home = TempDir::new("session-unfinished");
    let left = |name: &str, started_at: i64, seconds: f64| {
      let dir = home.path().join(meeting::FOLDER).join(name);
      fs::create_dir_all(&dir).unwrap();
      write_wav(&dir.join(meeting::ME), &loud(seconds));
      write_wav(&dir.join(meeting::THEM), &loud(seconds / 2.0));
      Manifest { version: 1, started_at, ..Manifest::default() }.save(&dir).unwrap();
      dir
    };
    let (one, two) = (left("one", 2000, 1.5), left("two", 1000, 1.0));

    let s = InProcess::start_in(home, &Settings::default(), None, FakeModels::new(""), &[]);
    let unfinished = &s.first.status.meetings.unfinished;
    let got: Vec<_> = unfinished.iter().map(|u| (u.dir.clone(), u.duration_ms)).collect();
    assert_eq!(got, [(two.clone(), 1000), (one.clone(), 1500)], "the oldest first");
    let elsewhere = Request::DeleteMeeting(s.home.path().to_owned());
    assert!(s.handle.request(elsewhere).is_err(), "only a meeting");
    s.handle.request(Request::FinishMeeting(one.clone())).unwrap();
    assert_eq!(Manifest::load(&one).unwrap().state, meeting::State::Stopped);
    assert!(s.handle.request(Request::DeleteMeeting(one.clone())).is_err(), "being transcribed");
    s.handle.request(Request::DeleteMeeting(two.clone())).unwrap();
    assert!(!two.exists() && one.exists());
    s.update_where("none left", |u| u.status.meetings.unfinished.is_empty());
  }

  /// A meeting the disk won't take as stopped (full, here a folder that takes no new file) is
  /// unfinished, not a transcription that can't start: Finish once it has room transcribes it.
  #[cfg(unix)]
  #[test]
  fn a_meeting_the_disk_wont_stop_is_unfinished() {
    use std::os::unix::fs::PermissionsExt;

    let s = meeting("session-meeting-full", 10.0);
    let m = start_meeting(&s);
    thread::sleep(Duration::from_millis(500));
    let mode = |mode| fs::set_permissions(&m.dir, fs::Permissions::from_mode(mode)).unwrap();
    mode(0o555);
    assert!(s.handle.request(Request::StopMeeting).is_err());
    let update = s.update_where("unfinished", |u| !u.status.meetings.unfinished.is_empty());
    assert_eq!(update.status.meetings.unfinished[0].dir, m.dir);
    assert_eq!(Manifest::load(&m.dir).unwrap().state, meeting::State::Recording);
    mode(0o755);
    s.handle.request(Request::FinishMeeting(m.dir.clone())).unwrap();
    transcribed(&m.dir);
  }

  /// A meeting that can't be transcribed (its "Me" no WAV) fails after Finish, and Delete removes
  /// it: it isn't left with Try Again alone.
  #[test]
  fn a_failed_meeting_is_deleted() {
    let home = TempDir::new("session-meeting-failed");
    let dir = home.path().join(meeting::FOLDER).join("broken");
    fs::create_dir_all(&dir).unwrap();
    fs::write(dir.join(meeting::ME), [7; 100]).unwrap();
    write_wav(&dir.join(meeting::THEM), &loud(1.0));
    let state = meeting::State::Interrupted;
    Manifest { version: 1, state, started_at: 1000, ..Manifest::default() }.save(&dir).unwrap();

    let s = InProcess::start_in(home, &no_preview(), None, FakeModels::new(""), &["parakeet-v3"]);
    s.handle.request(Request::FinishMeeting(dir.clone())).unwrap();
    let failed = s.update_where("failed", |u| !u.status.meetings.failed.is_empty());
    assert_eq!(failed.status.meetings.failed[0].started_at, Some(1000));
    s.handle.request(Request::DeleteMeeting(dir.clone())).unwrap();
    assert!(!dir.exists());
    s.update_where("deleted", |u| u.status.meetings.failed.is_empty());
  }

  /// A meeting's folder deleted by hand (the Meetings tab says to) leaves the menu: an unfinished
  /// one and a failed one within a tick, Finish on it failing; one being transcribed leaves no
  /// failure behind.
  #[test]
  fn a_meeting_deleted_by_hand_leaves_the_menu() {
    let home = TempDir::new("session-meeting-gone");
    let left = |name: &str, state| {
      let dir = home.path().join(meeting::FOLDER).join(name);
      fs::create_dir_all(&dir).unwrap();
      write_wav(&dir.join(meeting::ME), &loud(1.0));
      write_wav(&dir.join(meeting::THEM), &loud(1.0));
      let error = Some("no disk".into());
      Manifest { version: 1, state, started_at: 1000, error, ..Manifest::default() }
        .save(&dir)
        .unwrap();
      dir
    };
    let unfinished = left("unfinished", meeting::State::Interrupted);
    let failed = left("failed", meeting::State::Failed);

    let fake = FakeModels::new("hello there");
    let s = InProcess::start_in(home, &no_preview(), Some(&loud(30.0)), fake, &["parakeet-v3"]);
    let listed = |m: &Meetings| (m.unfinished.len(), m.failed.len());
    assert_eq!(listed(&s.first.status.meetings), (1, 1));
    fs::remove_dir_all(&unfinished).unwrap();
    assert!(s.handle.request(Request::FinishMeeting(unfinished)).is_err());
    fs::remove_dir_all(&failed).unwrap();
    s.update_where("none left", |u| listed(&u.status.meetings) == (0, 0));

    let gate = s.models.hold();
    let dir = record_meeting(&s, 1.5);
    s.update_where("transcribed", |u| u.status.meetings.transcribing.is_some());
    fs::remove_dir_all(&dir).unwrap();
    drop(gate);
    let done = s.update_where("ended", |u| u.status.meetings.transcribing.is_none());
    assert_eq!(done.status.meetings.failed, []);
  }

  /// Quit while a meeting records (the session dropped) stops it.
  #[test]
  fn quit_stops_the_meeting() {
    let s = meeting("session-meeting-quit", 10.0);
    let m = start_meeting(&s);
    thread::sleep(Duration::from_millis(500));
    let InProcess { home, _session: session, .. } = s;
    drop(session);
    let manifest = Manifest::load(&m.dir).unwrap();
    assert_eq!(manifest.state, meeting::State::Stopped);
    assert!(manifest.duration_ms >= 500, "{}", manifest.duration_ms);
    drop(home);
  }

  /// [a_meeting_survives_a_kill]'s child: a session in the home it is given records a meeting
  /// until it is killed, a minute at most.
  #[test]
  #[ignore = "a_meeting_survives_a_kill runs it"]
  fn meeting_child() {
    let Some(home) = std::env::var_os(CHILD).map(PathBuf::from) else { return };
    let config = Config {
      hub: Hub::at(home.join("hub")),
      loader: Arc::new(FakeModels::new("")),
      fake_mic: Some(home.join("mic.wav")),
      fake_system: Some(home.join("system.wav")),
      clock: Arc::new(Instant::now),
      home,
    };
    let session = Session::start(config, FakeOutput::default(), Box::new(|_| {})).unwrap();
    session.handle().request(Request::StartMeeting).unwrap();
    // Killed long before; one its test left ends by itself.
    thread::sleep(Duration::from_secs(60));
  }

  /// Killed while its text comes as it records, the meeting keeps the text as of its last save,
  /// and Finish goes on from there: each word once.
  #[test]
  fn a_meetings_text_survives_a_kill() {
    let home = TempDir::new("session-meeting-live-kill");
    let hub = Hub::at(home.path().join("hub"));
    for name in ["parakeet-v3", engine::detector().name, engine::diarizer().name] {
      download(&hub, name);
    }

    write_wav(&home.path().join("mic.wav"), &talk(60.0));
    let mut child = Command::new(std::env::current_exe().unwrap())
      .args(["session::tests::meeting_child", "--exact", "--ignored"])
      .env(CHILD, home.path())
      .stdout(Stdio::null())
      .stderr(Stdio::null())
      .spawn()
      .unwrap();
    let meetings = home.path().join(meeting::FOLDER);
    let dir = poll("the meeting", Duration::from_secs(20), || {
      fs::read_dir(&meetings).ok()?.next()?.ok().map(|e| e.path())
    });
    poll("its text saved", Duration::from_secs(30), || {
      Manifest::load(&dir).ok().filter(|m| m.tracks.me.done_ms > 0).map(drop)
    });
    child.kill().unwrap();
    child.wait().unwrap();
    assert!(!word_starts(&dir, Side::Me).is_empty());

    let s = InProcess::start_in(home, &no_preview(), None, FakeModels::new(""), &["parakeet-v3"]);
    assert_eq!(s.first.status.meetings.unfinished.len(), 1);
    s.handle.request(Request::FinishMeeting(dir.clone())).unwrap();
    transcribed(&dir);
    assert_eq!(word_starts(&dir, Side::Me), sound_starts(&dir, meeting::ME));
  }

  /// Killed while it records (SIGKILL, TerminateProcess) past a write of its manifest, the meeting
  /// is unfinished at the next start, its files readable and ending within a second of the kill;
  /// Finish makes it stopped. Also with no system audio, its file empty.
  #[test]
  fn a_meeting_survives_a_kill() {
    // Two children at once: one hears the system, the other nothing from it.
    let children = [true, false].map(|system| {
      let home = TempDir::new("session-meeting-kill");
      write_wav(&home.path().join("mic.wav"), &loud(30.0));
      if system {
        write_wav(&home.path().join("system.wav"), &loud(30.0));
      }

      let child = Command::new(std::env::current_exe().unwrap())
        .args(["session::tests::meeting_child", "--exact", "--ignored"])
        .env(CHILD, home.path())
        .stdout(Stdio::null())
        .stderr(Stdio::null())
        .spawn()
        .unwrap();
      let meetings = home.path().join(meeting::FOLDER);
      let dir = poll("the meeting", Duration::from_secs(20), || {
        fs::read_dir(&meetings).ok()?.next()?.ok().map(|e| e.path())
      });
      (system, home, child, dir)
    });
    thread::sleep(Duration::from_secs(12));
    for (system, home, mut child, dir) in children {
      child.kill().unwrap();
      let killed = now_ms();
      child.wait().unwrap();

      let s = InProcess::start_in(home, &Settings::default(), None, FakeModels::new(""), &[]);
      let dirs: Vec<_> = s.first.status.meetings.unfinished.iter().map(|u| &u.dir).collect();
      assert_eq!(dirs, [&dir]);
      let manifest = Manifest::load(&dir).unwrap();
      assert_eq!(manifest.state, meeting::State::Interrupted);
      for file in [meeting::ME, meeting::THEM] {
        let pcm = read_wav(&dir.join(file)).unwrap();
        if file == meeting::THEM && !system {
          assert_eq!(pcm.len(), 0, "nothing came");
          continue;
        }

        let end = manifest.started_at + pcm.len() as i64 * 1000 / i64::from(SAMPLE_RATE);
        let long = end - manifest.started_at;
        eprintln!("{file}: {long} ms, its end {:+} ms from the kill", end - killed);
        assert!((end - killed).abs() < 1000, "{file}: its end {:+} ms from the kill", end - killed);
      }

      s.handle.request(Request::FinishMeeting(dir.clone())).unwrap();
      assert_eq!(Manifest::load(&dir).unwrap().state, meeting::State::Stopped);
    }
  }
}
