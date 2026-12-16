// Copyright (c) vladkens | MIT License | https://github.com/vladkens/wavo-app

//! The menu bar icon and menu: the warnings, most opening where they are fixed, and an update found
//! or going on; Record Meeting, or the meeting's time and Stop Recording; Open Wavo; Quit Wavo.
//! Dictating is the key's; the dictations, the meetings and the settings are the window's.

use std::time::Duration;

use nimbo::tray::TrayIcon;
use nimbo::{Hotkey, Item, Localized, Menu, Shortcut, t};

use crate::history::{local_time, now_ms};
use crate::meeting::Failed;
use crate::session::{MeetingStatus, NoModel, Outcome, Phase, Status};
use crate::updater::{self, State};

/// A model on a GPU emulated on the CPU; wavo's whole warning is in the log.
pub const SOFTWARE_GPU: Localized = t!("Slow transcription: install the GPU's driver");

/// What the tray menu's items do ([crate::app] runs them); the time does nothing.
#[derive(Clone, Debug, PartialEq)]
pub enum Action {
  Warning(Warn),
  RecordMeeting,
  StopMeeting,
  /// `wavo-app meeting pause-mic` and `resume-mic`: "Me" records silence, or the microphone again.
  PauseMic(bool),
  /// How long the meeting has been recording.
  MeetingTime,
  /// The window.
  Open,
  /// The update's row under the warnings while it has news: it opens the update's window.
  Update,
  Quit,
}

/// What a warning is about: a click opens where it is fixed.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Warn {
  Accessibility,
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
/// A template: the OS draws it at every scale.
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
  pub accessibility: bool,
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

/// The warnings and the update's news, each opening where it is fixed; Record Meeting, or the
/// meeting's time and Stop Recording; Open Wavo; Quit Wavo. `update`: the updater's state, `None`
/// in a build that doesn't update.
pub fn menu(status: &Status, warnings: &[Warning], update: Option<&State>) -> Menu<Action> {
  let mut items = Vec::new();
  for w in warnings {
    // Downloading a first model is a step of the setup, not a problem.
    let mark = if w.id == Warn::Download { "" } else { "⚠︎ " };
    let label = format!("{mark}{}", w.text);
    items.push(Item::button(Action::Warning(w.id), &label).enabled(w.action));
  }

  items.extend(update.and_then(update_item));
  if !items.is_empty() {
    items.push(Item::Divider);
  }

  match &status.meeting {
    None => items.push(Item::button(Action::RecordMeeting, &t!("Record Meeting"))),
    Some(m) => items.extend([
      Item::button(Action::MeetingTime, &meeting_time(m)).enabled(false),
      Item::button(Action::StopMeeting, &t!("Stop Recording")),
    ]),
  }

  let name = crate::INFO.name();
  let quit = Item::button(Action::Quit, &t!("Quit {name}", name));
  items.extend([
    Item::Divider,
    Item::button(Action::Open, &t!("Open {name}", name)),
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
    State::Failed(..) | State::Relaunched(_) => t!("Update Failed…").to_string(),
    State::Idle | State::Checking | State::UpToDate => return None,
  };

  Some(Item::button(Action::Update, &label))
}

/// `● Recording 12:05`, above Stop Recording.
fn meeting_time(m: &MeetingStatus) -> String {
  let time = clock(m.began.elapsed());
  // Translators: the menu's line while a meeting records, with its time so far.
  t!("● Recording {time}", time).to_string()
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
  use shipo::Release;

  use super::*;
  use crate::meeting::Unfinished;
  use crate::session::Meetings;

  /// The actions and labels of the menu's items, its dividers `None`.
  fn items(
    s: &Status,
    warnings: &[Warning],
    update: Option<&State>,
  ) -> Vec<(Option<Action>, String)> {
    let menu = menu(s, warnings, update);
    menu.items().iter().map(|i| (i.action().cloned(), i.label().to_owned())).collect()
  }

  #[test]
  fn every_icon_is_an_18_point_even_odd_path() {
    for icon in [Icon::Idle, Icon::Recording, Icon::Transcribing, Icon::Warning, Icon::Meeting] {
      let TrayIcon::Path { size, d, even_odd } = icon.tray() else { unreachable!() };
      assert!(size == 18.0 && even_odd && !d.is_empty(), "{icon:?}");
    }

    // Wavo Dev's too, which only its flavor builds in.
    let dev = [
      include_str!("../assets/status-icon/dev/idle.svg"),
      include_str!("../assets/status-icon/dev/recording.svg"),
      include_str!("../assets/status-icon/dev/transcribing.svg"),
      include_str!("../assets/status-icon/dev/warning.svg"),
      include_str!("../assets/status-icon/dev/meeting.svg"),
    ];
    for svg in dev {
      let TrayIcon::Path { size, d, even_odd } = TrayIcon::from_svg(svg).unwrap() else {
        unreachable!()
      };
      assert!(size == 18.0 && even_odd && !d.is_empty());
    }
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

    let menu = menu(&s, &list, None);
    let items = menu.items();
    assert_eq!(
      (items[0].label(), items[8].label()),
      ("⚠︎ Allow Accessibility…", "Download a Speech Model…")
    );
    // The hotkey's warning opens General too, its key as the platform names it.
    assert!(items[0].is_enabled() && items[1].is_enabled());
    assert!(items[1].label().contains("“F5” does not work"), "{}", items[1].label());
  }

  /// With nothing to say: Record Meeting, Open Wavo and Quit Wavo.
  #[test]
  fn the_menu_has_three_items() {
    let got = items(&Status::default(), &[], Some(&State::Idle));
    let want = [
      (Some(Action::RecordMeeting), "Record Meeting".to_owned()),
      (None, String::new()),
      (Some(Action::Open), "Open Wavo".into()),
      (Some(Action::Quit), "Quit Wavo".into()),
    ];
    assert_eq!(got, want);
  }

  /// While a meeting records: its time and Stop Recording, and the meeting icon, which only a
  /// dictation's beats; its warnings and the unfinished meetings on top, each within the menu's
  /// width.
  #[test]
  fn a_meeting_shows_in_the_menu_and_the_icon() {
    let fine = System { accessibility: true, ..System::default() };
    let mut s = Status::default();
    let quiet = "no sound from other apps for 2 minutes";
    s.meeting = Some(MeetingStatus {
      began: Instant::now() - Duration::from_secs(65),
      dir: PathBuf::new(),
      mic: "MacBook Pro Microphone".into(),
      system: String::new(),
      mic_paused: false,
      warnings: vec![quiet.into()],
    });
    let list = warnings(&fine, "f5", &s);
    let got: Vec<_> = list.iter().map(|w| (w.id, w.text.as_str(), w.action)).collect();
    assert_eq!(got, [(Warn::Status, "No sound from other apps for 2 minutes", false)]);
    let got = items(&s, &list, None);
    assert_eq!(got[2], (Some(Action::MeetingTime), "● Recording 1:05".into()));
    assert_eq!(got[3], (Some(Action::StopMeeting), "Stop Recording".into()));
    assert!(!menu(&s, &list, None).items()[2].is_enabled(), "the time");
    assert_eq!(icon(&s, &list), Icon::Meeting, "over the warning");
    s.state = Phase::Recording;
    assert_eq!(icon(&s, &list), Icon::Recording, "a dictation's first");
    s.state = Phase::Idle;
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

    // One waiting for a model of meetings: a click shows its download.
    s.meetings = Meetings { waits_for: Some(crate::engine::diarizer()), ..Meetings::default() };
    let list = warnings(&fine, "f5", &s);
    let got: Vec<_> = list.iter().map(|w| (w.id, w.text.clone(), w.action)).collect();
    assert_eq!(got, [(Warn::Waits, "Transcript waits for a download…".into(), true)]);
  }

  /// An update with news shows on top, over a divider.
  #[test]
  fn an_update_shows_on_top() {
    let s = Status::default();
    assert!(!items(&s, &[], Some(&State::Idle)).iter().any(|i| i.0 == Some(Action::Update)));
    let available = items(&s, &[], Some(&State::Available(Release::test("1.2.0"))));
    assert_eq!(available[0], (Some(Action::Update), "Update Available: v1.2.0…".into()));
    assert_eq!(available[1], (None, String::new()));
  }

  #[test]
  fn the_update_items_say_what_goes_on() {
    let r = || Release::test("1.2.0");
    let label = |s: State| update_item(&s).map(|i| i.label().to_owned());
    assert_eq!([State::Idle, State::Checking, State::UpToDate].map(label), [None, None, None]);
    assert_eq!(label(State::Available(r())).unwrap(), "Update Available: v1.2.0…");
    assert_eq!(label(State::Downloading(r(), 42)).unwrap(), "Downloading Update: 42%");
    assert_eq!(label(State::Restarting(r())).unwrap(), "Restarting to Update…");
    assert_eq!(label(State::Failed(None, "offline".into())).unwrap(), "Update Failed…");
    assert_eq!(label(State::Relaunched("the swap failed".into())).unwrap(), "Update Failed…");
  }
}
