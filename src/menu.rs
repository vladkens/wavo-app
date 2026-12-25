// Copyright (c) vladkens | MIT License | https://github.com/vladkens/wavo-app

//! The menu bar icon and menu: Open Wavo with the version, the hotkey and the state, which opens
//! the window; the warnings, most opening where they are fixed, and an update found or going on;
//! Record Meeting, or the meeting's time, Stop Recording and Pause My Microphone; Copy Last
//! Dictation, the microphone and the model; Quit Wavo. Dictating is the key's; the dictations, the
//! meetings and the settings are the window's.

use std::time::Duration;

use nimbo::tray::TrayIcon;
use nimbo::{Hotkey, Item, Localized, Menu, Shortcut, t};

use crate::audio::{Auto, Device, Microphone};
use crate::engine::Phase as EnginePhase;
use crate::history::{local_time, now_ms};
use crate::meeting::Failed;
use crate::session::{MeetingStatus, NoModel, Outcome, Phase, Status};
use crate::updater::{self, State};
use crate::window::{
  Found, Pick, bluetooth_only, mic_name, microphones as mic_choices, not_connected, pretty,
};

/// A model on a GPU emulated on the CPU; wavo's whole warning is in the log.
pub const SOFTWARE_GPU: Localized = t!("Slow transcription: install the GPU's driver");

/// What the tray menu's items do ([crate::app] runs them); the notes do nothing.
#[derive(Clone, Debug, PartialEq)]
pub enum Action {
  Warning(Warn),
  CopyLast,
  /// A microphone, by its place among the choices ([mic_choices]).
  Mic(usize),
  MicNote,
  /// A downloaded model, by name.
  Model(&'static str),
  /// The model chosen, not among those downloaded.
  ModelChosen,
  NoModels,
  /// All Models…: the window's Models.
  Models,
  RecordMeeting,
  StopMeeting,
  /// Pause My Microphone turned on, or off again; also `wavo-app meeting pause-mic` and
  /// `resume-mic`: "Me" records silence, or the microphone again.
  PauseMic(bool),
  /// How long the meeting has been recording: opens it in the window.
  MeetingTime,
  /// How far the meeting's transcription is.
  MeetingNote,
  /// The window: `Open Wavo v0.5.0 · ⌥Space · Recording…`.
  Open,
  /// The update's row under the warnings while it has news: it opens the update's window.
  Update,
  Quit,
}

/// What a warning is about: a click opens where it is fixed.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Warn {
  Accessibility,
  /// The input method isn't enabled and nothing pastes: macOS.
  Typing,
  Hotkey,
  HotkeyPortal,
  PastePortal,
  Microphone,
  /// A meeting records and the system's audio is not allowed: macOS.
  SystemAudio,
  Clipboard,
  SecureInput,
  Download,
  Model,
  /// A meeting Wavo died recording, by its place among the unfinished ones: a click asks what to
  /// do with it.
  Unfinished(usize),
  /// A meeting whose transcription failed, by its place among those: a click asks what to do with
  /// it.
  FailedMeeting(usize),
  /// A stopped meeting waits for a model of meetings to download: a click shows its download.
  Waits,
  /// The engine's, the last dictation's or the meeting's: nothing to click.
  Status,
}

// MARK: Icon

// Wavo Dev's "w" is outlined (`assets/status-icon/dev/`), to tell the two apps apart.
#[cfg(not(wavo_dev))]
macro_rules! status_icon {
  ($name:literal) => {
    include_str!(concat!("../assets/status-icon/", $name, ".svg"))
  };
}

#[cfg(wavo_dev)]
macro_rules! status_icon {
  ($name:literal) => {
    include_str!(concat!("../assets/status-icon/dev/", $name, ".svg"))
  };
}

/// The app icon's wave-"w" (`assets/status-icon/`); a state cuts a disc with a letter out of its
/// right arm: R recording, T transcribing, ! needs attention; a solid dot while a meeting records.
/// A template the OS draws at every scale, but a meeting's dot: red, as macOS's own recording
/// marks, and still (its SVG's own fill).
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Icon {
  Idle,
  Recording,
  Transcribing,
  Warning,
  Meeting,
}

impl Icon {
  pub fn tray(self) -> TrayIcon {
    let svg = match self {
      Icon::Idle => status_icon!("idle"),
      Icon::Recording => status_icon!("recording"),
      Icon::Transcribing => status_icon!("transcribing"),
      Icon::Warning => status_icon!("warning"),
      Icon::Meeting => status_icon!("meeting"),
    };
    TrayIcon::from_svg(svg).expect("the status icons are tested")
  }

  /// The tooltip, also what accessibility says.
  pub fn description(self) -> String {
    let name = crate::INFO.name();
    match self {
      Icon::Idle => name.into(),
      Icon::Recording => t!("{name} — recording", name),
      Icon::Transcribing => t!("{name} — transcribing", name),
      Icon::Warning => t!("{name} — needs attention", name),
      Icon::Meeting => t!("{name} — recording a meeting", name),
    }
  }
}

/// The phase, else a meeting recording, else a warning with any: a recording always shows.
pub fn icon(status: &Status, warnings: &[Warning]) -> Icon {
  match status.state {
    Phase::Recording => Icon::Recording,
    Phase::Transcribing => Icon::Transcribing,
    Phase::Idle if status.meeting.is_some() => Icon::Meeting,
    Phase::Idle if warnings.is_empty() => Icon::Idle,
    Phase::Idle => Icon::Warning,
  }
}

// MARK: Warnings

/// What the system lets the app do, as the app last looked.
#[derive(Debug, Clone, Default)]
pub struct System {
  /// Accessibility is allowed, or not needed.
  pub accessibility: bool,
  /// The input method can type, but isn't enabled, and nothing pastes: the dictations reach no
  /// field (macOS).
  pub no_typing: bool,
  /// The hotkey does not parse, or the OS refused it.
  pub hotkey_error: Option<String>,
  /// The hotkey waits for the person to let the desktop's portal ask them (Wayland).
  pub hotkey_portal: bool,
  /// The paste waits for the person to let the desktop's RemoteDesktop portal ask them (Wayland).
  pub paste_portal: bool,
  pub no_microphone: bool,
  /// A meeting records without the system's audio, which the person did not allow (macOS).
  pub no_system_audio: bool,
  /// The paste restores the clipboard, which the app may not read (Paste from Other Apps).
  pub clipboard_unread: bool,
  pub secure_input: bool,
}

/// `action`: a click opens where it is fixed.
#[derive(Debug, Clone, PartialEq)]
pub struct Warning {
  pub id: Warn,
  pub text: String,
  pub action: bool,
}

pub fn warnings(system: &System, hotkey: &str, status: &Status) -> Vec<Warning> {
  let mut list = Vec::new();
  let mut add = |id, text: String, action| list.push(Warning { id, text, action });
  if !system.accessibility {
    add(Warn::Accessibility, t!("Allow Accessibility…").to_string(), true);
  }

  if system.no_typing {
    add(Warn::Typing, t!("Allow Typing into Other Apps…").to_string(), true);
  }

  if let Some(e) = &system.hotkey_error {
    // As the platform names its keys (Ctrl+Alt+K, not the stored ctrl+option+k); a click opens
    // General, where it changes.
    let label = Hotkey::parse(hotkey).map_or_else(|_| hotkey.to_owned(), |h| h.label());
    add(Warn::Hotkey, t!("The hotkey “{label}” does not work: {e}", label, e), true);
  }

  if system.hotkey_portal {
    add(Warn::HotkeyPortal, t!("Allow the Hotkey…").to_string(), true);
  }

  if system.paste_portal {
    add(Warn::PastePortal, t!("Allow Paste…").to_string(), true);
  }

  if system.no_microphone {
    add(Warn::Microphone, t!("Allow Microphone…").to_string(), true);
  }

  if system.no_system_audio {
    add(Warn::SystemAudio, t!("Allow System Audio…").to_string(), true);
  }

  if system.clipboard_unread {
    add(Warn::Clipboard, t!("Allow Paste…").to_string(), true);
  }

  if system.secure_input {
    add(Warn::SecureInput, t!("Secure Input is on…").to_string(), true);
  }

  match &status.no_model {
    Some(NoModel::NoneDownloaded) => {
      add(Warn::Download, t!("Download a Speech Model…").to_string(), true)
    }
    Some(NoModel::Gone { model }) => add(Warn::Model, t!("{model} is not on disk…", model), true),
    Some(NoModel::LoadFailed { model, .. }) => {
      add(Warn::Model, t!("{model} does not load…", model), true)
    }
    None => {}
  }

  for (i, u) in status.meetings.unfinished.iter().enumerate() {
    let when = started(u.started_at, now_ms());
    add(Warn::Unfinished(i), t!("Unfinished meeting from {when}…", when), true);
  }

  for (i, f) in status.meetings.failed.iter().enumerate() {
    let when = failed_when(f, now_ms());
    add(Warn::FailedMeeting(i), t!("Transcript of {when} failed…", when), true);
  }

  if status.meetings.waits_for.is_some() {
    add(Warn::Waits, t!("Transcript waits for a download…").to_string(), true);
  }

  let failed = status.last.as_ref().filter(|l| l.outcome == Outcome::Failed);
  let failed = failed.map(|l| l.error.clone().unwrap_or_else(|| t!("unknown error").to_string()));
  let failed = failed.map(|e| t!("The last dictation failed: {e}", e));
  let error = status.error.as_ref().map(|e| t!("Error: {e}", e));
  let device = status.engine.software_gpu.then(|| SOFTWARE_GPU.to_string());
  let meeting = status.meeting.iter().flat_map(|m| &m.warnings);
  let warnings = status.warnings.iter().chain(meeting).map(|w| capitalized(w));
  for text in error.into_iter().chain(failed).chain(device).chain(warnings) {
    add(Warn::Status, text, false);
  }

  list
}

fn capitalized(text: &str) -> String {
  let mut chars = text.chars();
  chars.next().map_or_else(String::new, |c| c.to_uppercase().chain(chars).collect())
}

/// When a meeting started: the time today, else the day too.
pub fn started(at: i64, now: i64) -> String {
  let (Some(t), Some(today)) = (local_time(at), local_time(now)) else { return String::new() };
  match t.date() == today.date() {
    true => t.hm(),
    false => format!("{} {}", t.short_day_month(), t.hm()),
  }
}

/// When a failed meeting started, or its folder's name (the time it started) when that is unknown.
pub fn failed_when(f: &Failed, now: i64) -> String {
  match f.started_at {
    Some(at) => started(at, now),
    None => f.dir.file_name().unwrap_or_default().to_string_lossy().into_owned(),
  }
}

// MARK: Menu

/// `Open Wavo v0.5.0 · ⌥Space · Recording…` (the `hotkey` as the platform names it), which opens
/// the window; the warnings and the update's news, each opening where it is fixed; Record Meeting,
/// or the meeting's time, Stop Recording and Pause My Microphone, and how far the last one's
/// transcript is; Copy Last Dictation, the microphone and the model; Quit Wavo. `mics`: the
/// devices, the one saved and whether the lid is closed; `models`: those downloaded, the pick and
/// whether the keyboard layout picks one instead; `update`: the updater's state, `None` in a build
/// that doesn't update.
pub fn menu(
  hotkey: Option<&str>,
  status: &Status,
  warnings: &[Warning],
  mics: (&[Device], &Microphone, bool),
  (found, pick, keyboard): (&[Found], &Pick, bool),
  update: Option<&State>,
) -> Menu<Action> {
  let state = state(status);
  let open = format!("{} {}", t!("Open {name}", name = crate::INFO.name()), version());
  let header = [Some(open.as_str()), hotkey, state.as_deref()].into_iter().flatten();
  let header = header.collect::<Vec<_>>().join(" · ");
  // Labels fit the menu's width by themselves (nimbo's Item::button).
  let mut items = vec![Item::button(Action::Open, &header)];
  for w in warnings {
    // Downloading a first model is a step of the setup, not a problem.
    let mark = if w.id == Warn::Download { "" } else { "⚠︎ " };
    let label = format!("{mark}{}", w.text);
    items.push(Item::button(Action::Warning(w.id), &label).enabled(w.action));
  }

  items.extend(update.and_then(update_item));
  items.push(Item::Divider);

  match &status.meeting {
    None => items.push(Item::button(Action::RecordMeeting, &t!("Record Meeting"))),
    Some(m) => items.extend([
      Item::button(Action::MeetingTime, &meeting_time(m)),
      Item::button(Action::StopMeeting, &t!("Stop Recording")),
      Item::toggle(Action::PauseMic(!m.mic_paused), &t!("Pause My Microphone"), m.mic_paused),
    ]),
  }

  if let Some(&(_, percent)) = status.meetings.transcribing.as_ref() {
    let note = t!("Transcribing the meeting: {percent}%", percent);
    items.push(Item::button(Action::MeetingNote, &note).enabled(false));
  }

  let last = status.last.as_ref().is_some_and(|l| !l.text.is_empty());
  let (mic, mics, note) = microphones(mics);
  items.extend([
    Item::Divider,
    Item::button(Action::CopyLast, &t!("Copy Last Dictation")).enabled(last),
    Item::submenu(&mic, mics),
  ]);
  if let Some(note) = note {
    items.push(Item::button(Action::MicNote, &note).enabled(false));
  }

  let (model, models) = models(found, pick, keyboard);
  let name = crate::INFO.name();
  let quit = Item::button(Action::Quit, &t!("Quit {name}", name));
  items.extend([
    Item::submenu(&model, models),
    Item::Divider,
    // A tray menu's keys work only in macOS's; Windows' and Linux's would show keys that do
    // nothing.
    if cfg!(target_os = "macos") { quit.key(Shortcut::char('q').cmd()) } else { quit },
  ]);
  Menu::new(items)
}

/// The update's row while it has news: a release on offer, its download, the restart, a failure.
fn update_item(state: &State) -> Option<Item<Action>> {
  let label = match state {
    State::Available(r) => t!("Update Available: {version}…", version = updater::shown(&r.version)),
    State::Downloading(_, done) => t!("Downloading Update: {done}%", done),
    State::Restarting(_) => t!("Restarting to Update…").to_string(),
    State::Failed(None, _) => t!("Check Failed…").to_string(),
    State::Failed(..) | State::Relaunched(_) => t!("Update Failed…").to_string(),
    State::Idle | State::Checking | State::UpToDate => return None,
  };

  Some(Item::button(Action::Update, &label))
}

/// The microphone in use, the submenu (Automatic and the system default, then the devices, the one
/// chosen checked) and a note under it: the one chosen isn't connected (the one in use is the
/// system's input), or Automatic has only a Bluetooth one.
fn microphones(
  (devices, saved, lid_closed): (&[Device], &Microphone, bool),
) -> (String, Menu<Action>, Option<String>) {
  let (mics, at) = mic_choices(devices, saved, lid_closed);
  let mut items: Vec<Item<Action>> = (mics.iter().enumerate())
    .map(|(i, (label, _))| Item::toggle(Action::Mic(i), label, i == at))
    .collect();
  items.insert(2, Item::Divider);
  let menu = Menu::new(items);
  let Some((name, instead)) = not_connected(devices, saved, lid_closed) else {
    let note = bluetooth_only(devices, saved, lid_closed).map(str::to_owned);
    return (mics[at].0.clone(), menu, note);
  };

  let title = match instead {
    Auto::Device(i) => mic_name(&devices[i], lid_closed),
    Auto::System => t!("System Default").to_string(),
    Auto::Nothing => t!("No Microphone").to_string(),
  };
  (title, menu, Some(t!("{name} isn’t connected", name)))
}

/// The model in use, and the submenu: the models downloaded with the one that transcribes checked,
/// then the chosen one when it is none of them, then All Models…. While the keyboard layout picks
/// the model, the menu says so and the models are no switch: General changes that.
fn models(found: &[Found], pick: &Pick, keyboard: bool) -> (String, Menu<Action>) {
  let only = pick.other.is_none() && !keyboard;
  let mut items: Vec<Item<Action>> = (found.iter().enumerate())
    .map(|(i, (m, _))| {
      let on = only && pick.active == Some(i);
      Item::toggle(Action::Model(m.name), &pretty(m), on).enabled(!keyboard)
    })
    .collect();
  let other = pick.other.as_ref().map(|(name, there)| match there {
    true => name.clone(),
    false => t!("{name} (not on disk)", name),
  });
  let title = match (&other, pick.active) {
    _ if keyboard => t!("Model by Keyboard Layout").to_string(),
    (Some(other), _) => other.clone(),
    (None, Some(i)) => pretty(found[i].0),
    (None, None) => t!("No Model").to_string(),
  };
  if let Some(other) = other {
    let on = pick.gone().is_none() && !keyboard;
    items.push(Item::toggle(Action::ModelChosen, &other, on).enabled(!keyboard));
  }

  if items.is_empty() {
    items.push(Item::button(Action::NoModels, &t!("No Models Downloaded")).enabled(false));
  }

  items.extend([Item::Divider, Item::button(Action::Models, &t!("All Models…"))]);
  (title, Menu::new(items))
}

/// What the app does now, unless it is idle; a meeting has a line of its own.
fn state(status: &Status) -> Option<String> {
  let loading = status.engine.phase == EnginePhase::Loading;
  let state = match status.state {
    Phase::Recording => t!("Recording…"),
    Phase::Transcribing if loading => t!("Loading the model…"),
    Phase::Transcribing => t!("Transcribing…"),
    Phase::Idle if loading => t!("Loading the model…"),
    // Translators: the app's state after the menu's Open Wavo, after an error.
    Phase::Idle if status.error.is_some() => t!("Error"),
    Phase::Idle => return None,
  };
  Some(state.to_string())
}

/// `🔴 Recording 12:05`, above Stop Recording, the dot red as the HUD's: a menu's text takes no
/// colour, an emoji keeps its own. Pause My Microphone's check says when the microphone is paused.
fn meeting_time(m: &MeetingStatus) -> String {
  let time = clock(m.began.elapsed());
  // Translators: the menu's line while a meeting records, with its time so far.
  format!("🔴 {}", t!("Recording {time}", time))
}

/// `v0.5.0`, the release a build comes from: the menu has no room for a dev build's commit.
fn version() -> &'static str {
  crate::VERSION.split('-').next().unwrap_or(crate::VERSION)
}

/// `12:34`, or `1:02:13` from an hour on.
pub fn clock(time: Duration) -> String {
  let s = time.as_secs();
  match s / 3600 {
    0 => format!("{}:{:02}", s / 60, s % 60),
    h => format!("{h}:{:02}:{:02}", s / 60 % 60, s % 60),
  }
}

#[cfg(test)]
mod tests {
  use std::path::PathBuf;
  use std::time::Instant;

  use nimbo::tray::LABEL;
  use nimbo::{Appearance, Event, Harness, Id, Point, Style, Ui, grow};
  use shipo::Release;
  use wavo::hub;

  use super::*;
  use crate::audio::{Choice, Transport};
  use crate::meeting::Unfinished;
  use crate::session::{Last, Meetings};

  const NO_MICS: (&[Device], &Microphone, bool) = (&[], &Microphone::System, false);

  fn device(name: &str, default: bool, transport: Transport) -> Device {
    let (id, name) = (Some(name.into()), name.into());
    Device { id, name, default, transport }
  }

  /// `names` downloaded, as [Found].
  fn found(names: &[&str]) -> Vec<Found> {
    names.iter().map(|n| (hub::lookup(n).unwrap(), PathBuf::from(n))).collect()
  }

  /// The menu with no microphones and no models.
  fn plain(s: &Status, warnings: &[Warning], update: Option<&State>) -> Vec<Item<Action>> {
    menu(None, s, warnings, NO_MICS, (&[], &Pick::default(), false), update).items().to_vec()
  }

  /// The actions and labels of `items`, a divider `None`, a submenu's its label alone.
  fn labels(items: &[Item<Action>]) -> Vec<(Option<Action>, String)> {
    items.iter().map(|i| (i.action().cloned(), i.label().to_owned())).collect()
  }

  /// The submenu among `items` holding an item of `action`'s kind: its label and its items.
  fn submenu(items: &[Item<Action>], kind: fn(&Action) -> bool) -> (&str, &[Item<Action>]) {
    let ours = |it: &&Item<Action>| match it {
      Item::Submenu { menu, .. } => menu.items().iter().any(|i| i.action().is_some_and(kind)),
      _ => false,
    };
    let Some(Item::Submenu { label, menu, .. }) = items.iter().find(ours) else {
      panic!("no such submenu")
    };
    (label, menu.items())
  }

  fn mic_menu(items: &[Item<Action>]) -> (&str, &[Item<Action>]) {
    submenu(items, |a| matches!(a, Action::Mic(_)))
  }

  fn model_menu(items: &[Item<Action>]) -> (&str, &[Item<Action>]) {
    submenu(items, |a| *a == Action::Models)
  }

  /// The label of the item doing `action`.
  fn label_of(items: &[Item<Action>], action: Action) -> Option<String> {
    items.iter().find(|i| i.action() == Some(&action)).map(|i| i.label().to_owned())
  }

  /// macOS's system red, the HUD's recording dot's.
  const RED: nimbo::Color = nimbo::rgb(0xff3b30);

  /// An 18-point icon of even-odd paths: a template, but for a meeting's dot in red.
  fn check(icon: TrayIcon, meeting: bool) {
    let TrayIcon::Path { size, paths } = icon else { unreachable!() };
    let colors: Vec<_> = paths.iter().map(|p| p.color).collect();
    let want = if meeting { vec![None, Some(RED)] } else { vec![None] };
    assert!(size == 18.0 && paths.iter().all(|p| p.even_odd && !p.d.is_empty()));
    assert_eq!(colors, want, "the wave a template, a meeting's dot red");
  }

  #[test]
  fn every_icon_is_an_18_point_even_odd_path() {
    let all = [Icon::Idle, Icon::Recording, Icon::Transcribing, Icon::Warning, Icon::Meeting];
    for icon in all {
      check(icon.tray(), icon == Icon::Meeting);
    }

    // Wavo Dev's too, which only its flavor builds in.
    let dev = [
      include_str!("../assets/status-icon/dev/idle.svg"),
      include_str!("../assets/status-icon/dev/recording.svg"),
      include_str!("../assets/status-icon/dev/transcribing.svg"),
      include_str!("../assets/status-icon/dev/warning.svg"),
      include_str!("../assets/status-icon/dev/meeting.svg"),
    ];
    for (i, svg) in dev.into_iter().enumerate() {
      check(TrayIcon::from_svg(svg).unwrap(), i == 4);
    }
  }

  /// With nothing to say: Open Wavo and the version; Record Meeting; Copy Last Dictation,
  /// the microphone and the model; Quit Wavo.
  #[test]
  fn the_menu_in_its_order() {
    let mut s = Status::default();
    let items = plain(&s, &[], Some(&State::Idle));
    let want = [
      (Some(Action::Open), format!("Open Wavo {}", version())),
      (None, String::new()),
      (Some(Action::RecordMeeting), "Record Meeting".to_owned()),
      (None, String::new()),
      (Some(Action::CopyLast), "Copy Last Dictation".into()),
      (None, "System Default".into()),
      (None, "No Model".into()),
      (None, String::new()),
      (Some(Action::Quit), "Quit Wavo".into()),
    ];
    assert_eq!(labels(&items), want);
    assert!(items[0].is_enabled(), "it opens the window");
    assert!(!items[4].is_enabled(), "no dictation yet");
    let quit = items.last().unwrap().shortcut();
    assert_eq!(quit.is_some(), cfg!(target_os = "macos"), "⌘Q in macOS's menu only");

    // One without text has nothing to copy.
    s.last = Some(Last { text: String::new(), ..Last::default() });
    assert!(!plain(&s, &[], None)[4].is_enabled());
    s.last = Some(Last { text: "hello".into(), ..Last::default() });
    assert!(plain(&s, &[], None)[4].is_enabled());
  }

  #[test]
  fn warnings_open_what_fixes_them_and_turn_the_icon() {
    let mut s = Status::default();
    let fine = System { accessibility: true, ..System::default() };
    assert_eq!((warnings(&fine, "f5", &s), icon(&s, &[])), (vec![], Icon::Idle));

    let system = System {
      hotkey_error: Some("taken".into()),
      hotkey_portal: true,
      paste_portal: true,
      no_microphone: true,
      no_system_audio: true,
      clipboard_unread: true,
      secure_input: true,
      ..System::default()
    };
    s.no_model = Some(NoModel::NoneDownloaded);
    s.warnings = vec!["no sound from USB Mic".into()];
    let list = warnings(&system, "f5", &s);
    let ids: Vec<_> = list.iter().map(|w| (w.id, w.action)).collect();
    let expected = [
      (Warn::Accessibility, true),
      (Warn::Hotkey, true),
      (Warn::HotkeyPortal, true),
      (Warn::PastePortal, true),
      (Warn::Microphone, true),
      (Warn::SystemAudio, true),
      (Warn::Clipboard, true),
      (Warn::SecureInput, true),
      (Warn::Download, true),
      (Warn::Status, false),
    ];
    assert_eq!(ids, expected);
    assert_eq!(list[9].text, "No sound from USB Mic");
    assert_eq!(icon(&s, &list), Icon::Warning);
    s.state = Phase::Recording;
    assert_eq!(icon(&s, &list), Icon::Recording, "the phase first");

    let devices = [
      device("MacBook Pro Microphone", true, Transport::BuiltIn),
      device("Elgato Wave:3 Microphone Array", false, Transport::Usb),
    ];
    let wave = Choice { id: devices[1].id.clone(), name: devices[1].name.clone() };
    let wave = Microphone::Device(wave);
    let mics = (&devices[..], &wave, false);
    let pick = Pick::default();
    let items = menu(Some("⌥Space"), &s, &list, mics, (&[], &pick, false), None).items().to_vec();
    // The release's version, whole: a dev build's commit and -dirty would cut the state off.
    assert_eq!(items[0].label(), format!("Open Wavo {} · ⌥Space · Recording…", version()));
    assert_eq!(
      (items[1].label(), items[9].label()),
      ("⚠︎ Allow Accessibility…", "Download a Speech Model…")
    );
    // Under Open Wavo, over a divider.
    assert_eq!((items[11].action(), items[12].action()), (None, Some(&Action::RecordMeeting)));
    // The hotkey's warning opens General too, its key as the platform names it.
    assert!(items[1].is_enabled() && items[2].is_enabled());
    assert!(items[2].label().contains("“F5” does not work"), "{}", items[2].label());
    // One name in the menu and its submenu.
    let (mic, sub) = mic_menu(&items);
    assert_eq!(mic, "Elgato Wave:3 Microphone Array");
    let got: Vec<_> = sub.iter().map(|i| (i.label(), i.is_on())).collect();
    assert_eq!(got[0], ("Automatic (Elgato Wave:3 Microphone Array)", false));
    assert_eq!(got[1], ("System Default (MacBook Pro Microphone)", false));
    assert_eq!(sub[2].action(), None, "a divider under the two");
    let devices_got = &got[3..];
    assert_eq!(devices_got, [("MacBook Pro Microphone", false), (devices[1].name.as_str(), true)]);

    let mic_label = |devices: &[Device], saved: &Microphone, lid_closed| {
      let items = menu(None, &s, &list, (devices, saved, lid_closed), (&[], &pick, false), None);
      (mic_menu(items.items()).0.to_owned(), label_of(items.items(), Action::MicNote))
    };
    let system = mic_label(&devices, &Microphone::System, false);
    assert_eq!(system, ("System Default (MacBook Pro Microphone)".into(), None));
    // Automatic: the USB one over the built-in default; the built-in one over a Bluetooth one, but
    // not under a closed lid, and a Bluetooth one left alone has a note; a virtual one only when
    // no other is there, as the system's, also under a closed lid.
    let mac = [device("MacBook Pro Microphone", true, Transport::BuiltIn)];
    let both = [mac[0].clone(), device("AirPods Pro", false, Transport::Bluetooth)];
    let airpods = [device("AirPods Pro", true, Transport::Bluetooth)];
    let loopback = [device("BlackHole 2ch", true, Transport::Virtual)];
    let krisp = [
      device("MacBook Pro Microphone", false, Transport::BuiltIn),
      device("Krisp Microphone", true, Transport::Virtual),
    ];
    let note = Some("Only a Bluetooth mic: the sound is worse");
    let cases = [
      (&devices[..], false, "Automatic (Elgato Wave:3 Microphone Array)", None),
      (&both, false, "Automatic (MacBook Pro Microphone)", None),
      (&both, true, "Automatic (AirPods Pro)", note),
      (&airpods, false, "Automatic (AirPods Pro)", note),
      (&mac, true, "Automatic (none: the lid is closed)", None),
      (&loopback, false, "Automatic (BlackHole 2ch)", None),
      (&krisp, true, "Automatic (Krisp Microphone)", None),
    ];
    for (devices, lid_closed, label, note) in cases {
      let got = mic_label(devices, &Microphone::Automatic, lid_closed);
      assert_eq!(got, (label.to_owned(), note.map(str::to_owned)), "lid closed: {lid_closed}");
    }

    let update = |i: &Item<Action>| i.action() == Some(&Action::Update);
    assert!(!items.iter().any(update), "a build that doesn't update");
  }

  /// A chosen microphone that isn't connected stays checked in the submenu; the menu names the one
  /// that records in its place, the system's input (not Automatic's pick), a note under it.
  #[test]
  fn a_mic_not_connected_names_the_one_that_records() {
    use Transport::*;

    let wh = device("WH-1000XM5", false, Bluetooth);
    let headphones = Microphone::Device(Choice { id: wh.id.clone(), name: wh.name.clone() });
    let (s, pick) = (Status::default(), Pick::default());
    // The menu's title and note, the submenu's checked item.
    let mics = |devices: &[Device], lid_closed| {
      let mics = (devices, &headphones, lid_closed);
      let items = menu(None, &s, &[], mics, (&[], &pick, false), None).items().to_vec();
      let (title, sub) = mic_menu(&items);
      let checked = sub.iter().find(|i| i.is_on()).map(|i| i.label().to_owned());
      (title.to_owned(), label_of(&items, Action::MicNote), checked)
    };

    let rode =
      [device("MacBook Pro Microphone", false, BuiltIn), device("RØDE PodMic USB", true, Usb)];
    let mac =
      [device("MacBook Pro Microphone", true, BuiltIn), device("Elgato Wave:3", false, Usb)];
    let alsa = [device("HDA Intel PCH", false, Unknown)];
    let none = if cfg!(target_os = "linux") { "System Default" } else { "No Microphone" };
    let cases = [
      (&rode[..], false, "RØDE PodMic USB"),
      // The system's input, not Automatic's USB one; under a closed lid that one hears nothing:
      // the menu says so.
      (&mac, false, "MacBook Pro Microphone"),
      (&mac, true, "MacBook Pro Microphone (the lid is closed)"),
      // The system's input named by no listed device (ALSA's), or none listed: Linux has ALSA's
      // `default` all the same, elsewhere there is no input at all.
      (&alsa, false, "System Default"),
      (&[], false, none),
    ];
    let note = Some("WH-1000XM5 isn’t connected".to_owned());
    let checked = Some("WH-1000XM5 (not connected)".to_owned());
    for (devices, lid_closed, title) in cases {
      let want = (title.to_owned(), note.clone(), checked.clone());
      assert_eq!(mics(devices, lid_closed), want);
    }

    // Back again: in use, no note.
    let back = [wh, device("RØDE PodMic USB", true, Usb)];
    let want = ("WH-1000XM5".into(), None, Some("WH-1000XM5".into()));
    assert_eq!(mics(&back, false), want);
  }

  /// The models downloaded by the names General shows, the one in use checked and in the menu; the
  /// chosen one not on disk said so; All Models… last.
  #[test]
  fn the_model_menu_switches_the_model() {
    let s = Status::default();
    let two = found(&["parakeet-v3", "gigaam-v3"]);
    let model = |found: &[Found], pick: &Pick| {
      let items = menu(None, &s, &[], NO_MICS, (found, pick, false), None).items().to_vec();
      let (title, sub) = model_menu(&items);
      let sub: Vec<_> =
        sub.iter().map(|i| (i.action().cloned(), i.label().to_owned(), i.is_on())).collect();
      (title.to_owned(), sub)
    };

    let (title, sub) = model(&two, &Pick { active: Some(1), other: None });
    assert_eq!(title, "GigaAM v3");
    let want = [
      (Some(Action::Model("parakeet-v3")), "Parakeet v3".to_owned(), false),
      (Some(Action::Model("gigaam-v3")), "GigaAM v3".into(), true),
      (None, String::new(), false),
      (Some(Action::Models), "All Models…".into(), false),
    ];
    assert_eq!(sub, want);

    // The one chosen is gone: the session takes the first, the menu says what was chosen.
    let gone = Pick { active: Some(0), other: Some(("Whisper Turbo".into(), false)) };
    let (title, sub) = model(&two, &gone);
    assert_eq!(title, "Whisper Turbo (not on disk)");
    let checked: Vec<_> = sub.iter().filter(|i| i.2).map(|i| i.1.as_str()).collect();
    assert!(checked.is_empty(), "{sub:?}");
    assert_eq!(sub[2].0, Some(Action::ModelChosen));

    let (title, sub) = model(&[], &Pick::default());
    assert_eq!(title, "No Model");
    assert_eq!(sub[0], (Some(Action::NoModels), "No Models Downloaded".into(), false));
    assert_eq!(sub.last().unwrap().0, Some(Action::Models), "a way to download one");
  }

  /// A model of someone's own is in the menu by its file's name and picked by wavo's name for it;
  /// once its file is gone the menu says so, as for one of wavo's.
  #[test]
  fn a_custom_model_is_in_the_model_menu() {
    let home = crate::testing::TempDir::new("menu-custom");
    let hub = hub::Hub::at(home.path().join("hub"));
    let gguf = crate::testing::tiny_gguf();
    let file = crate::testing::custom(&hub, "someone/Custom-GGUF", "custom-Q8_0.gguf", &gguf);
    let name = "someone/Custom-GGUF/custom-Q8_0.gguf";
    let model = |hub: &hub::Hub| {
      let found = crate::engine::downloaded(hub);
      let pick = Pick::new(hub, Some(name), &found);
      let s = Status::default();
      let items = menu(None, &s, &[], NO_MICS, (&found, &pick, false), None).items().to_vec();
      let (title, sub) = model_menu(&items);
      let sub: Vec<_> =
        sub.iter().map(|i| (i.action().cloned(), i.label().to_owned(), i.is_on())).collect();
      (title.to_owned(), sub)
    };

    let (title, sub) = model(&hub);
    assert_eq!(title, "custom-Q8_0");
    assert_eq!(sub[0], (Some(Action::Model(hub.lookup(name).unwrap().name)), title, true));
    assert_eq!(hub.lookup(name).unwrap().name, name);

    std::fs::remove_file(file).unwrap();
    let (title, sub) = model(&hub);
    assert_eq!(title, "custom-Q8_0 (not on disk)");
    assert_eq!(sub[0], (Some(Action::ModelChosen), title, false));
  }

  /// With the keyboard layout's language the layout picks the model: the menu says so, its models
  /// are no switch, All Models… still opens Models.
  #[test]
  fn the_keyboard_layout_picks_the_model() {
    let (s, two) = (Status::default(), found(&["parakeet-v3", "gigaam-v3"]));
    let pick = Pick { active: Some(0), other: None };
    for keyboard in [false, true] {
      let items = menu(None, &s, &[], NO_MICS, (&two, &pick, keyboard), None).items().to_vec();
      let (title, sub) = model_menu(&items);
      let switches: Vec<_> = sub[..2].iter().map(|i| (i.is_enabled(), i.is_on())).collect();
      let want = match keyboard {
        true => ("Model by Keyboard Layout", vec![(false, false); 2]),
        false => ("Parakeet v3", vec![(true, true), (true, false)]),
      };
      assert_eq!((title, switches), want);

      assert!(sub.last().unwrap().is_enabled(), "All Models…");
    }
  }

  /// Record Meeting while none records; while one does, its time, Stop Recording and Pause My
  /// Microphone, and the meeting icon, which only a dictation's beats; its warnings and the
  /// unfinished meetings on top, each within the menu's width.
  #[test]
  fn a_meeting_shows_in_the_menu_and_the_icon() {
    let items = |s: &Status, warnings: &[Warning]| plain(s, warnings, None);
    // The meeting's items: their actions and checks.
    let meeting = |items: &[Item<Action>]| {
      let ours =
        |a: &Action| matches!(a, Action::RecordMeeting | Action::StopMeeting | Action::PauseMic(_));
      let ours = |i: &&Item<Action>| i.action().is_some_and(ours);
      items
        .iter()
        .filter(ours)
        .map(|i| (i.action().cloned().unwrap(), i.is_on()))
        .collect::<Vec<_>>()
    };
    let fine = System { accessibility: true, ..System::default() };

    let mut s = Status::default();
    assert_eq!(meeting(&items(&s, &[])), [(Action::RecordMeeting, false)]);
    assert_eq!(state(&s), None);

    let quiet = "no sound from other apps for 2 minutes";
    s.meeting = Some(MeetingStatus {
      began: Instant::now() - Duration::from_secs(65),
      dir: PathBuf::new(),
      mic: "MacBook Pro Microphone".into(),
      system: String::new(),
      mic_paused: false,
      warnings: vec![quiet.into()],
      live: None,
      hearing: false,
    });
    let list = warnings(&fine, "f5", &s);
    let got: Vec<_> = list.iter().map(|w| (w.id, w.text.as_str(), w.action)).collect();
    assert_eq!(got, [(Warn::Status, "No sound from other apps for 2 minutes", false)]);
    let want = [(Action::StopMeeting, false), (Action::PauseMic(true), false)];
    assert_eq!(meeting(&items(&s, &list)), want);
    // On top, under the warnings: the time, which opens the meeting, then the two.
    let got = items(&s, &list);
    assert_eq!(
      labels(&got[3..6]),
      [
        (Some(Action::MeetingTime), "🔴 Recording 1:05".into()),
        (Some(Action::StopMeeting), "Stop Recording".into()),
        (Some(Action::PauseMic(true)), "Pause My Microphone".into()),
      ]
    );
    assert_eq!(state(&s), None, "Open Wavo's line has no meeting");
    assert_eq!(icon(&s, &list), Icon::Meeting, "over the warning");
    s.state = Phase::Recording;
    assert_eq!(icon(&s, &list), Icon::Recording, "a dictation's first");
    assert_eq!(state(&s).as_deref(), Some("Recording…"));
    s.state = Phase::Idle;

    s.meeting.as_mut().unwrap().mic_paused = true;
    let want = [(Action::StopMeeting, false), (Action::PauseMic(false), true)];
    assert_eq!(meeting(&items(&s, &[])), want);
    assert_eq!(clock(Duration::from_secs(3733)), "1:02:13");
    // The longest of the meeting's warnings, with their mark, fit the menu.
    let longest = [
      "No microphone: “Me” records silence",
      "No sound on the default output for 2 minutes",
      "No system audio: blocked by a policy",
      "Transcript of Dec 31 23:59 failed…",
      "Transcript of 2026-12-31 23-59-59 failed…",
      "Unfinished meeting from Dec 31 23:59…",
      "Transcript waits for a download…",
    ];
    for text in longest {
      assert!(format!("⚠︎ {text}").chars().count() <= LABEL, "{text}");
    }

    s.meeting = None;
    let (now, day) = (now_ms(), 86_400_000);
    let unfinished = |started_at| Unfinished { dir: PathBuf::new(), started_at, duration_ms: 0 };
    s.meetings.unfinished = vec![unfinished(now), unfinished(now - day)];
    let list = warnings(&fine, "f5", &s);
    let (today, yesterday) = (local_time(now).unwrap(), local_time(now - day).unwrap());
    let got: Vec<_> = list.iter().map(|w| (w.id, w.text.clone(), w.action)).collect();
    let yesterday = format!("{} {}", yesterday.short_day_month(), yesterday.hm());
    let want = [
      (Warn::Unfinished(0), format!("Unfinished meeting from {}…", today.hm()), true),
      (Warn::Unfinished(1), format!("Unfinished meeting from {yesterday}…"), true),
    ];
    assert_eq!(got, want);
    assert_eq!(icon(&s, &list), Icon::Warning);

    // Transcribed after Stop: a line under Record Meeting; a failed one asks what to do with it.
    s.meetings = Meetings { transcribing: Some((PathBuf::new(), 42)), ..Meetings::default() };
    let note = |items: &[Item<Action>]| {
      let note = items.iter().find(|i| i.action() == Some(&Action::MeetingNote));
      note.map(|i| (i.label().to_owned(), i.is_enabled()))
    };
    let got = items(&s, &[]);
    assert_eq!(note(&got), Some(("Transcribing the meeting: 42%".into(), false)));
    assert_eq!(got[3].action(), Some(&Action::MeetingNote), "under Record Meeting");
    // One whose manifest couldn't be read: its folder's name, no date of 1970.
    let failed = |started_at| Failed {
      dir: PathBuf::from("meetings/2026-12-05 10-00-00"),
      started_at,
      error: "no disk".into(),
    };
    s.meetings = Meetings { failed: vec![failed(Some(now)), failed(None)], ..Meetings::default() };
    let list = warnings(&fine, "f5", &s);
    let got: Vec<_> = list.iter().map(|w| (w.id, w.text.clone(), w.action)).collect();
    let want = [
      (Warn::FailedMeeting(0), format!("Transcript of {} failed…", today.hm()), true),
      (Warn::FailedMeeting(1), "Transcript of 2026-12-05 10-00-00 failed…".into(), true),
    ];
    assert_eq!(got, want);
    assert_eq!(note(&items(&s, &list)), None);

    // One waiting for a model of meetings: a click shows its download.
    s.meetings = Meetings { waits_for: Some(crate::engine::diarizer()), ..Meetings::default() };
    let list = warnings(&fine, "f5", &s);
    let got: Vec<_> = list.iter().map(|w| (w.id, w.text.clone(), w.action)).collect();
    assert_eq!(got, [(Warn::Waits, "Transcript waits for a download…".into(), true)]);
  }

  /// An update with news shows under Open Wavo and the warnings, over a divider.
  #[test]
  fn an_update_shows_under_open() {
    let s = Status::default();
    let idle = labels(&plain(&s, &[], Some(&State::Idle)));
    assert!(!idle.iter().any(|i| i.0 == Some(Action::Update)));
    let available = labels(&plain(&s, &[], Some(&State::Available(Release::test("1.2.0")))));
    assert_eq!(available[1], (Some(Action::Update), "Update Available: v1.2.0…".into()));
    assert_eq!(available[2], (None, String::new()));
  }

  #[test]
  fn the_update_items_say_what_goes_on() {
    let r = || Release::test("1.2.0");
    let label = |s: State| update_item(&s).map(|i| i.label().to_owned());
    assert_eq!([State::Idle, State::Checking, State::UpToDate].map(label), [None, None, None]);
    assert_eq!(label(State::Available(r())).unwrap(), "Update Available: v1.2.0…");
    assert_eq!(label(State::Downloading(r(), 42)).unwrap(), "Downloading Update: 42%");
    assert_eq!(label(State::Restarting(r())).unwrap(), "Restarting to Update…");
    assert_eq!(label(State::Failed(None, "offline".into())).unwrap(), "Check Failed…");
    assert_eq!(label(State::Relaunched("the swap failed".into())).unwrap(), "Update Failed…");
  }

  /// The menu as nimbo draws a context menu, its submenus' items under their labels: the tray's
  /// own is the OS's, which no harness draws.
  struct Drawn(Menu<Action>);

  impl nimbo::App for Drawn {
    fn view(&mut self, ui: &mut Ui) {
      let id = Id::of("tray");
      let at = (!ui.menu_open(id)).then(|| Point::new(12.0, 12.0));
      let menu = self.0.clone();
      ui.col(Style::new().w(grow()).h(grow()).bg(ui.theme().bg()), |ui| {
        _ = ui.context_menu_at(id, at, || menu)
      });
    }
  }

  /// Idle, a meeting recording with its microphone paused, and a transcript going after the
  /// warnings and an update, in both looks; with `WAVO_SHOTS` set (`make shots`), written there
  /// as `tray-*.png`.
  #[test]
  fn every_state_renders_as_a_drawn_menu() {
    let dir = std::env::var_os("WAVO_SHOTS").map(PathBuf::from);
    let two = found(&["parakeet-v3", "gigaam-v3"]);
    let pick = Pick { active: Some(0), other: None };
    let devices = [
      device("MacBook Pro Microphone", true, Transport::BuiltIn),
      device("USB Mic", false, Transport::Usb),
    ];
    let usb = Microphone::Device(Choice { id: devices[1].id.clone(), name: "USB Mic".into() });
    let gone = [devices[0].clone()];
    for (look, appearance) in [("light", Appearance::LIGHT), ("dark", Appearance::DARK)] {
      let mut h = Harness::new(Drawn(Menu::default()), nimbo::Size::new(340.0, 680.0), 2.0);
      crate::testing::shots_locale(&mut h);
      h.event(Event::Appearance(appearance));
      // Made once the harness has set the language.
      let last = Last { text: "hello".into(), outcome: Outcome::Done, ..Last::default() };
      let mut s = Status { last: Some(last), ..Status::default() };
      let mics = (&devices[..], &Microphone::Automatic, false);
      let idle = menu(Some("⌥Space"), &s, &[], mics, (&two, &pick, false), None);
      s.meeting = Some(MeetingStatus {
        began: Instant::now() - Duration::from_secs(12 * 60 + 5),
        dir: PathBuf::new(),
        mic: "MacBook Pro Microphone".into(),
        system: String::new(),
        mic_paused: true,
        warnings: Vec::new(),
        live: None,
        hearing: false,
      });
      let mics = (&devices[..], &usb, false);
      let meeting = menu(Some("⌥Space"), &s, &[], mics, (&two, &pick, false), None);
      s.meeting = None;
      s.meetings.transcribing = Some((PathBuf::new(), 40));
      s.no_model = Some(NoModel::Gone { model: "Whisper Turbo".into() });
      let list = warnings(&System::default(), "f5", &s);
      let gone_pick = Pick { active: Some(0), other: Some(("Whisper Turbo".into(), false)) };
      let update = State::Available(Release::test("1.2.0"));
      s.state = Phase::Transcribing;
      let (mics, models) = ((&gone[..], &usb, false), (&two[..], &gone_pick, false));
      let busy = menu(Some("⌥Space"), &s, &list, mics, models, Some(&update));
      for (name, menu) in [("idle", idle), ("meeting", meeting), ("warnings", busy)] {
        h.app_mut().0 = menu;
        h.frame();
        h.frame();
        assert!(h.rect(Id::of("tray").key("menu")).is_some(), "{name} {look}: drawn");
        if let Some(dir) = &dir {
          std::fs::create_dir_all(dir).unwrap();
          h.shot(&dir.join(format!("tray-{name}-{look}.png"))).unwrap();
        }
      }
    }
  }
}
