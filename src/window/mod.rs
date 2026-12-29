// Copyright (c) vladkens | MIT License | https://github.com/vladkens/wavo-app

//! Wavo's one window: a sidebar with Dictations or Meetings, searched and grouped by day, and the
//! one selected at the right; the gear puts the settings there instead, as tabs ([Tab]). The
//! window shows a copy of the settings and the session's status, which the shell keeps current
//! ([Wavo::update]), and reaches the app only through [Shell]: tests run it in nimbo's harness with
//! a fake one.

mod advanced;
mod dictations;
mod general;
mod icons;
mod meetings;
mod models;
mod permissions;
#[cfg(test)]
mod tests;

use std::fmt::Display;
use std::path::{Path, PathBuf};
use std::rc::Rc;

use dictations::{Dictations, Panel};
use meetings::Meetings;
use models::Models;
pub use models::{Check, Download, Downloads, Export, Found, Import, Pick, Transfer, ready};
use nimbo::a11y::Role;
use nimbo::autostart::State as Autostart;
use nimbo::input_method::Status as InputMethod;
use nimbo::permissions::{Access as Grant, Pane};
use nimbo::system::Change;
use nimbo::{
  Align, Answer, App, Binding, BorderedProminentButtonStyle, BorderlessButtonStyle, ButtonRole,
  Command, Config, ContentMode, ControlSize, Cx, Dialog, Event, Icon, Id, Picker,
  PickerConfiguration, PickerStyle, Png, Shadow, Shortcut, Split, Style, Tag, TextStyle,
  ToolbarItemPlacement, Ui, alpha, grow, px, t,
};
use tracing::{info, warn};
use wavo::hub::{Hub, ModelInfo};

use self::general::Key;
pub use self::general::{bluetooth_only, mic_name, microphones, not_connected};
pub use self::models::pretty;
use crate::audio::{self, Playback};
use crate::history::History;
use crate::session::{self, NoModel, Request, Status};
use crate::settings::{STAR_ROUND, Settings, Star};
use crate::{engine, tiny, updater};

// MARK: Window

pub const WIDTH: f32 = 880.0;
pub const HEIGHT: f32 = 600.0;
/// The sidebar's share of the width, and its bounds.
const SIDE: f32 = 300.0 / WIDTH;
const SIDE_MIN: f32 = 240.0;
const SIDE_MAX: f32 = 400.0;
/// The detail's least width: a settings plate and its pop-ups.
const DETAIL_MIN: f32 = 440.0;

const CONFIRM: &str = "confirm";
const GEAR: &str = "gear";
const TOPICS: &str = "topics";
const TABS: &str = "tabs";
/// The sidebar's side inset: its switch, its search, its rows' selection; their text, a day's
/// head and the line under the list [ROW_X] further in. The page's.
const INSET: f32 = 12.0;
/// The star plate's id, and how many dictations come before it asks.
const STAR: &str = "star";
const STAR_AFTER: usize = 50;

/// The star plate's answers: Star on GitHub, Already Starred, its × to put it off.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum StarAnswer {
  GitHub,
  Starred,
  Later,
}
const ROW_X: f32 = 10.0;
const PAGE_X: f32 = 28.0;

/// What the sidebar lists.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Topic {
  Dictations,
  Meetings,
}

/// The settings' tabs: General, Models, Permissions, Advanced.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Tab {
  General,
  Models,
  Permissions,
  Advanced,
}

/// What the window opens on: a list, or a settings tab.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Page {
  Meetings,
  Settings(Tab),
  /// General with Check for Updates' popover open on what the update waits for.
  Updates,
}

fn topics() -> [Tag<'static, Topic>; 2] {
  [
    Tag::new(Topic::Dictations, t!("Dictations").as_str()),
    Tag::new(Topic::Meetings, t!("Meetings").as_str()),
  ]
}

/// The settings' tabs by their names.
const TAB_NAMES: [(Tab, nimbo::Localized); 4] = [
  (Tab::General, t!("General")),
  (Tab::Models, t!("Models")),
  (Tab::Permissions, t!("Permissions")),
  (Tab::Advanced, t!("Advanced")),
];

/// With `waits`, Permissions has [permissions::BANG], which [Tabs] draws as a warning.
fn tabs(waits: bool) -> [Tag<'static, Tab>; 4] {
  TAB_NAMES.map(|(tab, name)| match Tag::new(tab, name.as_str()) {
    tag if waits && tab == Tab::Permissions => tag.icon(permissions::BANG),
    tag => tag,
  })
}

/// One window, the toolbar unified with the title bar; it fits a 13-inch MacBook Air.
pub fn config() -> Config {
  let cfg = Config::new(crate::INFO.name(), WIDTH, HEIGHT).min_size(SIDE_MIN + DETAIL_MIN, 440.0);
  crate::app_config(cfg.unified())
}

/// What the system allows the app.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct Access {
  pub accessibility: bool,
  /// This Wavo asked for Accessibility: the person was sent to System Settings.
  pub asked: bool,
  /// Wavo's input method, which types with no Accessibility: `None` without one (off macOS, a
  /// binary outside the app's bundle).
  pub input_method: Option<InputMethod>,
  /// Accessibility is missing and only an administrator can allow it (macOS).
  pub needs_admin: bool,
  pub microphone: Grant,
  /// Recording other apps' sound, a meeting's "Them" (macOS).
  pub system_audio: Grant,
  /// Another app holds Secure Input: the hotkey goes through its backup path.
  pub secure_input: bool,
  /// Paste from Other Apps is not allowed: the clipboard can't be put back after a paste.
  pub clipboard_unread: bool,
}

/// What the window asks of the app. What takes a while runs off the main thread and comes back
/// through the `Wavo` method named.
pub trait Shell {
  fn edit(&self, _edit: Box<dyn FnOnce(&mut Settings) + Send>) {}
  /// The shortcut recorder records: the current hotkey is not matched meanwhile.
  fn pause_hotkey(&self, _paused: bool) {}
  fn devices(&self) -> Vec<audio::Device>;
  /// [audio::lid_closed], for Automatic's microphone.
  fn lid_closed(&self) -> bool {
    false
  }

  /// The keyboard layouts the person can switch to that type a language: its code and the
  /// layout's name (`ru`, `Russian – PC`); none where the system doesn't tell.
  fn keyboard_layouts(&self) -> Vec<(String, String)> {
    Vec::new()
  }

  fn access(&self) -> Access;
  /// The system's prompt while it can still ask ([Wavo::access_changed]), else its pane.
  fn allow(&self, _pane: Pane) {}
  /// Quits Wavo and opens it again.
  fn restart(&self) {}
  /// Installs the input method and asks macOS to allow it, its sheet in System Settings
  /// ([Wavo::access_changed] once answered).
  fn enable_typing(&self) {}
  /// A download that ends calls [Wavo::models_changed].
  fn download(&self, _model: &'static ModelInfo) {}
  fn cancel_download(&self, _name: &str) {}
  fn download_state(&self, name: &str) -> Option<Download>;
  /// The models downloading, or whose download failed; the custom ones stopped: a custom one is
  /// listed meanwhile.
  fn downloading(&self) -> Vec<&'static ModelInfo> {
    Vec::new()
  }

  /// Checks a Hugging Face link for Add Model, off the main thread: [Shell::check_state].
  fn check(&self, _link: String) {}
  fn check_state(&self) -> Option<Check> {
    None
  }

  /// Then [Wavo::models_changed].
  fn delete_model(&self, _model: &'static ModelInfo) {}
  /// A request to the session: a dictation's or a meeting's.
  fn history(&self, _req: Request) {}
  fn autostart(&self) -> Result<Autostart, String>;
  /// Then [Wavo::autostart_set].
  fn set_autostart(&self, _on: bool) {}
  /// Writes the history into the archive `file`, replacing it (the save panel asked):
  /// [Shell::export_state].
  fn export(&self, _file: PathBuf) {}
  fn export_state(&self) -> Option<Export>;
  /// Adds the dictations of the archive `file` the history does not have: [Shell::import_state].
  fn import(&self, _file: PathBuf) {}
  fn import_state(&self) -> Option<Import>;
  fn open_url(&self, _url: &str) {}
  /// Opens `file` in the system's app for it.
  fn open(&self, _file: &Path) {}
  fn reveal(&self, _dir: &Path) {}
  /// Plays `file` on the speakers until the [Playback] is dropped: [Wavo::played] once it has
  /// played to its end or could not play.
  fn play(&self, file: &Path) -> anyhow::Result<Playback>;
  /// This Mac has a Neural Engine wavo can use.
  fn has_neural_engine(&self) -> bool {
    false
  }

  /// The updater's state, `None` where the app doesn't update itself.
  fn update_state(&self) -> Option<updater::State> {
    None
  }

  /// A check the person asked for, its answer in Check for Updates' popover.
  fn check_updates(&self) {}
  /// That popover closed: the answer it showed goes.
  fn updates_closed(&self) {}
  /// What the person chose on General's update plate, as in the update's window.
  fn update(&self, _act: updater::Act) {}
  /// The About window, as the app menu's About Wavo opens it.
  fn about(&self) {}
  /// Why the desktop shows no tray icon (Linux without a StatusNotifierItem host); `None` where it
  /// shows one.
  fn no_tray(&self) -> Option<String> {
    None
  }
}

enum Delete {
  Models(Vec<&'static ModelInfo>),
  Entries(Vec<i64>),
  /// Every saved dictation.
  Saved,
  Meetings(Vec<PathBuf>),
}

/// A delete the dialog asks about.
struct Ask {
  title: String,
  message: String,
  delete: Delete,
}

struct Login {
  /// `Err` with the reason when unavailable.
  state: Result<Autostart, String>,
  /// Being set, to on or off: the switch shows it and waits.
  busy: Option<bool>,
  error: Option<String>,
}

pub struct Wavo {
  topic: Topic,
  /// The settings in place of the selected item.
  tab: Option<Tab>,
  settings: Settings,
  status: Status,
  shell: Box<dyn Shell>,
  hub: Hub,
  home: PathBuf,
  devices: Vec<audio::Device>,
  /// A laptop's lid is closed: its built-in microphone hears nothing ([audio::automatic]).
  lid_closed: bool,
  /// [Shell::keyboard_layouts].
  layouts: Vec<(String, String)>,
  found: Vec<Found>,
  pick: Pick,
  access: Access,
  login: Login,
  /// The shortcut recorder records: the hotkey is paused.
  recording: bool,
  /// The shortcut last recorded for this one is the other's: not taken, said until the next try.
  same_key: Option<Key>,
  ask: Option<Ask>,
  /// The file panel open: its answer goes to it.
  panel: Option<Panel>,
  /// The sidebar's share of the width.
  side: f32,
  dictations: Dictations,
  meetings: Meetings,
  models: Models,
  /// Permissions' field to try the shortcut in.
  tried: String,
  /// macOS's sheet after Permissions' Enable… for typing.
  sheet: permissions::Sheet,
  /// Back from System Settings, and Accessibility doesn't show: Permissions offers a restart.
  unseen: bool,
  /// Cmd-F: the search shown takes the focus in the next frame.
  find: bool,
  /// Check for Updates' popover is open.
  pub(super) updates: bool,
}

/// The window closed with Check for Updates' popover open: the popover closed too.
impl Drop for Wavo {
  fn drop(&mut self) {
    if self.updates {
      self.shell.updates_closed();
    }
  }
}

impl Wavo {
  /// `history`: the app's connection, `None` when it could not open.
  pub fn new(
    shell: Box<dyn Shell>,
    settings: Settings,
    hub: Hub,
    home: &Path,
    history: Option<Rc<History>>,
  ) -> Self {
    let access = shell.access();
    let in_memory =
      history.as_ref().map_or(settings.history_retention.in_memory(), |h| h.in_memory());
    let mut w = Self {
      topic: Topic::Dictations,
      tab: None,
      settings,
      status: Status::default(),
      shell,
      hub,
      home: home.to_owned(),
      devices: Vec::new(),
      lid_closed: false,
      updates: false,
      layouts: Vec::new(),
      found: Vec::new(),
      pick: Pick::default(),
      access,
      login: Login { state: Err(String::new()), busy: None, error: None },
      recording: false,
      same_key: None,
      ask: None,
      panel: None,
      side: SIDE,
      dictations: Dictations::new(history, in_memory),
      meetings: Meetings::new(home),
      models: Models::default(),
      tried: String::new(),
      sheet: permissions::Sheet::default(),
      unseen: false,
      find: false,
    };
    w.refresh();
    w.transfers_seen();
    w
  }

  /// Opens `page`: a list keeps its selection; a tab shows over it.
  pub fn show(&mut self, page: Page) {
    match page {
      Page::Meetings => (self.topic, self.tab) = (Topic::Meetings, None),
      Page::Settings(tab) => self.tab = Some(tab),
      Page::Updates => (self.tab, self.updates) = (Some(Tab::General), true),
    }
  }

  pub fn update(&mut self, settings: &Settings, status: &Status, history: u64) {
    let model = std::mem::replace(&mut self.settings, settings.clone()).model;
    if model != self.settings.model {
      self.repick();
    }

    // What changes the meetings on disk: not a transcription's percent.
    let meetings = |s: &Status| {
      let m = &s.meetings;
      let transcribing = m.transcribing.as_ref().map(|(dir, _)| dir.clone());
      let recording = s.meeting.as_ref().map(|m| m.dir.clone());
      (recording, m.unfinished.clone(), transcribing, m.failed.clone(), m.last.clone())
    };
    let changed = meetings(status) != meetings(&self.status);
    self.status = status.clone();
    if changed {
      self.meetings.changed();
    }

    // Record Meeting here: the meeting it started shows.
    if let Some(m) = status.meeting.as_ref().filter(|_| self.meetings.starting) {
      self.meetings.select_started(&m.dir);
    }

    self.dictations.revision(&self.home, status.in_memory, history);
  }

  /// Looks again at what the session does not push: when the window opens or comes to the front.
  pub fn refresh(&mut self) {
    self.devices = self.shell.devices();
    self.lid_closed = self.shell.lid_closed();
    self.layouts = self.shell.keyboard_layouts();
    self.access = self.shell.access();
    self.unseen = self.access.asked && !self.access.accessibility;
    self.login.state = self.shell.autostart();
    self.meetings.changed();
    self.models_changed();
  }

  pub fn access_changed(&mut self) {
    self.access = self.shell.access();
  }

  pub fn models_changed(&mut self) {
    self.found = ready(engine::downloaded(&self.hub), |name| self.shell.download_state(name));
    self.repick();
  }

  fn repick(&mut self) {
    self.pick = Pick::new(&self.hub, self.settings.model.as_deref(), &self.found);
  }

  /// Changes the settings here at once and in the session, which saves them.
  fn edit(&mut self, edit: impl Fn(&mut Settings) + Send + 'static) {
    edit(&mut self.settings);
    self.repick();
    self.shell.edit(Box::new(move |s| edit(s)));
  }

  fn active(&self) -> Option<&Found> {
    self.found.get(self.pick.active?)
  }

  /// wavo's model chosen in the settings, on disk or not; a custom one while on disk or
  /// downloading.
  fn chosen_model(&self) -> Option<&'static ModelInfo> {
    let chosen = self.settings.model.as_deref()?;
    let custom = || self.customs().into_iter().find(|m| m.name == chosen);
    engine::lookup(chosen).ok().or_else(custom)
  }

  fn chosen(&self) -> Option<&'static str> {
    self.chosen_model().map(|m| m.name)
  }

  /// The model the engine has loaded while a dictation or a transcription again runs: it goes on
  /// with it after a switch to another.
  fn busy(&self, m: &ModelInfo) -> bool {
    let s = &self.status;
    let working = s.state != session::Phase::Idle
      || !s.retranscribing.is_empty()
      || matches!(s.engine.phase, engine::Phase::Loading | engine::Phase::Running);
    // The engine names it by its file's name: a custom model's may be in a folder.
    let file = if tiny::is(m) { format!("{}.gz", tiny::stem(m)) } else { m.file() };
    let stem = Path::new(&file).file_stem().and_then(|f| f.to_str());
    working && s.engine.model.as_deref().is_some_and(|l| stem == Some(l))
  }

  /// The model stays on disk: it transcribes now, or is [busy](Self::busy).
  fn in_use(&self, m: &ModelInfo) -> bool {
    self.dictates(m) || self.busy(m)
  }

  /// Dictations go to the model: it is the Model, or a keyboard layout's language's.
  fn dictates(&self, m: &ModelInfo) -> bool {
    self.active().is_some_and(|f| f.0.name == m.name) || self.keyboard_row(m)
  }

  /// A keyboard layout's language's row names the model.
  fn keyboard_row(&self, m: &ModelInfo) -> bool {
    let keyboard = self.settings.follows_keyboard().then_some(&self.settings.keyboard_models);
    keyboard.is_some_and(|rows| rows.values().flatten().any(|v| models::names(v, m)))
  }

  /// The model dictates as chosen: one transcribing in place of a chosen one gone can be chosen.
  fn chosen_in_use(&self, m: &ModelInfo) -> bool {
    let active = self.active().is_some_and(|f| f.0.name == m.name) && self.pick.gone().is_none();
    active || self.keyboard_row(m)
  }

  /// Some model transcribes: the chosen one, or the first downloaded in its place.
  fn transcribes(&self) -> bool {
    self.pick.active.is_some() || self.pick.other.as_ref().is_some_and(|o| o.1)
  }

  /// Why the model does not transcribe as chosen.
  fn model_note(&self) -> Option<String> {
    if let Some(gone) = self.pick.gone() {
      let downloading = self.shell.download_state(gone).is_some();
      let chosen = models::shown(gone);
      return Some(match self.active().map(|f| models::pretty(f.0)) {
        Some(model) if downloading => {
          t!("{chosen} is downloading: {model} transcribes until then.", chosen, model)
        }
        Some(model) => t!("{chosen} is not on disk: {model} transcribes instead.", chosen, model),
        None if engine::lookup(gone).is_ok() => {
          t!("{chosen} is not on disk: download it again in Models.", chosen)
        }
        // A custom model or a file of its own: Models has no row for it.
        None => t!("{chosen} is not on disk: download a model in Models.", chosen),
      });
    }

    match &self.status.no_model {
      Some(e @ NoModel::LoadFailed { .. }) => Some(format!("{e}.")),
      _ => None,
    }
  }

  fn confirm(&mut self, ui: &mut Ui) {
    let Some(ask) = &self.ask else { return };
    let mut open = true;
    let d = Dialog::new(&ask.title).message(&ask.message);
    let d = d.button(t!("Delete").as_str(), ButtonRole::Destructive);
    let answer = d.show(ui.id(CONFIRM), &mut open);
    if open {
      return;
    }

    let ask = self.ask.take().unwrap();
    if !matches!(answer, Some(Answer::Action)) {
      return;
    }

    match ask.delete {
      Delete::Models(models) => {
        for m in models {
          // In use since the dialog opened, by a switch elsewhere, it stays.
          if self.in_use(m) {
            info!("window: keep model {}, in use", m.name);
            continue;
          }

          info!("window: delete model {}", m.name);
          self.shell.delete_model(m);
        }

        self.models.deselect();
      }
      Delete::Entries(ids) => self.shell.history(Request::Delete(ids)),
      Delete::Saved => self.shell.history(Request::DeleteSaved),
      Delete::Meetings(dirs) => {
        for dir in dirs {
          self.shell.history(Request::DeleteMeeting(dir));
        }
      }
    }
  }

  /// A request the session refused: said at the right with the dictation or the meeting it was
  /// about, under the list when it was about several.
  pub fn history_failed(&mut self, req: Request, error: &str) {
    let what = match &req {
      Request::Delete(ids) if ids.len() > 1 => t!("Could not delete the dictations"),
      Request::Delete(_) => t!("Could not delete the dictation"),
      Request::Retranscribe(..) => t!("Could not transcribe it again"),
      Request::Restore(_) => t!("Could not put the previous text back"),
      Request::DeleteSaved => t!("Could not delete the dictations"),
      Request::StartMeeting => t!("Could not start recording"),
      Request::StopMeeting => t!("Could not stop the recording"),
      Request::PauseMic(true) => t!("Could not pause your microphone"),
      Request::PauseMic(false) => t!("Could not turn your microphone back on"),
      Request::FinishMeeting(_) => t!("Could not finish the meeting"),
      Request::DeleteMeeting(_) => t!("Could not delete the meeting"),
      Request::RetryMeeting(..) => t!("Could not transcribe the meeting again"),
      _ => return,
    };
    let said = format!("{what}: {error}");
    match req {
      Request::Retranscribe(id, _) | Request::Restore(id) => self.dictations.failed(id, said),
      Request::Delete(ids) if ids.len() == 1 => self.dictations.failed(ids[0], said),
      Request::StopMeeting | Request::PauseMic(_) => match self.status.meeting.as_ref() {
        Some(m) => self.meetings.failed(m.dir.clone(), said),
        None => self.meetings.said = Some(said),
      },
      Request::StartMeeting => {
        self.meetings.starting = false;
        self.meetings.said = Some(said);
      }
      Request::FinishMeeting(dir) | Request::DeleteMeeting(dir) | Request::RetryMeeting(dir, _) => {
        self.meetings.failed(dir, said)
      }
      _ => self.dictations.said = Some(said),
    }
  }

  /// A request the session did: a meeting's folder that changed is read again, though the
  /// session's status may not say so.
  pub fn history_done(&mut self, req: &Request) {
    if let Request::FinishMeeting(_) | Request::DeleteMeeting(_) | Request::RetryMeeting(..) = req {
      self.meetings.changed();
    }
  }

  /// [Shell::set_autostart] to `on` ended: the system's state after it, or why not.
  pub fn autostart_set(&mut self, on: bool, result: Result<Autostart, String>) {
    self.login.busy = None;
    match result {
      Ok(state) => {
        self.login.state = Ok(state);
        self.settings.autostart = on;
      }
      Err(e) => {
        warn!("launch at login {}: {e}", if on { "on" } else { "off" });
        let error = match on {
          true => t!("Couldn’t turn it on: {e}", e),
          false => t!("Couldn’t turn it off: {e}", e),
        };
        self.login.error = Some(error);
      }
    }
  }

  /// The recording playing ended, or could not play ([Shell::play]).
  pub fn played(&mut self) {
    self.dictations.played();
  }
}

/// Cmd-, opens the settings, as in every Mac app; Cmd-F finds in the list shown, or in Models.
const KEYS: &[Binding] = &[
  Binding::new(Shortcut::char(',').cmd(), Command::Action(SETTINGS)),
  Binding::new(Shortcut::char('f').cmd(), Command::Action(FIND)),
];
const SETTINGS: &str = "settings";
const FIND: &str = "find";

impl App for Wavo {
  fn keymap(&self) -> &[Binding] {
    KEYS
  }

  fn view(&mut self, ui: &mut Ui) {
    let (t, bar) = (ui.theme(), ui.toolbar_height());
    ui.col(Style::new().w(grow()).h(grow()).bg(t.bg()), |ui| {
      let mut side = self.side;
      let split = Split::navigation().ratio(&mut side).min(SIDE_MIN, DETAIL_MIN);
      split.max(SIDE_MAX, f32::INFINITY).show(ui.id("split"), |ui, pane| match pane {
        0 => self.sidebar(ui, bar),
        _ => self.detail(ui, bar),
      });
      self.side = side;
    });
    self.confirm(ui);

    // Also when the recorder lost its focus with the page, or the window lost the keys.
    let recorder = ["hotkey", "insert-hotkey"].into_iter().any(|id| ui.focused(Id::of(id)));
    let recording = recorder && ui.window_focused();
    if recording != self.recording {
      if recording {
        self.same_key = None;
      }

      self.recording = recording;
      self.shell.pause_hotkey(recording);
    }
  }

  /// The file Export's or Import's panel picked; the microphones or the lid changed: read again
  /// for the Microphone row; back in front, from another app (System Settings, where a permission
  /// was given): [Wavo::refresh]; Cmd-, opens the settings, on General unless they show; Escape
  /// that nothing used goes back from them; Cmd-F focuses the search shown.
  fn event(&mut self, _cx: &mut Cx, ev: &Event) -> bool {
    match ev {
      Event::Focus(true) => {
        self.refresh();
        true
      }
      Event::Command(Command::Action(SETTINGS)) => {
        self.tab.get_or_insert(Tab::General);
        true
      }
      // Escape that nothing focused used: from the settings back to the list.
      Event::Command(Command::Cancel) => self.tab.take().is_some(),
      Event::Command(Command::Action(FIND)) => {
        self.find = true;
        true
      }
      Event::System(Change::AudioInputs | Change::DefaultInput) => {
        self.devices = self.shell.devices();
        true
      }
      Event::System(Change::Lid) => {
        self.lid_closed = self.shell.lid_closed();
        true
      }
      Event::System(Change::InputSource) => {
        let layouts = self.shell.keyboard_layouts();
        std::mem::replace(&mut self.layouts, layouts) != self.layouts
      }
      Event::FileDialog(answer) => {
        match (self.panel.take(), answer.as_slice()) {
          // GNOME's save panel adds no extension: Import's *.zip would not show it.
          (Some(Panel::Export), [file]) => self.shell.export(dictations::with_zip(file)),
          (Some(Panel::Import), [file]) => self.shell.import(file.clone()),
          _ => {}
        }

        true
      }
      _ => false,
    }
  }
}

// MARK: Sidebar

/// wavo's wordmark in the sidebar's bar, at twice its widest ([LOGO_H] high).
const LOGO: Png = Png::new(include_bytes!("../../assets/logo.png")).side(190);
const LOGO_ID: &str = "logo";
const LOGO_BAR: &str = "logo-bar";

/// The wordmark's height where the bar has room, in line with the window's buttons and the gear
/// as Zoom's is: lower, in proportion, where it hasn't.
const LOGO_H: f32 = 20.0;

/// wavo's wordmark in the sidebar's bar, `bar` high: centred between the window's buttons and
/// the gear, at its start where there are none (off macOS, in full screen); smaller where they
/// leave less room, never under them. The same in Wavo Dev.
fn logo(ui: &mut Ui, bar: f32) {
  let t = ui.theme();
  // The gear: its tile, 8 from the divider as a sidebar's toolbar puts it, and a gap.
  let gap = 8.0;
  let right = 8.0 + t.sizes().control_h() + 8.0 + gap;
  let buttons = ui.titlebar().and_then(|b| b.buttons);
  let (left, align) = match buttons {
    Some(b) => (b.x + b.w + gap, Align::Center),
    None => (INSET, Align::Start),
  };

  // As high as the room between them lets it be, in its own proportions.
  let (w, h, _) = LOGO.rgba();
  let ratio = w as f32 / h as f32;
  let id = Id::of(LOGO_BAR);
  ui.settle(id);
  let room = ui.rect(id).map_or(LOGO_H * ratio, |r| r.w - left - right).max(0.0);
  let h = LOGO_H.min((room / ratio).floor());
  // Clipped so that the sidebar's least width isn't the wordmark's: sized to the room, it shows
  // whole.
  let row = Style::new().w(grow()).h(px(bar)).pads([0.0, right, 0.0, left]).clip();
  ui.with_id(id).row(row.align(align, Align::Center), |ui| {
    ui.a11y_label(crate::RELEASE.name()).a11y(Id::of(LOGO_ID), Role::StaticText);
    // Whole in its box, whichever pixels the box's edges snap to.
    let ui = ui.aspect_ratio(ContentMode::Fit).id(LOGO_ID);
    ui.image(LOGO, Style::new().w(px(h * ratio)).h(px(h)));
  });
}

impl Wavo {
  /// Whether the sidebar's selection is in the accent: the window is key, the item shows (not
  /// the settings), and the focus is on the sidebar (its list, search, buttons, their menus) or
  /// nowhere, not in the item's pane. Typing a search keeps it.
  fn sidebar_lit(&self, ui: &Ui) -> bool {
    let side = [dictations::LIST, dictations::SEARCH, meetings::LIST, meetings::SEARCH];
    let side = [&side[..], &[GEAR, TOPICS, "dictations-more", "meetings-more"]].concat();
    self.tab.is_none() && dictations::lit(ui, &side, true)
  }

  /// An update waits for the person: one to install, or one that failed to; the gear has a dot
  /// till it's done, as Chrome's menu, and General shows it on its plate.
  fn update_waits(&self) -> bool {
    use updater::State as U;
    matches!(
      self.shell.update_state(),
      Some(U::Available(_) | U::Failed(Some(_), _) | U::Relaunched(_))
    )
  }

  /// The gear at the sidebar's edge of the bar, the topics, the search and the list.
  fn sidebar(&mut self, ui: &mut Ui, bar: f32) {
    if std::mem::take(&mut self.find) {
      let search = match (self.tab, self.topic) {
        (Some(Tab::Models), _) => models::SEARCH,
        (_, Topic::Dictations) => dictations::SEARCH,
        (_, Topic::Meetings) => meetings::SEARCH,
      };
      ui.focus(Some(Id::of(search)));
    }

    let t = ui.theme();
    ui.col(Style::new().w(grow()).h(grow()).bg(t.panel()), |ui| {
      ui.toolbar(|ui| {
        ui.toolbar_item(ToolbarItemPlacement::Navigation, |ui| {
          let on = self.tab.is_some();
          let tip = if on { t!("Close Settings") } else { t!("Settings") };
          let ui = ui.help(&tip).a11y_label(&t!("Settings")).id(GEAR);
          let r = icons::badged_button(ui, Icon::GEAR, self.update_waits());
          if r.clicked {
            self.tab = if on { None } else { Some(Tab::General) };
          }
        });
      });
      logo(ui, bar);

      let pads = Style::new().w(grow()).pads([0.0, INSET, 8.0, INSET]);
      // The settings stay: a row picked, Escape or the gear closes them.
      ui.col(pads, |ui| {
        let ui = ui.picker_style(&Segments).a11y_label(&t!("Show")).id(TOPICS);
        ui.picker(&mut self.topic, &topics())
      });

      self.star_plate(ui);
      match self.topic {
        Topic::Dictations => self.dictation_list(ui),
        Topic::Meetings => self.meeting_list(ui),
      }
    });
  }

  /// Once Wavo has been of use since [Settings::star_since], 50 dictations or a meeting's
  /// transcript: a star on GitHub asked for, under the topics. Star on GitHub opens the
  /// repository; it and Already Starred put the plate away for good, its × until a later
  /// [STAR_ROUND].
  fn star_plate(&mut self, ui: &mut Ui) {
    self.dictations.star_since = self.settings.star_since;
    let Some(since) = self.settings.star_since.filter(|_| self.settings.star_due()) else {
      return;
    };

    let used = self.dictations.since_star >= STAR_AFTER;
    if !(used || self.meetings.transcribed(since)) {
      return;
    }

    let t = ui.theme();
    let name = crate::INFO.name();
    let mut answer = None;
    let pads = Style::new().w(grow()).pads([0.0, INSET, 8.0, INSET]);
    ui.col(pads, |ui| {
      let plate = Style::new().w(grow()).pads([10.0, 8.0, 12.0, 12.0]).gap(4.0).radius(10.0);
      ui.id(STAR).col(plate.bg(alpha(t.text(), 0.05)), |ui| {
        ui.row(Style::new().w(grow()).align(Align::Start, Align::Center), |ui| {
          let title = TextStyle::new(t.bold().size(13.0), t.text()).line_limit(2);
          ui.col(Style::new().w(grow()), |ui| ui.text(&t!("Enjoying {name}?", name), title));
          let ui = ui.help(&t!("Not Now")).a11y_label(&t!("Not Now")).id((STAR, "close"));
          if icons::icon_button(ui, Icon::X).clicked {
            answer = Some(StarAnswer::Later);
          }
        });
        ui.text(t!("A star on GitHub helps others find it."), t.body().color(t.secondary()));
        // Already Starred quiet beside it, the rarer answer.
        let buttons = Style::new().w(grow()).pads([6.0, 0.0, 0.0, 0.0]).gap(4.0);
        ui.control_size(ControlSize::Small).row(buttons.align(Align::Start, Align::Center), |ui| {
          let github = ui.button_style(&BorderedProminentButtonStyle).id((STAR, "github"));
          if github.button(t!("Star on GitHub").as_str()).clicked {
            answer = Some(StarAnswer::GitHub);
          }

          let starred = ui.button_style(&BorderlessButtonStyle).id((STAR, "starred"));
          if starred.button(t!("Already Starred").as_str()).clicked {
            answer = Some(StarAnswer::Starred);
          }
        });
      });
    });
    let Some(answer) = answer else { return };
    info!("star plate: {answer:?}");
    if answer == StarAnswer::GitHub {
      self.shell.open_url(general::SOURCE);
    }

    // Put off: counted again from the first start of a later round.
    self.edit(move |s| match answer {
      StarAnswer::Later => (s.star, s.star_since) = (Some(Star::Later(STAR_ROUND)), None),
      StarAnswer::GitHub | StarAnswer::Starred => s.star = Some(Star::Starred),
    });
  }

  /// The settings in place of the list's item, or the item.
  fn detail(&mut self, ui: &mut Ui, bar: f32) {
    ui.col(Style::new().w(grow()).h(grow()).pads([bar, 0.0, 0.0, 0.0]), |ui| {
      match (self.tab, self.topic) {
        (Some(tab), _) => self.settings_page(ui, tab),
        (None, Topic::Dictations) => self.dictation_page(ui),
        (None, Topic::Meetings) => self.meeting_page(ui),
      }
    });
  }

  /// The tabs in the bar's middle over the tab's page, each as wide as its name with room either
  /// side, less room as the page narrows: "Дополнительно" and "Berechtigungen" fit in the
  /// narrowest window.
  fn settings_page(&mut self, ui: &mut Ui, tab: Tab) {
    let t = ui.theme();
    let names: f32 = TAB_NAMES.iter().map(|n| ui.measure(n.1.as_str(), tab_text(&t))).sum();
    let n = TAB_NAMES.len() as f32;
    let waits = self.permissions_wait();
    let mark = if waits { TAB_MARK + TAB_MARK_GAP } else { 0.0 };
    let wide = names + mark + 2.0 * n * TAB_PAD + TAB_FRAME * (n + 1.0);
    let w = ui.size().w;
    let room = w - (self.side * w).clamp(SIDE_MIN, SIDE_MAX) - 2.0 * PAGE_X;
    let mut cur = tab;
    ui.toolbar(|ui| {
      ui.toolbar_item(ToolbarItemPlacement::Principal, |ui| {
        ui.col(Style::new().w(px(wide.min(room))), |ui| {
          ui.picker_style(&Tabs).a11y_label(&t!("Settings")).id(TABS).picker(&mut cur, &tabs(waits))
        });
      });
    });
    self.tab = Some(cur);
    // The foot stays under every page, which scrolls over it.
    ui.col(Style::new().w(grow()).h(grow()).min_h(0.0), |ui| match cur {
      Tab::General => self.general(ui),
      Tab::Models => self.models(ui),
      Tab::Permissions => self.permissions(ui),
      Tab::Advanced => self.advanced(ui),
    });
    self.foot(ui);
  }
}

// MARK: Segments

/// The sidebar's and the settings' switch, as macOS 26's segmented control in a sidebar: a grey
/// track, the chosen segment raised on it, every segment as wide, the whole width. A third topic
/// (Files) fits as it is.
struct Segments;

impl PickerStyle for Segments {
  fn make_body(&self, ui: &mut Ui<'_>, mut c: PickerConfiguration<'_>) {
    let t = ui.theme();
    let b = c.segments(ui);
    let dark = t.scheme().is_dark();
    let ink = if dark { [1.0; 4] } else { [0.0, 0.0, 0.0, 1.0] };
    let track = alpha(ink, if dark { 0.1 } else { 0.06 });
    let thumb = if dark { [0.39, 0.39, 0.4, 1.0] } else { [1.0; 4] };
    let shadow = Shadow::new(1.0, 2.0, alpha([0.0, 0.0, 0.0, 1.0], 0.14));
    let frame = Style::new().w(grow()).h(px(28.0)).pad(2.0).gap(2.0).radius(7.0).bg(track);
    let (n, sel) = (c.len(), c.selection());
    let text = TextStyle::new(t.font().size(12.5).weight(nimbo::Weight::Medium), t.text()).nowrap();
    ui.row(frame, |ui| {
      for i in 0..n {
        let on = sel == Some(i);
        let s = Style::new().w(grow()).h(grow()).radius(5.0).center();
        let s = if on { s.bg(thumb).shadow(shadow).border(0.5, alpha(ink, 0.12)) } else { s };
        ui.with_id(c.item_id(i)).row(b.pointer(s), |ui| ui.text(c.label(i), text));
      }
    });
  }
}

/// The settings' tabs: [Segments]' look, each segment as wide as its name with [TAB_PAD] either
/// side, as a segmented control in a toolbar; narrower, each gives way by its share.
struct Tabs;

/// The track's inset round the segments, and the gap between them.
const TAB_FRAME: f32 = 2.0;
const TAB_PAD: f32 = 14.0;
/// The warning after a tab's name, and the gap before it.
const TAB_MARK: f32 = 14.0;
const TAB_MARK_GAP: f32 = 5.0;

fn tab_text(t: &nimbo::Theme) -> TextStyle {
  TextStyle::new(t.font().size(12.5).weight(nimbo::Weight::Medium), t.text()).nowrap()
}

impl PickerStyle for Tabs {
  fn make_body(&self, ui: &mut Ui<'_>, mut c: PickerConfiguration<'_>) {
    let t = ui.theme();
    let b = c.segments(ui);
    let dark = t.scheme().is_dark();
    let ink = if dark { [1.0; 4] } else { [0.0, 0.0, 0.0, 1.0] };
    let track = alpha(ink, if dark { 0.1 } else { 0.06 });
    let thumb = if dark { [0.39, 0.39, 0.4, 1.0] } else { [1.0; 4] };
    let shadow = Shadow::new(1.0, 2.0, alpha([0.0, 0.0, 0.0, 1.0], 0.14));
    let frame = Style::new().w(grow()).h(px(28.0)).pad(TAB_FRAME).gap(TAB_FRAME).radius(7.0);
    let (n, sel, text) = (c.len(), c.selection(), tab_text(&t));
    ui.row(frame.bg(track), |ui| {
      for i in 0..n {
        let on = sel == Some(i);
        let icon = c.icon(i);
        let mark = icon.map_or(0.0, |_| TAB_MARK + TAB_MARK_GAP);
        let share = ui.measure(c.label(i), text) + mark + 2.0 * TAB_PAD;
        let s = Style::new().w(nimbo::Dim::Grow(share)).h(grow()).radius(5.0).center();
        let s = s.gap(TAB_MARK_GAP);
        let s = if on { s.bg(thumb).shadow(shadow).border(0.5, alpha(ink, 0.12)) } else { s };
        if icon.is_some()
          && let Some(a) = ui.a11y_of(c.item_id(i))
        {
          a.description(&t!("Needs your attention"));
        }

        ui.with_id(c.item_id(i)).row(b.pointer(s), |ui| {
          ui.text(c.label(i), text);
          if let Some(icon) = icon {
            let s = Style::new().w(px(TAB_MARK)).h(px(TAB_MARK)).radius(TAB_MARK / 2.0).center();
            ui.col(s.bg(t.warning()), |ui| ui.icon(icon.stroke(2.8), 9.0, [1.0; 4]));
          }
        });
      }
    });
  }
}

// MARK: Rows

/// What a row's mark says ([marked]).
enum Mark<'s> {
  None,
  /// An ⓘ: what one line can't explain.
  Info(&'s str),
  /// What is wrong with the setting, in the ⓘ's place.
  Warning(&'s str),
}

/// A row's label: `name`, then its mark with its tip, as `id` when given.
fn marked<'s>(
  name: impl Display + 's,
  mark: Mark<'s>,
  id: Option<Id>,
) -> impl FnOnce(&mut Ui, TextStyle) + 's {
  move |ui: &mut Ui, s: TextStyle| {
    ui.text(name, s);
    let help = |ui: &mut Ui, tip: &str| match id {
      Some(id) => _ = ui.help(tip).with_id(id),
      None => _ = ui.help(tip),
    };
    match mark {
      Mark::None => {}
      Mark::Info(tip) => {
        help(ui, tip);
        ui.info_button();
      }
      Mark::Warning(tip) => {
        help(ui, tip);
        ui.warning_button();
      }
    }
  }
}

/// A picker of `labels`, item `at` the current one, a divider after each of `lines`: the item
/// picked, when it is another.
fn pick(ui: &mut Ui, id: &str, labels: &[String], at: usize, lines: &[usize]) -> Option<usize> {
  let mut cur = at;
  let mut p = Picker::new(&mut cur);
  for (i, label) in labels.iter().enumerate() {
    p = p.option(i, label);
    if lines.contains(&i) {
      p = p.divider();
    }
  }

  p.show(ui.id(id)).changed.then_some(cur)
}
