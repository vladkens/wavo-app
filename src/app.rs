// Copyright (c) vladkens | MIT License | https://github.com/vladkens/wavo-app

//! The menu bar app on nimbo: the tray with its menu, the hotkeys that feed the session, the HUD,
//! and the settings window when the person asks for it (the menu, a second launch, the app opened
//! again) or, at a launch that is not at login, when a permission or a model is missing. Nothing
//! else opens a window or takes the focus: problems show in the HUD, the icon, the menu and the
//! log.
//!
//! The main thread owns the app (`APP`); other threads reach it through nimbo's [Proxy]. The main
//! thread never waits for the session: what needs its answer runs on a thread of its own, as do
//! the update's check, download and install ([updater]).

use std::cell::RefCell;
use std::path::{Path, PathBuf};
use std::rc::Rc;
use std::sync::atomic::{AtomicBool, AtomicU64, Ordering};
use std::sync::{Arc, Mutex, OnceLock};
use std::time::{Duration, Instant, SystemTime};

use anyhow::{Context, Result};
use nimbo::activity::{self, Activity, ActivityOptions};
use nimbo::clipboard::{Clipboard, SystemClipboard};
use nimbo::focus::{self, Focused};
use nimbo::hotkey::{Edge, Hotkeys, Listener};
use nimbo::instance::{self, Claim, Instance};
use nimbo::paste::{self, PORTAL_WAIT, Paste};
use nimbo::permissions::{self, Access, Pane};
use nimbo::system::Change;
use nimbo::tray::Tray;
use nimbo::{
  Alert, Binding, ButtonRole, Cx, Event, Frame, Hotkey, Locale, Main, Menu, Proxy, Ui, Window,
  autostart, input_source, t,
};
use shipo::{Release, Staged};
use tracing::{error, info, warn};
use wavo::hub::{Hub, ModelInfo};

use crate::call_detect::{Call, Calls, Sample};
use crate::call_prompt::{self, Answer, Ask, Notice, OFFER_FOR, STOP_IN};
use crate::history::{self, History};
use crate::hud::{self, Hud, Mode, Show};
use crate::menu::{self, Action, Icon, Warn, Warning};
use crate::session::{self, Handle, Input, NotPasted, Phase, Request, Session, TextOutput, Update};
use crate::settings::{self, HudPosition, Settings};
use crate::updater::{Act, State, Updater};
use crate::window::{
  self, Check, Download, Downloads, Export, Found, Import, Page, Pick, Tab, Transfer, Wavo,
};
use crate::{INFO, accessibility, audio, engine, input_method, transfer, updater};

// How often Accessibility is checked while it is missing or the event tap is not running.
const ACCESS_POLL: Duration = Duration::from_secs(2);
/// How long after the login the system may still start its login items.
#[cfg(target_os = "macos")]
const LOGIN: Duration = Duration::from_secs(120);
// How long the session waits for the main thread to paste or copy; on Wayland nimbo's PORTAL_WAIT,
// as the first paste waits for the desktop's dialog there.
const MAIN_WAIT: Duration = Duration::from_secs(3);
// The system's changes the settings window shows (its Microphone row): the microphones, and on
// macOS the lid, which cuts the built-in one off ([audio::lid_closed]). The keyboard's input
// source too where the system tells it ([input_source::available]): a dictation may follow its
// language, the session's.
const WATCHED: &[Change] = match cfg!(target_os = "macos") {
  true => &[Change::AudioInputs, Change::DefaultInput, Change::Lid],
  false => &[Change::AudioInputs, Change::DefaultInput],
};

thread_local! {
  static APP: RefCell<Option<App>> = const { RefCell::new(None) };
}

static PROXY: OnceLock<Proxy> = OnceLock::new();
// Accessibility's prompt showed in this run: Allow opens System Settings from then on.
static ASKED_ACCESSIBILITY: AtomicBool = AtomicBool::new(false);

fn proxy() -> &'static Proxy {
  PROXY.get().unwrap()
}

/// Runs `f` with the app, unless it is gone (quitting) or borrowed further up the stack.
fn with_app<R>(f: impl FnOnce(&mut App) -> R) -> Option<R> {
  APP.with(|cell| match cell.try_borrow_mut() {
    Ok(mut app) => app.as_mut().map(f),
    Err(_) => {
      warn!("the app is busy: a nested call was dropped");
      None
    }
  })
}

/// The hotkeys' places in [Hotkeys::set]: the dictation's, and the last dictation's insert.
const DICTATE: usize = 0;
const INSERT: usize = 1;
/// From the insert shortcut's release on Wayland, which its first key up makes, to its last key up.
const KEYS_UP: Duration = Duration::from_millis(300);

struct App {
  tray: Tray<Action>,
  icon: Icon,
  menu: Menu<Action>,
  hotkeys: Hotkeys,
  hud: HudWindow,
  /// The language of the texts ([Settings::locale]), the one nimbo was told.
  locale: Locale,
  handle: Handle,
  home: PathBuf,
  hub: Hub,
  update: Option<Update>,
  window: Option<Window<Keyed>>,
  downloads: Downloads,
  export: Arc<Mutex<Option<Export>>>,
  import: Arc<Mutex<Option<Import>>>,
  // The models downloaded and the microphones, as the menu last opened.
  found: Vec<Found>,
  pick: Pick,
  devices: Vec<audio::Device>,
  lid_closed: bool,
  /// What the window reads: one connection on the main thread, besides the session's, to the
  /// history it uses.
  history: Option<Rc<History>>,
  /// The session's history is the one in memory: this one too, unless it could not open.
  in_memory: bool,
  accessibility: bool,
  // The hotkey listener may start: everywhere but where it asks the person
  // ([nimbo::hotkey::start_asks]) before they chose the menu's Allow the Hotkey… once.
  may_listen: bool,
  microphone: Access,
  asked_microphone: bool,
  /// Recording other apps' sound, for meetings (macOS).
  system_audio: Access,
  asked_system_audio: bool,
  // The paste may read the clipboard to restore it.
  clipboard: bool,
  fake_mic: bool,
  fake_system: bool,
  updater: Arc<Mutex<Updater>>,
  /// The update downloaded, put in place once no dictation runs.
  staged: Option<Staged>,
  /// The installer runs: the app quits once no dictation runs, [QUIT_WAIT] at the latest.
  quitting: bool,
  /// Held while a meeting records.
  awake: Option<Activity>,
  /// The calls other apps are in, which ask to record or press Record Meeting, and count down to
  /// Stop Recording.
  calls: Calls,
  /// The call's notice that shows ([call_prompt]).
  notice: Option<Shown>,
  /// The notices shown so far: a timer answers only the one it was set for.
  notices: u64,
  /// Secure Input was on at the last refresh: looked at again every [ACCESS_POLL] until it is off,
  /// as nothing tells when it ends. The lock screen after a sleep turns it on, and a refresh then
  /// (a timer due during the sleep) left the warning icon until the menu opened.
  secure_poll: bool,
  session: Session,
}

/// A call's notice on screen: its window, what it asks and its number.
struct Shown {
  window: Window<Notice>,
  ask: Ask,
  id: u64,
}

/// The HUD's window, the screen edge it was opened at and whether it has room for the live text.
struct HudWindow {
  window: Window<Hud>,
  position: HudPosition,
  live: bool,
}

/// How long a dictation the installer found running may go on: shipo's installer waits 30 s for
/// the app to quit.
const QUIT_WAIT: Duration = Duration::from_secs(25);

/// Returns at once when another instance runs for the same home (it opens its settings), else when
/// the app quits. `updated`: the failure of the update that started this app, from
/// [shipo::finish].
pub fn run(updated: Option<shipo::Error>) -> Result<()> {
  let config = session::Config::from_env();
  let home = config.home.clone();
  std::fs::create_dir_all(&home).with_context(|| format!("create {}", home.display()))?;
  let claim = instance::claim_in(&home).with_context(|| format!("claim {}", home.display()))?;
  let instance = match claim {
    Claim::Primary(instance) => instance,
    Claim::Running => {
      let opened = instance::send_in(&home, instance::OPEN).is_ok();
      let name = INFO.name();
      eprintln!("{name} is already running for {} (settings opened: {opened})", home.display());
      return Ok(());
    }
  };

  if config.fake_mic.is_none() {
    audio::warm_up();
  }

  info!("wavo-app {} for {}", crate::VERSION, home.display());
  let mut started = Ok(());
  nimbo::app(INFO, |main| {
    // Also on a quit the system asks for (logout), after which `nimbo::app` does not return.
    main.on_quit(|_| shutdown());
    if let Err(e) = start(main, config, instance, updated) {
      error!("Wavo could not start: {e:#}");
      started = Err(e);
      main.quit();
    }
  });
  started
}

fn start(
  main: &mut Main,
  config: session::Config,
  instance: Instance,
  updated: Option<shipo::Error>,
) -> Result<()> {
  let _ = PROXY.set(main.proxy());
  // Linux only: the dock, Wayland's window icon and the portals' dialogs find the app by it.
  if installed() {
    match nimbo::desktop::install(&INFO, &crate::LAUNCHER) {
      Ok(true) => info!("the launcher entry written"),
      Ok(false) => {}
      Err(e) => warn!("the launcher entry: {e}"),
    }
  }

  // Asked once: shipo tries a staging folder beside the app. Never Wavo Dev, which a release would
  // replace by Wavo, even when built on a release's commit.
  let supported = shipo::faking()
    || installed()
      && !cfg!(wavo_dev)
      && !updater::dev(crate::VERSION)
      && shipo::supported().inspect_err(|e| info!("updates: {e}")).is_ok();
  let (fake_mic, fake_system) = (config.fake_mic.is_some(), config.fake_system.is_some());
  let (home, hub) = (config.home.clone(), config.hub.clone());
  let observer = Box::new(|update: Update| {
    proxy().post(move |main| _ = with_app(|app| app.on_update(main, update)))
  });
  // The language before any text: the session's warnings are made in it. nimbo reads the
  // catalogs from a window's config, so the HUD opens first, hidden.
  let locale = Settings::locale_at(&home.join(settings::FILE));
  main.set_locale(locale);
  let hud = open_hud(main, HudPosition::default(), false);
  // Before the session, which asks whether it types.
  input_method::update();
  let session = Session::start(config, GuiOutput, observer)?;
  let handle = session.handle();
  // The session has not told its settings yet: they are read from the file.
  let (saved, unread) = Settings::load(&home.join(settings::FILE));
  // After the session's: it creates and migrates the history.
  let in_memory = saved.history_retention.in_memory();
  let history = open_history(&home, in_memory);
  let hotkeys = {
    let handle = handle.clone();
    Hotkeys::new(move |edge| {
      let which = match edge {
        Edge::Down { which, .. } | Edge::Up { which, .. } | Edge::Aborted { which } => which,
        _ => DICTATE,
      };
      match Input::from_edge(edge) {
        Some(input) if which == INSERT => return insert_key(&handle, input),
        Some(input) => handle.input(input),
        None => {}
      }

      // The layout as the key goes down and up, ahead of its change, which nimbo tells once a
      // burst of them ends: a switch just before the release decides the recording.
      proxy().post(|_| _ = with_app(App::tell_keyboard));
    })
  };

  // `open` shows the settings (the reopen hook below) and `quit` quits: nimbo's.
  let toggle = handle.clone();
  // `wavo-app meeting …` does what the menu's items do.
  main.serve(instance, move |main, cmd| match cmd.name.as_str() {
    instance::OPEN | instance::QUIT => {}
    "toggle" => {
      _ = with_app(App::tell_keyboard);
      toggle.input(session::Input::Toggle);
    }
    "meeting-start" => chosen(main, Action::RecordMeeting),
    "meeting-stop" => chosen(main, Action::StopMeeting),
    "meeting-pause-mic" => chosen(main, Action::PauseMic(true)),
    "meeting-resume-mic" => chosen(main, Action::PauseMic(false)),
    other => warn!("unknown command {other:?}"),
  })?;

  // Windows and Linux start the program their entry names: after an update or a move that is the
  // old one, or none, while General still says On. The entry is written again for this one.
  if !cfg!(target_os = "macos") && installed() {
    spawn("autostart", || {
      let wanted = autostart::state(&INFO).is_ok_and(|s| s.wanted());
      if wanted && let Err(e) = autostart::set(&INFO, true) {
        warn!("launch at login: {e}");
      }
    });
  }

  let tray = Tray::new(Icon::Idle.tray(), &Icon::Idle.description());
  tray.on_open(|_, _| _ = with_app(App::menu_opening));
  tray.on_item(|main, _, action| chosen(main, action));
  let mut app = App {
    tray,
    icon: Icon::Idle,
    menu: Menu::default(),
    hotkeys,
    hud,
    locale,
    handle,
    home,
    hub,
    update: None,
    window: None,
    downloads: Downloads::default(),
    export: Arc::default(),
    import: Arc::default(),
    found: Vec::new(),
    pick: Pick::default(),
    devices: audio::devices(),
    lid_closed: audio::lid_closed(),
    history,
    in_memory,
    accessibility: false,
    may_listen: !nimbo::hotkey::start_asks() || saved.hotkey_portal,
    microphone: permissions::microphone(),
    asked_microphone: false,
    system_audio: permissions::system_audio(),
    asked_system_audio: false,
    clipboard: SystemClipboard.readable(),
    fake_mic,
    fake_system,
    updater: Arc::new(Mutex::new(Updater::new(supported))),
    staged: None,
    quitting: false,
    awake: None,
    calls: Default::default(),
    notice: None,
    notices: 0,
    secure_poll: false,
    session,
  };
  if let Some(e) = updated {
    warn!("update: {e}");
    app.updater.lock().unwrap().relaunched(updater::why(&e));
  }

  app.check_access();
  app.read_models();
  if supported {
    proxy().post(|_| _ = with_app(App::update_tick));
  }

  // Nothing is asked at launch: Permissions' buttons ask. Never at a launch at login. Where the
  // desktop shows no tray icon, the window is the only way in.
  let missing = app.stuck(&saved) || look_at_tray().is_some();
  let missing = missing && !(may_launch_at_login() && just_logged_in());
  let restarted = accessibility::restarted();
  // Once, at a launch at login too: an update restarts the app of whoever has that on.
  // Not over a settings file that didn't parse: saving would lose it.
  let offer = unread.is_none();
  let offer = offer && offers_typing(&saved, input_method::status(), app.accessibility);
  if offer {
    app.handle.edit_settings(|s| s.typing_offered = true);
  }

  let session = app.handle.clone();
  APP.with(|cell| *cell.borrow_mut() = Some(app));
  main.on_reopen(|main| open_window(main, None));
  main.on_quit_request(|main| {
    let recording = with_app(|app| app.meeting()).unwrap_or(false);
    if recording {
      ask_quit(main);
    }

    !recording
  });
  // Only the open windows read them again ([Wavo]'s event). The menu reads them as it opens, and
  // its `mic:i` items index the list it shows: read again while it is open, a click would pick
  // from another list. The session hears of a microphone that came or went (an unplug) or of
  // another default, of the keyboard layout's language, and of sleep: a meeting's clock stands
  // still meanwhile.
  let mut watched = WATCHED.to_vec();
  if input_source::available() {
    watched.push(Change::InputSource);
  }

  watched.extend([Change::Sleep, Change::Wake]);
  let watch = main.watch(&watched, move |_: &mut Main, change| match change {
    Change::AudioInputs | Change::DefaultInput | Change::Lid => session.inputs_changed(),
    Change::Sleep => session.asleep(true),
    Change::Wake => session.asleep(false),
    Change::InputSource => {
      _ = with_app(App::tell_keyboard);
    }
    _ => {}
  });
  if let Err(e) = watch {
    warn!("system changes: {e}");
  }

  _ = with_app(App::tell_keyboard);
  watch_calls();

  if missing || offer || restarted {
    proxy().post(|main| open_window(main, Some(Page::Settings(Tab::Permissions))));
  }

  Ok(())
}

/// Each look at the apps' sound goes through the call rule, whose starts and ends go to [called];
/// the reader hears back whether a call was on at the look before, as the main thread steps it
/// later.
fn watch_calls() {
  #[cfg(target_os = "linux")]
  use crate::call_detect::linux::watch;
  #[cfg(target_os = "macos")]
  use crate::call_detect::macos::watch;
  #[cfg(windows)]
  use crate::call_detect::windows::watch;

  let on = Arc::new(AtomicBool::new(false));
  let watched = watch(move |now, samples| {
    let seen = on.clone();
    proxy().post(move |main| {
      let call = with_app(|app| {
        let call = app.call(now, &samples);
        seen.store(app.calls.on, Ordering::Relaxed);
        call
      });
      if let Some(Some(call)) = call {
        info!("calls: {call:?}");
        called(main, call);
      }
    });
    on.load(Ordering::Relaxed)
  });
  if let Err(e) = watched {
    warn!("calls: {e}");
  }
}

/// A call's start asks whether to record it or records it, as Settings › General's Record calls
/// says; the end of the call a recording saw counts down to its stop.
fn called(main: &mut Main, call: Call) {
  let settings = with_app(|app| {
    let s = &app.update.as_ref()?.settings;
    Some((s.meetings_calls, s.meetings_stop_with_call, s.hud_position))
  });
  let Some(Some((calls, stop, hud))) = settings else { return };
  match call {
    Call::Started(app) => match calls {
      settings::OnCall::Ask => notify(main, Ask::Record(app), hud),
      settings::OnCall::Always => chosen(main, Action::RecordMeeting),
      settings::OnCall::Never => {}
    },
    Call::Ended if stop => notify(main, Ask::Stop, hud),
    Call::Ended => {}
  }
}

/// Shows the notice of `ask` at the tray icon in place of any other; its time running out answers
/// it.
fn notify(main: &mut Main, ask: Ask, hud: HudPosition) {
  let Some((id, icon)) = with_app(|app| {
    app.close_notice();
    app.notices += 1;
    (app.notices, app.tray.frame())
  }) else {
    return;
  };

  let answer = move |a| proxy().post(move |main| answered(main, id, a));
  let window =
    main.open(&call_prompt::config(icon, hud), Notice::new(ask.clone(), icon.is_some(), answer));
  window.front();
  let (wait, timeout) = match ask {
    Ask::Record(_) => (OFFER_FOR, Answer::NotNow),
    Ask::Stop => (STOP_IN, Answer::Stop),
  };
  proxy().after(wait, move |main| answered(main, id, timeout));
  with_app(|app| app.notice = Some(Shown { window, ask, id }));
}

/// The answer to the notice `id`, the person's or its time's: the notice goes and the answer acts.
/// One gone already, or replaced, does nothing. The end of a call's countdown closed only hides:
/// its time still stops the recording.
fn answered(main: &mut Main, id: u64, answer: Answer) {
  let hid = with_app(|app| {
    let n = app.notice.as_ref().filter(|n| n.id == id && n.ask == Ask::Stop)?;
    (answer == Answer::Close).then(|| n.window.hide())
  });
  if let Some(Some(())) = hid {
    info!("calls: the countdown hidden");
    return;
  }

  let ask = with_app(|app| {
    let shown = app.notice.take_if(|n| n.id == id)?;
    shown.window.close();
    Some(shown.ask)
  });
  let Some(Some(ask)) = ask else { return };
  info!("calls: {answer:?} to {ask:?}");
  match (answer, ask) {
    (Answer::Record, _) => chosen(main, Action::RecordMeeting),
    (Answer::Stop, _) => chosen(main, Action::StopMeeting),
    (Answer::Never, Ask::Record(app)) => {
      with_app(|a| a.handle.edit_settings(move |s| s.meetings_ignored_apps.push(app)));
    }
    (Answer::Never | Answer::NotNow | Answer::Keep | Answer::Close, _) => {}
  }
}

/// nimbo does not tell a launch at login from the person's: a login item may be one.
fn may_launch_at_login() -> bool {
  matches!(autostart::state(&INFO), Ok(autostart::State::Enabled))
}

/// The person logged in less than [LOGIN] ago, so a login item's launch may be the system's; also
/// where it isn't known.
#[cfg(target_os = "macos")]
fn just_logged_in() -> bool {
  // SAFETY: the main thread alone reads the entries, each before the next call; `ut_line` is
  // compared within its own length.
  let at = unsafe {
    libc::setutxent();
    let mut at = None;
    while let Some(e) = libc::getutxent().as_ref() {
      let console =
        e.ut_line.iter().zip(c"console".to_bytes_with_nul()).all(|(a, b)| *a as u8 == *b);
      if e.ut_type == libc::USER_PROCESS && console {
        at = at.max(u64::try_from(e.ut_tv.tv_sec).ok());
      }
    }

    libc::endutxent();
    at
  };
  let since = at.and_then(|s| (SystemTime::UNIX_EPOCH + Duration::from_secs(s)).elapsed().ok());
  since.is_none_or(|t| t < LOGIN)
}

#[cfg(not(target_os = "macos"))]
fn just_logged_in() -> bool {
  true
}

fn open_hud(main: &mut Main, position: HudPosition, live: bool) -> HudWindow {
  let hidden = || proxy().post(|_| _ = with_app(App::hud_hidden));
  let window = main.open(&hud::config(position, live), Hud::new(position, hidden));
  HudWindow { window, position, live }
}

/// The session keeps a recording in progress; nimbo then lets the instance's lock go as the loop
/// ends, so the next instance does not find this one's dictation unfinished, and puts back the
/// clipboard a paste holds.
fn shutdown() {
  let Some(app) = APP.with(|cell| cell.borrow_mut().take()) else { return };
  info!("wavo-app: quit");
  drop(app.session);
  if RESTART.load(Ordering::Relaxed)
    && let Err(e) = accessibility::reopen()
  {
    warn!("restart: {e}");
  }
}

/// This quit is Permissions' Restart: Wavo opens again.
static RESTART: AtomicBool = AtomicBool::new(false);

fn restart(main: &mut Main) {
  info!("restarting: Accessibility doesn't show");
  RESTART.store(true, Ordering::Relaxed);
  chosen(main, Action::Quit);
}

fn chosen(main: &mut Main, action: Action) {
  match action {
    Action::Mic(i) => _ = with_app(|app| app.choose_mic(i)),
    Action::Model(name) => {
      info!("model {name} chosen in the menu");
      with_app(|app| app.handle.edit_settings(move |s| s.model = Some(name.to_owned())));
    }
    Action::CopyLast => _ = with_app(App::copy_last),
    Action::Update => open_window(main, Some(Page::Updates)),
    Action::RecordMeeting => {
      _ = with_app(|app| {
        app.pull_meetings();
        app.request(Request::StartMeeting);
      })
    }
    Action::StopMeeting => _ = with_app(|app| app.request(Request::StopMeeting)),
    Action::PauseMic(paused) => _ = with_app(|app| app.request(Request::PauseMic(paused))),
    Action::Warning(Warn::Unfinished(i)) => unfinished(main, i),
    Action::Warning(Warn::FailedMeeting(i)) => failed_meeting(main, i),
    Action::Models | Action::Warning(Warn::Download | Warn::Model) => {
      open_window(main, Some(Page::Settings(Tab::Models)))
    }
    Action::Warning(Warn::Waits) => {
      open_window(main, None);
      with_window(Wavo::show_waiting);
    }
    Action::Open => open_window(main, None),
    Action::MeetingTime => open_window(main, Some(Page::Meetings)),
    Action::Quit if with_app(|app| app.meeting()) == Some(true) => ask_quit(main),
    Action::Quit => main.quit(),
    Action::Warning(Warn::Accessibility | Warn::Typing | Warn::Microphone) => {
      open_window(main, Some(Page::Settings(Tab::Permissions)))
    }
    Action::Warning(Warn::SecureInput | Warn::Hotkey) => {
      open_window(main, Some(Page::Settings(Tab::General)))
    }
    Action::Warning(Warn::Clipboard) => allow(Pane::Pasteboard),
    Action::Warning(Warn::SystemAudio) => allow(Pane::SystemAudio),
    Action::Warning(Warn::HotkeyPortal) => _ = with_app(App::allow_portal),
    Action::Warning(Warn::PastePortal) => allow_paste(),
    Action::MicNote
    | Action::ModelChosen
    | Action::NoModels
    | Action::MeetingNote
    | Action::Warning(Warn::Status) => {}
  }
}

/// Quit while a meeting records: it stops with the app, or the app stays. Also the answer to a quit
/// the system asked ([Main::on_quit_request]).
fn ask_quit(main: &mut Main) {
  let alert = Alert::new(&t!("Stop recording the meeting and quit?"))
    .message(&t!("What was recorded is kept."))
    .button(&t!("Stop and Quit"), ButtonRole::Confirm, true)
    .button(&t!("Cancel"), ButtonRole::Cancel, false);
  main.alert(alert, |main, answer| match answer.action {
    Some(true) => main.quit(),
    _ => {
      RESTART.store(false, Ordering::Relaxed);
      main.cancel_quit()
    }
  });
}

/// An unfinished meeting, the `i`th: Finish, Delete or Later.
fn unfinished(main: &mut Main, i: usize) {
  let found = with_app(|app| app.update.as_ref()?.status.meetings.unfinished.get(i).cloned());
  let Some(u) = found.flatten() else { return };
  let when = menu::started(u.started_at, history::now_ms());
  let name = INFO.name();
  let alert = Alert::new(&t!("Unfinished meeting from {when}", when))
    .message(&t!(
      "{name} quit while recording it. Finish transcribes what was recorded; Delete removes it.",
      name
    ))
    .button(&t!("Finish"), ButtonRole::Confirm, Some(Request::FinishMeeting(u.dir.clone())))
    .button(&t!("Delete"), ButtonRole::Destructive, Some(Request::DeleteMeeting(u.dir)))
    .button(&t!("Later"), ButtonRole::Cancel, None);
  ask_meeting(main, alert);
}

/// A meeting whose transcription failed, the `i`th: Try Again, Delete or Later.
fn failed_meeting(main: &mut Main, i: usize) {
  let found = with_app(|app| app.update.as_ref()?.status.meetings.failed.get(i).cloned());
  let Some(f) = found.flatten() else { return };
  let when = menu::failed_when(&f, history::now_ms());
  let alert = Alert::new(&t!("Transcript of {when} failed", when))
    .message(&t!(
      "{error}\n\nTry Again goes on from where it stopped; Delete removes the meeting with its \
      recording.",
      error = f.error
    ))
    .button(&t!("Try Again"), ButtonRole::Confirm, Some(Request::RetryMeeting(f.dir.clone(), None)))
    .button(&t!("Delete"), ButtonRole::Destructive, Some(Request::DeleteMeeting(f.dir)))
    .button(&t!("Later"), ButtonRole::Cancel, None);
  ask_meeting(main, alert);
}

/// A meeting's alert: its button's request goes to the session.
fn ask_meeting(main: &mut Main, alert: Alert<Option<Request>>) {
  main.alert(alert, |_, answer| {
    if let Some(Some(request)) = answer.action {
      with_app(|app| app.request(request));
    }
  });
}

/// The menu's Allow Paste… on Wayland: the desktop's RemoteDesktop portal asks the person now, not
/// at the first paste. Its session starts with the first look at the clipboard, which waits for the
/// answer in a nested main loop: outside the app's borrow.
fn allow_paste() {
  let _ = SystemClipboard.snapshot();
  with_app(App::refresh);
}

/// Opens the settings window on `page` (or where it was), or brings it to the front.
fn open_window(main: &mut Main, page: Option<Page>) {
  let open = with_app(|app| app.window.clone()).flatten().filter(Window::is_open);
  if let Some(w) = open {
    w.with(|Keyed(wavo)| {
      if let Some(page) = page {
        wavo.show(page);
      }

      wavo.refresh();
    });
    w.front();
    return;
  }

  let Some((shell, update, hub, home, history)) = with_app(|app| {
    let shell = AppShell {
      home: app.home.clone(),
      handle: app.handle.clone(),
      hub: app.hub.clone(),
      downloads: app.downloads.clone(),
      export: app.export.clone(),
      import: app.import.clone(),
      updater: app.updater.clone(),
      check: Arc::default(),
    };
    (shell, app.update.clone(), app.hub.clone(), app.home.clone(), app.history.clone())
  }) else {
    return;
  };

  // Before the session's first update (the window at launch), the saved settings.
  let settings = match &update {
    Some(u) => u.settings.clone(),
    None => Settings::load(&home.join(settings::FILE)).0,
  };
  let mut wavo = Wavo::new(Box::new(shell), settings.clone(), hub, &home, history);
  if let Some(u) = &update {
    wavo.update(&u.settings, &u.status, u.history);
  }

  // Nothing asked for while no dictation works: Permissions, where that is put right.
  let stuck = || with_app(|app| app.stuck(&settings)).unwrap_or(false);
  let page = page.or_else(|| stuck().then_some(Page::Settings(Tab::Permissions)));
  if let Some(page) = page {
    wavo.show(page);
  }

  let w = main.open(&window::config(), Keyed(wavo));
  // The shortcut recorder may have paused the hotkey.
  w.on_close(|_| {
    KEYED.store(false, Ordering::Release);
    with_app(|app| {
      app.window = None;
      app.hotkeys.pause(false);
    });
  });
  w.front();
  with_app(|app| app.window = Some(w));
}

/// The system's prompt while it can still ask, else the pane in System Settings. Accessibility's
/// prompt (once per run) adds the app to the list, which the pane alone does not.
fn allow(pane: Pane) {
  match pane {
    Pane::Accessibility
      if !accessibility::allowed() && !ASKED_ACCESSIBILITY.swap(true, Ordering::Relaxed) =>
    {
      info!("no Accessibility access: asking for it");
      permissions::request_accessibility();
      with_window(Wavo::access_changed);
    }
    Pane::Microphone if permissions::microphone() == Access::NotDetermined => request_microphone(),
    // Permissions' Allow…: the pane lists the app only once the system asked.
    Pane::SystemAudio if permissions::system_audio() == Access::NotDetermined => {
      with_app(|app| app.asked_system_audio = true);
      request_system_audio();
    }
    _ => {
      if let Err(e) = permissions::open_pane(pane) {
        warn!("open {pane:?}: {e}");
      }
    }
  }
}

/// Permissions' Enable…: the input method installed, then allowed by macOS's sheet in System
/// Settings or selected. Its status is looked at every second until the sheet is answered, ten
/// minutes at most, for the window and the menu.
fn enable_typing() {
  if let Err(e) = input_method::enable() {
    warn!("input method: {e}");
  }

  with_window(Wavo::access_changed);
  let watch = WATCH_TYPING.fetch_add(1, Ordering::Relaxed) + 1;
  watch_typing(watch, input_method::status(), 600);
}

/// The last Enable…'s watch: an earlier one stops.
static WATCH_TYPING: AtomicU64 = AtomicU64::new(0);

/// Until it is allowed and selected (nimbo selects it once allowed).
fn watch_typing(watch: u64, was: Option<nimbo::input_method::Status>, left: u32) {
  use nimbo::input_method::Status;

  proxy().after(Duration::from_secs(1), move |_| {
    let now = input_method::status();
    if now != was {
      info!("input method: {now:?}");
      with_window(Wavo::access_changed);
      with_app(App::refresh);
    }

    let waits = matches!(now, Some(Status::Disabled | Status::Unselected));
    if waits && left > 0 && WATCH_TYPING.load(Ordering::Relaxed) == watch {
      watch_typing(watch, now, left - 1);
    }
  });
}

/// Whether Permissions opens for its new row: the dictations are pasted, through Accessibility, and
/// could be typed instead, which only the person can allow; asked once.
fn offers_typing(
  settings: &Settings,
  typing: Option<nimbo::input_method::Status>,
  accessibility: bool,
) -> bool {
  let off = typing.is_some_and(|s| s != nimbo::input_method::Status::Ready);
  off && accessibility && settings.auto_paste && !settings.typing_offered
}

/// The insert shortcut's edge to the session. On Wayland its press goes once the keys had time to
/// come up: the paste there, keys through the portal, would join the ones still held.
fn insert_key(handle: &Handle, input: Input) {
  if !nimbo::hotkey::start_asks() {
    return handle.insert_key(input);
  }

  if let Input::KeyUp { .. } = input {
    let handle = handle.clone();
    proxy().after(KEYS_UP, move |_| {
      handle.insert_key(Input::KeyDown { at: Instant::now(), repeat: false });
      handle.insert_key(Input::KeyUp { at: Instant::now() });
    });
  }
}

/// Accessibility needs an administrator (the admin group, 80) to allow it: macOS. Asked once; a
/// failed ask counts as an administrator, so nothing is locked.
#[cfg(target_os = "macos")]
fn needs_admin() -> bool {
  static NEEDS: OnceLock<bool> = OnceLock::new();
  *NEEDS.get_or_init(|| {
    // By name `id -G` asks Open Directory: getgroups and a bare `id -G` stop at 16 groups.
    let sh = r#"/usr/bin/id -G "$(/usr/bin/id -un)""#;
    let out = std::process::Command::new("/bin/sh").args(["-c", sh]).output();
    let groups = match out {
      Ok(out) if out.status.success() => String::from_utf8_lossy(&out.stdout).into_owned(),
      _ => return false,
    };

    !groups.split_whitespace().any(|g| g == "80")
  })
}

#[cfg(not(target_os = "macos"))]
fn needs_admin() -> bool {
  false
}

/// The system's prompt for other apps' sound; the menu and the window hear the answer.
fn request_system_audio() {
  info!("asking for system audio access");
  permissions::request_system_audio(|granted| {
    info!("system audio access {}", if granted { "granted" } else { "denied" });
    proxy().post(|_| {
      with_app(|app| {
        app.system_audio = permissions::system_audio();
        app.refresh();
      });
      with_window(Wavo::access_changed);
    });
  });
}

fn request_microphone() {
  info!("asking for microphone access");
  permissions::request_microphone(|granted| {
    info!("microphone access {}", if granted { "granted" } else { "denied" });
    proxy().post(|main| {
      with_app(|app| app.microphone_answered(main));
      with_window(Wavo::access_changed);
    });
  });
}

/// Why the desktop shows no tray icon, as [look_at_tray] last found.
static NO_TRAY: Mutex<Option<String>> = Mutex::new(None);

/// Asks the desktop whether it shows a tray icon (Linux: a D-Bus call); elsewhere it always does.
fn look_at_tray() -> Option<String> {
  let why = match cfg!(target_os = "linux") {
    true => nimbo::tray::available().err().map(|e| e.to_string()),
    false => None,
  };
  let was = std::mem::replace(&mut *NO_TRAY.lock().unwrap(), why.clone());
  match &why {
    Some(why) if was.is_none() => warn!("no tray icon: {why}"),
    None if was.is_some() => info!("the tray icon shows"),
    _ => {}
  }

  why
}

/// The person's Wavo, not a test or a build run with its own `WAVO_HOME`: only it writes the
/// desktop's entries for the app (launcher, login), which a build would take over.
fn installed() -> bool {
  std::env::var_os("WAVO_HOME").is_none()
}

/// No dictation runs, nor a meeting records.
fn idle(update: &Update) -> bool {
  update.status.state == Phase::Idle && update.status.meeting.is_none()
}

fn spawn(name: &str, f: impl FnOnce() + Send + 'static) {
  std::thread::Builder::new().name(name.into()).spawn(f).unwrap();
}

/// Redraws the settings window if it is open, for progress: not retried while the window is busy,
/// where it piles up.
/// Downloads `model` into `hub`, as the Models page shows it; the end of a model of meetings, the
/// voice activity detector or the diarizer, tells the session too, whose meetings may wait for it.
fn pull(downloads: &Downloads, hub: Hub, handle: &Handle, model: &'static ModelInfo) {
  let handle = handle.clone();
  downloads.pull(hub, model, move |ended| {
    if !ended {
      return redraw();
    }

    if model.vad() || model.diarization() {
      handle.check_model();
    }

    proxy().post(|_| _ = with_app(App::read_models));
    with_window(Wavo::models_changed);
  });
}

fn redraw() {
  proxy().post(|_| {
    if let Some(w) = with_app(|app| app.window.clone()).flatten() {
      w.redraw();
    }
  });
}

/// Runs `f` on the settings window if it is open; while the window is busy further up the stack (a
/// pop-up's menu runs its own loop), again a moment later.
fn with_window(f: impl FnOnce(&mut Wavo) + Send + 'static) {
  proxy().post(|_| {
    let Some(w) = with_app(|app| app.window.clone()).flatten() else { return };
    let mut f = Some(f);
    w.with(|Keyed(wavo)| f.take().map(|f| f(wavo)));
    if let Some(f) = f.filter(|_| w.is_open()) {
      proxy().after(Duration::from_millis(50), |_| with_window(f));
    }
  });
}

/// The window's app, which tells [KEYED].
struct Keyed(Wavo);

/// The window has the keys: where the OS doesn't tell which app the person types in (Wayland), a
/// dictation then goes to it ([GuiOutput::own]).
static KEYED: AtomicBool = AtomicBool::new(false);

impl nimbo::App for Keyed {
  fn event(&mut self, cx: &mut Cx, ev: &Event) -> bool {
    if let Event::Focus(on) = ev {
      KEYED.store(*on, Ordering::Release);
    }

    self.0.event(cx, ev)
  }

  fn keymap(&self) -> &[Binding] {
    self.0.keymap()
  }

  fn view<'a>(&'a mut self, ui: &mut Ui<'a>) {
    self.0.view(ui);
  }

  fn paint(&mut self, f: &mut Frame) {
    self.0.paint(f);
  }
}

/// The history saved in `home`, or the one in memory; `None` when it could not open.
fn open_history(home: &Path, in_memory: bool) -> Option<Rc<History>> {
  History::open_as(home, in_memory).inspect_err(|e| warn!("the history: {e:#}")).ok().map(Rc::new)
}

impl App {
  /// The keyboard layout's language, for a dictation that follows it.
  fn tell_keyboard(&mut self) {
    let language = input_source::current().and_then(|s| s.language);
    self.handle.keyboard(language.map(settings::model_language));
  }

  fn on_update(&mut self, main: &mut Main, update: Update) {
    // The windows redraw in the new language; the menu and the tooltip are made again below and
    // the session's warnings once it checks the model again.
    let locale = update.settings.locale();
    if locale != self.locale {
      self.locale = locale;
      main.set_locale(locale);
      self.tray.set_tooltip(&self.icon.description());
      self.handle.check_model();
    }

    // The session took the other history: the menu reads it from now on, the window too.
    if update.status.in_memory != self.in_memory {
      self.in_memory = update.status.in_memory;
      self.history = open_history(&self.home, self.in_memory);
    }

    // The latest update when it runs: a retry must not put the window back to an older one.
    if self.window.is_some() {
      with_window(|prefs| {
        if let Some(u) = with_app(|app| app.update.clone()).flatten() {
          prefs.update(&u.settings, &u.status, u.history);
        }
      });
    }

    let status = &update.status;
    // A meeting's start asks for the microphone as a dictation's does, and for the system's audio.
    let before = self.update.as_ref().and_then(|u| u.status.meeting.as_ref());
    if status.meeting.is_some() && before.is_none() {
      self.ask_microphone();
      self.ask_system_audio();
    }

    // Its download again after a restart or the setting turned on; a failed one waits for Retry.
    if let Some(model) = status.meetings.waits_for
      && self.downloads.get(model.name).is_none()
    {
      pull(&self.downloads, self.hub.clone(), &self.handle, model);
    }

    // No idle sleep nor App Nap while a meeting records or is transcribed.
    let busy = status.meeting.is_some() || status.meetings.transcribing.is_some();
    match (busy, &self.awake) {
      (true, None) => {
        let reason = "Recording or transcribing a meeting";
        self.awake = Some(activity::begin(ActivityOptions::USER_INITIATED, reason));
      }
      (false, Some(_)) => self.awake = None,
      _ => {}
    }

    self.settle_notice(status.meeting.is_some());

    let insert = update.settings.insert_hotkey.as_deref();
    let hotkeys = [Some(update.settings.hotkey.as_str()), insert];
    let hotkeys = hotkeys.map(|h| h.and_then(|h| Hotkey::parse(h).ok()));
    let _ = self.hotkeys.set(&hotkeys); // an error shows in the menu
    self.hotkeys.escape(status.state != Phase::Idle);
    let shown = self.hud.window.with(|h| h.mode()).unwrap_or(Mode::Hidden);
    let show = match status.state {
      Phase::Recording => {
        let recording = self.update.as_ref().is_some_and(|u| u.status.state == Phase::Recording);
        if !recording {
          self.ask_microphone();
          // Turned off in System Settings meanwhile: the paste instead.
          input_method::status();
        }

        // A permission missing shows here and in the menu: no window opens by itself. A denied
        // microphone sends silence: no level to show.
        let denied = matches!(self.mic(), Access::Denied | Access::Restricted);
        let hint = match () {
          _ if denied => Some(t!("allow the microphone to record").to_string()),
          _ if self.pastes(&update.settings) && !self.delivers() => match input_method::bundled() {
            Some(_) => Some(t!("allow typing into other apps").to_string()),
            None => Some(t!("allow Accessibility to paste").to_string()),
          },
          _ => hud::during(status),
        };
        let r = status.recording.as_ref();
        Show::Recording {
          meter: update.meter.clone().filter(|_| !denied),
          device: r.map_or_else(String::new, |r| r.device.clone()),
          seconds: r.map_or(0.0, |r| r.seconds),
          warning: hint,
          language: status.language.clone(),
          text: status.preview.clone(),
        }
      }
      Phase::Transcribing => Show::Transcribing(status.engine.progress),
      Phase::Idle => {
        let before = self.update.as_ref().map(|u| &u.status);
        let (paste, took) =
          (self.pastes(&update.settings), update.settings.show_transcription_time);
        match hud::after(status, before, paste, took, self.insert_label().as_deref()) {
          Some(show) => show,
          // An error or the time shown stays for its time.
          None if matches!(shown, Mode::Error | Mode::Done) => return self.keep(update),
          None => Show::Collapse,
        }
      }
    };

    self.show(main, shown, show, &update.settings);
    self.keep(update);
  }

  fn keep(&mut self, update: Update) {
    let model = |u: &Option<Update>| u.as_ref().map(|u| u.settings.model.clone());
    let chosen = model(&self.update);
    self.update = Some(update);
    if model(&self.update) != chosen {
      self.repick();
    }

    self.install_staged();
    self.quit_when_idle();
    self.refresh();
  }

  /// From hidden only a recording or an error shows, on the screen with the pointer. Never where
  /// the overlay would take the keyboard focus ([Main::overlay_takes_focus]: GNOME on Wayland
  /// without XWayland): the person's window would lose it, and the paste would go into the HUD.
  /// The tray icon tells the state there too. The HUD's place, style and room for the live text
  /// are the settings': a window of other ones opens anew when it shows from hidden or a new
  /// recording starts, not in one.
  fn show(&mut self, main: &mut Main, shown: Mode, show: Show, settings: &Settings) {
    if main.overlay_takes_focus() {
      return;
    }

    let hidden = shown == Mode::Hidden;
    if hidden && !matches!(show, Show::Recording { .. } | Show::Error(_)) {
      return;
    }

    let (position, live) = (settings.hud_position, settings.live_preview);
    let starts = hidden || (matches!(show, Show::Recording { .. }) && shown != Mode::Recording);
    let reopen = starts && (position, live) != (self.hud.position, self.hud.live);
    if reopen {
      self.hud.window.close();
      self.hud = open_hud(main, position, live);
    }

    self.hud.window.with(|h| {
      h.set_style(settings.hud_style);
      h.show(show);
    });
    if hidden || reopen {
      self.hud.window.front();
    }
  }

  /// The HUD's collapse ended: its window goes, unless it shows again already.
  fn hud_hidden(&mut self) {
    if self.hud.window.with(|h| h.mode()) == Some(Mode::Hidden) {
      self.hud.window.hide();
    }
  }

  /// A call's start or end at a look at the apps' sound, as the meeting and the ignored apps are
  /// now. A call back during the countdown keeps the recording.
  fn call(&mut self, now: Instant, samples: &[Sample]) -> Option<Call> {
    let u = self.update.as_ref()?;
    let recording = u.status.meeting.is_some();
    let call = self.calls.step(now, samples, recording, &u.settings.meetings_ignored_apps);
    self.settle_notice(recording);
    call
  }

  fn close_notice(&mut self) {
    if let Some(n) = self.notice.take() {
      n.window.close();
    }
  }

  /// A question that no longer holds ([Ask::holds]) goes.
  fn settle_notice(&mut self, recording: bool) {
    let on = self.calls.on;
    if self.notice.as_ref().is_some_and(|n| !n.ask.holds(on, recording)) {
      self.close_notice();
    }
  }

  /// A meeting records.
  fn meeting(&self) -> bool {
    self.update.as_ref().is_some_and(|u| u.status.meeting.is_some())
  }

  /// `request` to the session on a thread: a meeting opens its sources meanwhile.
  /// Downloads the models of meetings not on disk: the voice activity detector they are cut by,
  /// and the diarizer while [Settings::meetings_speakers] is on.
  fn pull_meetings(&self) {
    let speakers = self.update.as_ref().is_some_and(|u| u.settings.meetings_speakers);
    for model in [engine::detector()].into_iter().chain(speakers.then(engine::diarizer)) {
      if self.hub.find(model.name).is_none() {
        pull(&self.downloads, self.hub.clone(), &self.handle, model);
      }
    }
  }

  fn request(&self, request: Request) {
    let handle = self.handle.clone();
    spawn("request", move || {
      if let Err(e) = handle.request(request.clone()) {
        warn!("{request:?}: {e}");
      }
    });
  }

  /// Without Accessibility the event tap cannot start (chords still work through Carbon, pasting
  /// does not): on macOS it is checked again until the tap runs. It never asks: the menu's warning
  /// does. Elsewhere the listener starts once: on Linux it may be the GlobalShortcuts portal, whose
  /// dialog a retry would bring back after the person cancelled it.
  fn check_access(&mut self) {
    self.accessibility = accessibility::allowed();
    // The tap starts in the background: how it went shows at the next poll.
    if self.accessibility
      && self.may_listen
      && self.hotkeys.status().listener != Listener::Active
      && let Err(e) = self.hotkeys.start()
    {
      warn!("the hotkey listener: {e}");
    }

    let waiting = !self.accessibility || self.hotkeys.status().listener != Listener::Active;
    if cfg!(target_os = "macos") && waiting {
      proxy().after(ACCESS_POLL, |_| _ = with_app(App::poll_access));
    }

    if !cfg!(target_os = "macos") {
      self.watch_listener();
    }
  }

  /// Off macOS the listener starts once, in the background (Windows' hook, the portal's answer):
  /// only watched until it settles, so the tray tells how it went.
  fn watch_listener(&mut self) {
    match self.hotkeys.status().listener {
      Listener::Starting => proxy().after(ACCESS_POLL, |_| _ = with_app(App::watch_listener)),
      _ => self.refresh(),
    }
  }

  /// The menu's Allow the Hotkey…: the listener starts, and the desktop's portal asks the person.
  fn allow_portal(&mut self) {
    self.may_listen = true;
    self.check_access();
    self.refresh();
  }

  fn poll_access(&mut self) {
    let (had, tap) = (self.accessibility, self.hotkeys.status().listener);
    self.check_access();
    if self.accessibility != had || self.hotkeys.status().listener != tap {
      self.refresh();
      // Permissions may be in sight beside System Settings.
      with_window(Wavo::access_changed);
    }
  }

  fn poll_secure_input(&mut self) {
    self.secure_poll = false;
    self.refresh();
  }

  /// Auto-paste is on and can work, now or once the input method or Accessibility is allowed.
  fn pastes(&self, settings: &Settings) -> bool {
    let can = self.accessibility || !needs_admin() || input_method::bundled().is_some();
    settings.auto_paste && can
  }

  fn mic(&self) -> Access {
    if self.fake_mic { Access::Granted } else { self.microphone }
  }

  /// No dictation works until the person allows something in Permissions or downloads a model.
  fn stuck(&self, settings: &Settings) -> bool {
    let pick = Pick::new(&self.hub, settings.model.as_deref(), &self.found);
    let no_model = pick.active.is_none() && pick.other.as_ref().is_none_or(|(_, on)| !on);
    // Typing by the input method needs no Accessibility, but a modifier key alone as the hotkey
    // does.
    let typing = input_method::bundled().is_some();
    let modifier = !self.accessibility && !needs_admin() && settings.single_key();
    let mute = settings.auto_paste && !self.delivers() && (typing || !needs_admin());
    mute || modifier || self.mic() != Access::Granted || no_model
  }

  /// A dictation reaches the field: typed by the input method, or pasted.
  fn delivers(&self) -> bool {
    self.accessibility || input_method::ready()
  }

  /// A recording starts: the system's prompt, once per run, while it was never answered.
  fn ask_microphone(&mut self) {
    self.microphone = permissions::microphone();
    if self.mic() == Access::NotDetermined && !self.asked_microphone {
      self.asked_microphone = true;
      request_microphone();
    }
  }

  fn system(&self) -> Access {
    if self.fake_system { Access::Granted } else { self.system_audio }
  }

  /// A meeting starts: the system's prompt for other apps' sound, once per run, while it was
  /// never answered. The meeting records meanwhile, and the next try of its tap opens it once
  /// allowed.
  fn ask_system_audio(&mut self) {
    self.system_audio = permissions::system_audio();
    if self.system() != Access::NotDetermined || self.asked_system_audio {
      return;
    }

    self.asked_system_audio = true;
    request_system_audio();
  }

  /// Denied during the recording that asked: the HUD says so, as for a press without access.
  fn microphone_answered(&mut self, main: &mut Main) {
    self.microphone = permissions::microphone();
    self.refresh();
    let recording = self.update.clone().filter(|u| u.status.state == Phase::Recording);
    if let Some(update) =
      recording.filter(|_| matches!(self.mic(), Access::Denied | Access::Restricted))
    {
      self.on_update(main, update);
    }
  }

  /// What the system does not tell the app is looked at again: the microphones, the models and
  /// the history.
  fn menu_opening(&mut self) {
    input_method::status();
    self.microphone = permissions::microphone();
    self.system_audio = permissions::system_audio();
    self.devices = audio::devices();
    self.lid_closed = audio::lid_closed();
    self.clipboard = SystemClipboard.readable();
    self.read_models();
    self.refresh();
  }

  /// The session looks again when they changed.
  fn read_models(&mut self) {
    let found = window::ready(engine::downloaded(&self.hub), |name| self.downloads.get(name));
    if found != self.found {
      self.found = found;
      self.handle.check_model();
    }

    self.repick();
  }

  fn repick(&mut self) {
    let query = self.update.as_ref().and_then(|u| u.settings.model.as_deref());
    self.pick = Pick::new(&self.hub, query, &self.found);
  }

  fn copy_last(&mut self) {
    if let Some(text) = self.update.as_ref().and_then(|u| u.status.last_text.as_deref()) {
      SystemClipboard.write(text.into());
    }
  }

  /// The insert shortcut as the platform writes it, while something hears it.
  fn insert_label(&self) -> Option<String> {
    let status = self.hotkeys.status();
    let slot = status.slots.get(INSERT)?;
    let heard = slot.fallback || status.listener == Listener::Active;
    slot.hotkey.filter(|_| heard).map(|h| h.label())
  }

  /// Why the hotkey in place `which`, `hotkey` in the settings, does not work, with it. A listener
  /// that failed with nothing else holding the hotkey leaves it dead (Windows' hook, X11's grab,
  /// the portal missing or refused): why shows, and with the portal Allow the Hotkey… again.
  fn hotkey_error(&self, which: usize, hotkey: &str) -> Option<(String, String)> {
    let hotkeys = self.hotkeys.status();
    let slot = hotkeys.slots.get(which).cloned().unwrap_or_default();
    let dead = hotkeys.listener == Listener::Failed && !slot.fallback;
    let refused = slot.error.or(hotkeys.listener_error.filter(|_| dead)).map(|e| e.to_string());
    let unparsed = Hotkey::parse(hotkey).err().map(|e| e.to_string());
    unparsed.or(refused).map(|e| (hotkey.to_owned(), e))
  }

  /// The menu's microphone `i`, as [App::refresh] listed them: the setting General shows.
  fn choose_mic(&mut self, i: usize) {
    let saved = self.update.as_ref().map(|u| u.settings.microphone.clone()).unwrap_or_default();
    let (mics, _) = window::microphones(&self.devices, &saved, self.lid_closed);
    if let Some((name, choice)) = mics.into_iter().nth(i) {
      info!("microphone {name} chosen in the menu");
      self.handle.edit_settings(move |s| s.microphone = choice);
    }
  }

  fn warnings(&self, update: &Update) -> Vec<Warning> {
    let hotkeys = self.hotkeys.status();
    let listening = matches!(hotkeys.listener, Listener::Starting | Listener::Active);
    let insert = update.settings.insert_hotkey.as_deref();
    let hotkey_error = self
      .hotkey_error(DICTATE, &update.settings.hotkey)
      .or_else(|| self.hotkey_error(INSERT, insert?));
    let modifier = update.settings.single_key();
    let system = menu::System {
      // Nothing to ask for where only an administrator can allow it; with the input method only
      // for a modifier key alone as the hotkey.
      accessibility: self.accessibility
        || needs_admin()
        || input_method::bundled().is_some() && !modifier,
      no_typing: input_method::bundled().is_some() && !self.delivers(),
      hotkey_error,
      hotkey_portal: nimbo::hotkey::start_asks() && !listening,
      paste_portal: focus::hidden() && !nimbo::paste::ready(),
      no_microphone: self.mic() != Access::Granted,
      no_system_audio: update.status.meeting.is_some() && self.system() == Access::Denied,
      clipboard_unread: self.pastes(&update.settings)
        && update.settings.restores_clipboard()
        && !self.clipboard,
      secure_input: hotkeys.secure_input,
    };
    menu::warnings(&system, &update.status)
  }

  /// The icon and the menu.
  fn refresh(&mut self) {
    if self.hotkeys.status().secure_input && !self.secure_poll {
      self.secure_poll = true;
      proxy().after(ACCESS_POLL, |_| _ = with_app(App::poll_secure_input));
    }

    let Some(update) = &self.update else { return };
    // The portal took the hotkey: later launches bind it without a click.
    if nimbo::hotkey::start_asks()
      && !update.settings.hotkey_portal
      && self.hotkeys.status().listener == Listener::Active
    {
      self.handle.edit_settings(|s| s.hotkey_portal = true);
    }

    let warnings = self.warnings(update);
    let icon = menu::icon(&update.status, &warnings);
    if icon != self.icon {
      self.icon = icon;
      self.tray.set_icon(icon.tray());
      self.tray.set_tooltip(&icon.description());
    }

    let updating = self.updater.lock().unwrap().showing().cloned();
    let mics = (&self.devices[..], &update.settings.microphone, self.lid_closed);
    let models = (&self.found[..], &self.pick, update.settings.follows_keyboard());
    let hotkey = self.hotkeys.status().slots.first().and_then(|s| s.hotkey).map(|h| h.label());
    let menu =
      menu::menu(hotkey.as_deref(), &update.status, &warnings, mics, models, updating.as_ref());
    if menu != self.menu {
      self.tray.set_menu(&menu);
      self.menu = menu;
    }
  }
}

// MARK: Updates

impl App {
  /// At launch and every [updater::TICK]: an automatic check when one is due and they are on.
  fn update_tick(&mut self) {
    let due = self.updater.lock().unwrap().due(SystemTime::now());
    if self.settings().auto_update && due && self.updater.lock().unwrap().check(false) {
      App::spawn_check();
    }

    proxy().after(updater::TICK, |_| _ = with_app(App::update_tick));
  }

  /// The check, on a thread, its answer to [App::update_checked].
  fn spawn_check() {
    spawn("update-check", || {
      let checked = shipo::check(&updater::FEED, crate::VERSION);
      proxy().post(|_| _ = with_app(|app| app.update_checked(checked)));
    });
  }

  /// Logged as it came; the updater takes it as [updater::found] says.
  fn update_checked(&mut self, checked: shipo::Result<Option<Release>>) {
    match &checked {
      Ok(Some(r)) => info!("update: {} is out", r.version),
      Ok(None) => info!("update: none"),
      Err(e @ shipo::Error::Unsupported(_)) => info!("update: {e}"),
      Err(e) => warn!("update check: {e}"),
    }

    self.updater.lock().unwrap().checked(updater::found(checked), SystemTime::now());
    self.update_changed();
  }

  /// From Check for Updates' popover.
  fn update_act(&mut self, act: Act) {
    let mut updater = self.updater.lock().unwrap();
    match act {
      Act::Install | Act::Retry => {
        if let Some(release) = updater.install() {
          info!("update: downloading {}", release.version);
          spawn("update", move || {
            // Told to the main thread only when the whole percent changes.
            let mut told = 0;
            let progress = |done, total| {
              let done = updater::percent(done, total);
              if done != told {
                told = done;
                proxy().post(move |_| _ = with_app(|app| app.update_progress(done)));
              }
            };
            let staged = shipo::download(&release, progress);
            proxy().post(|_| _ = with_app(|app| app.update_downloaded(staged)));
          });
        } else if updater.check(true) {
          // Retry after a check, or the update that started this app, failed.
          App::spawn_check();
        }
      }
      Act::Notes => {
        if let State::Available(r) = &updater.state
          && let Some(notes) = &r.notes
          && let Err(e) = nimbo::open::url(notes)
        {
          warn!("the release notes: {e}");
        }
      }
    }

    drop(updater);
    self.update_changed();
  }

  fn update_progress(&mut self, done: u8) {
    self.updater.lock().unwrap().progress(done);
    self.update_changed();
  }

  fn update_downloaded(&mut self, staged: shipo::Result<Staged>) {
    match staged {
      Ok(staged) => {
        self.updater.lock().unwrap().downloaded();
        self.staged = Some(staged);
        self.install_staged();
      }
      Err(e) => {
        warn!("update download: {e}");
        self.updater.lock().unwrap().failed(updater::why(&e));
      }
    }

    self.update_changed();
  }

  /// The update downloaded goes in place once no dictation runs nor a meeting records, and none
  /// starts meanwhile.
  fn install_staged(&mut self) {
    let Some(staged) = self.staged.take_if(|_| self.update.as_ref().is_none_or(idle)) else {
      return;
    };

    spawn("update", || {
      let installed = shipo::install(staged);
      proxy().post(|_| _ = with_app(|app| app.update_installed(installed)));
    });
  }

  /// Its installer runs: it waits for this app to quit, puts the new one in and starts it. Else
  /// why not, and dictations start again.
  fn update_installed(&mut self, installed: shipo::Result<()>) {
    if let Err(e) = installed {
      warn!("update install: {e}");
      self.updater.lock().unwrap().failed(updater::why(&e));
      return self.update_changed();
    }

    info!("update: the installer runs, quitting once no dictation runs");
    self.quitting = true;
    self.quit_when_idle();
    proxy().after(QUIT_WAIT, |_| _ = with_app(App::quit_for_update));
  }

  /// The installer stops waiting soon: the app quits, a dictation still running kept for the next
  /// start, unless a meeting started meanwhile. That one goes on, and the update fails.
  fn quit_for_update(&mut self) {
    let handle = self.handle.clone();
    spawn("update-quit", move || {
      // Closed, the session starts no meeting; one it started first is in an update before this.
      let closed = handle.request(Request::Close);
      proxy().post(move |main| match with_app(|app| app.meeting()) {
        Some(true) => _ = with_app(App::update_waits),
        _ => {
          if let Err(e) = closed {
            info!("update: quitting all the same: {e}");
          }

          main.quit()
        }
      });
    });
  }

  /// A meeting records: the app stays, the installer gives up and says so.
  fn update_waits(&mut self) {
    warn!("update: a meeting records, the app stays and the installer gives up");
    self.quitting = false;
    self.updater.lock().unwrap().failed(t!("a meeting is being recorded").to_string());
    self.update_changed();
  }

  /// The app quits once the session itself says no dictation runs and closes to new ones: one whose
  /// key was on its way as the update went in ends first.
  fn quit_when_idle(&self) {
    if !self.quitting || !self.update.as_ref().is_none_or(idle) {
      return;
    }

    let handle = self.handle.clone();
    spawn("update-quit", move || {
      if handle.request(Request::Close).is_ok() {
        proxy().post(|main| main.quit());
      }
    });
  }

  /// The menu's items and the settings window's footer and popover.
  fn update_changed(&mut self) {
    self.refresh();
    redraw();
  }

  /// As the session last told them, else as saved (before its first update).
  fn settings(&self) -> Settings {
    match &self.update {
      Some(u) => u.settings.clone(),
      None => Settings::load(&self.home.join(settings::FILE)).0,
    }
  }
}

// MARK: Shell

/// The settings window's way to the app. What may wait (the system's login items, a deletion, an
/// export) runs on a thread of its own: the window keeps drawing. A download's, the export's, the
/// import's and the update's state are the app's: a window opened again shows them.
struct AppShell {
  home: PathBuf,
  handle: Handle,
  hub: Hub,
  downloads: Downloads,
  export: Arc<Mutex<Option<Export>>>,
  import: Arc<Mutex<Option<Import>>>,
  updater: Arc<Mutex<Updater>>,
  /// Add Model's check of a link: the window's, gone with it.
  check: Arc<Mutex<Option<Check>>>,
}

impl window::Shell for AppShell {
  fn edit(&self, edit: Box<dyn FnOnce(&mut Settings) + Send>) {
    self.handle.edit_settings(edit);
  }

  fn pause_hotkey(&self, paused: bool) {
    proxy().post(move |_| _ = with_app(|app| app.hotkeys.pause(paused)));
  }

  fn devices(&self) -> Vec<audio::Device> {
    audio::devices()
  }

  fn lid_closed(&self) -> bool {
    audio::lid_closed()
  }

  fn keyboard_layouts(&self) -> Vec<(String, String)> {
    let sources = input_source::enabled().into_iter();
    sources.filter_map(|s| Some((settings::model_language(s.language?), s.name))).collect()
  }

  fn download(&self, model: &'static ModelInfo) {
    // A model for the Neural Engine is prepared for it right after the download, unless it is off.
    let ane = Settings::load(&self.home.join(settings::FILE)).0.neural_engine;
    pull(&self.downloads, self.hub.clone().prepare(ane), &self.handle, model);
  }

  fn cancel_download(&self, name: &str) {
    self.downloads.cancel(name);
  }

  fn download_state(&self, name: &str) -> Option<Download> {
    self.downloads.get(name)
  }

  fn downloading(&self) -> Vec<&'static ModelInfo> {
    self.downloads.models()
  }

  /// `Hub::inspect` on a thread: the network, a request per file. A newer check's answer
  /// replaces this one's.
  fn check(&self, link: String) {
    *self.check.lock().unwrap() = Some(Check::Running(link.clone()));
    let (hub, state) = (self.hub.clone(), self.check.clone());
    spawn("model-check", move || {
      let found = hub.inspect(&link);
      match &found {
        Ok(found) => info!("checked {link}: {} files", found.len()),
        Err(e) => warn!("check {link}: {e}"),
      }

      let mut state = state.lock().unwrap();
      if state.as_ref() == Some(&Check::Running(link.clone())) {
        *state = Some(Check::of(link, found));
      }

      drop(state);
      with_window(|_| ());
    });
  }

  fn check_state(&self) -> Option<Check> {
    self.check.lock().unwrap().clone()
  }

  /// `Hub::remove` waits while another process downloads it. A choice of it goes back to the first
  /// model left.
  fn delete_model(&self, model: &'static ModelInfo) {
    let (handle, hub) = (self.handle.clone(), self.hub.clone());
    spawn("model-delete", move || {
      match engine::remove(&hub, model) {
        Ok(freed) => {
          info!("deleted {} ({freed:?} bytes)", model.name);
          let chosen =
            |q: &str| q == model.name || engine::lookup(q).is_ok_and(|m| m.name == model.name);
          handle.edit_settings(move |s| s.model = s.model.take().filter(|q| !chosen(q)));
          handle.check_model();
        }
        Err(e) => warn!("delete {}: {e}", model.name),
      }

      with_window(Wavo::models_changed);
    });
  }

  fn history(&self, req: Request) {
    // A meeting from the window downloads its models, as one from the tray does.
    if req == Request::StartMeeting {
      proxy().post(|_| _ = with_app(|app| app.pull_meetings()));
    }

    let handle = self.handle.clone();
    spawn("history", move || match handle.request(req.clone()) {
      Ok(()) => with_window(move |prefs| prefs.history_done(&req)),
      Err(e) => {
        warn!("{req:?}: {e}");
        with_window(move |prefs| prefs.history_failed(req, &e));
      }
    });
  }

  fn autostart(&self) -> Result<autostart::State, String> {
    autostart::state(&INFO).map_err(|e| e.to_string())
  }

  fn set_autostart(&self, on: bool) {
    let handle = self.handle.clone();
    spawn("autostart", move || {
      let result = autostart::set(&INFO, on).map_err(|e| e.to_string());
      if result.is_ok() {
        handle.edit_settings(move |s| s.autostart = on);
      }

      with_window(move |prefs| prefs.autostart_set(on, result));
    });
  }

  /// Also the tray, again off the main thread: the desktop may show tray icons by now.
  fn access(&self) -> window::Access {
    if cfg!(target_os = "linux") {
      spawn("tray", || {
        look_at_tray();
        redraw();
      });
    }

    let accessibility = accessibility::allowed();
    window::Access {
      accessibility,
      asked: ASKED_ACCESSIBILITY.load(Ordering::Relaxed),
      input_method: input_method::status(),
      needs_admin: !accessibility && needs_admin(),
      microphone: permissions::microphone(),
      system_audio: permissions::system_audio(),
      secure_input: permissions::secure_input(),
      clipboard_unread: !SystemClipboard.readable(),
    }
  }

  fn allow(&self, pane: Pane) {
    allow(pane);
  }

  fn restart(&self) {
    proxy().post(restart);
  }

  fn enable_typing(&self) {
    enable_typing();
  }

  fn open_url(&self, url: &str) {
    if let Err(e) = nimbo::open::url(url) {
      warn!("open {url}: {e}");
    }
  }

  fn open(&self, file: &Path) {
    if let Err(e) = nimbo::open::path(file) {
      warn!("open {}: {e}", file.display());
    }
  }

  fn reveal(&self, dir: &Path) {
    if let Err(e) = nimbo::open::reveal(dir) {
      warn!("show {}: {e}", dir.display());
    }
  }

  fn play(&self, file: &Path) -> Result<audio::Playback> {
    audio::Playback::start(file, || with_window(Wavo::played))
  }

  fn has_neural_engine(&self) -> bool {
    engine::has_neural_engine()
  }

  /// Into the archive the save panel picked.
  fn export(&self, file: PathBuf) {
    if !begin(&self.export) {
      return;
    }

    let (home, handle, state) = (self.home.clone(), self.handle.clone(), self.export.clone());
    let other = self.import.clone();
    spawn("export", move || {
      let _awake = activity::begin(ActivityOptions::USER_INITIATED, "Exporting the history");
      user_initiated();
      let started = Instant::now();
      let result = transfer::export(&home, &file, progress(&state));
      let end = match result {
        Ok(done) => {
          info!("exported {}: {}", file.display(), rate(done.bytes, started));
          Transfer::Done((file, done.bytes))
        }
        Err(e) => {
          warn!("export to {}: {e:#}", file.display());
          Transfer::Failed(format!("{e:#}"))
        }
      };
      ended(&state, end, &other);
      // A delete of the saved history may wait for it.
      if let Err(e) = handle.request(Request::Transferred) {
        warn!("export: {e}");
      }

      with_window(|_| ());
    });
  }

  fn export_state(&self) -> Option<Export> {
    self.export.lock().unwrap().clone()
  }

  /// Beside the running app, which holds the history's lock; the session hears of it after, so
  /// the history window and the menu show the new dictations.
  fn import(&self, file: PathBuf) {
    if !begin(&self.import) {
      return;
    }

    let (home, handle, state) = (self.home.clone(), self.handle.clone(), self.import.clone());
    let other = self.export.clone();
    spawn("import", move || {
      let _awake = activity::begin(ActivityOptions::USER_INITIATED, "Importing a history");
      user_initiated();
      let started = Instant::now();
      let end = match transfer::import(&home, &file, progress(&state)) {
        Ok(done) => {
          let bytes = std::fs::metadata(&file).map_or(0, |m| m.len());
          info!("imported {}: {done:?}, {}", file.display(), rate(bytes, started));
          Transfer::Done(done)
        }
        Err(e) => {
          warn!("import {}: {e:#}", file.display());
          Transfer::Failed(format!("{e:#}"))
        }
      };
      ended(&state, end, &other);
      if let Err(e) = handle.request(Request::Transferred) {
        warn!("import: {e}");
      }

      with_window(|_| ());
    });
  }

  fn import_state(&self) -> Option<Import> {
    self.import.lock().unwrap().clone()
  }

  fn update_state(&self) -> Option<State> {
    self.updater.lock().unwrap().showing().cloned()
  }

  fn check_updates(&self) {
    proxy().post(|_| {
      with_app(|app| {
        if app.updater.lock().unwrap().open() {
          App::spawn_check();
        }

        app.update_changed();
      });
    });
  }

  fn updates_closed(&self) {
    proxy().post(|_| {
      with_app(|app| {
        app.updater.lock().unwrap().closed();
        app.update_changed();
      });
    });
  }

  fn update(&self, act: Act) {
    proxy().post(move |_| _ = with_app(|app| app.update_act(act)));
  }

  fn about(&self) {
    proxy().post(|main| main.show_about());
  }

  fn no_tray(&self) -> Option<String> {
    NO_TRAY.lock().unwrap().clone()
  }
}

/// The calling thread runs as the person's own action, not as background work: macOS gives it
/// the disk and the cores a background thread waits for. The process's side, no App Nap while
/// Wavo is out of view, is nimbo's activity the transfer holds. Other systems don't tell them
/// apart.
fn user_initiated() {
  // SAFETY: it sets the calling thread's own class.
  #[cfg(target_os = "macos")]
  unsafe {
    libc::pthread_set_qos_class_self_np(libc::qos_class_t::QOS_CLASS_USER_INITIATED, 0)
  };
}

/// `16000 MB in 52.3 s, 306 MB/s` since `started`, for the log: in English.
fn rate(bytes: u64, started: Instant) -> String {
  let secs = started.elapsed().as_secs_f64();
  let mb = bytes as f64 / 1e6;
  format!("{mb:.0} MB in {secs:.1} s, {:.0} MB/s", mb / secs.max(0.001))
}

/// Marks a transfer running, unless one is: one at a time.
fn begin<T>(state: &Mutex<Option<Transfer<T>>>) -> bool {
  let mut state = state.lock().unwrap();
  if matches!(*state, Some(Transfer::Running { .. })) {
    return false;
  }

  *state = Some(Transfer::Running { done: 0, total: 0 });
  true
}

/// A transfer's `end` into `state`: what the list says, the `other`'s that ended before gone.
fn ended<T, U>(
  state: &Mutex<Option<Transfer<T>>>,
  end: Transfer<T>,
  other: &Mutex<Option<Transfer<U>>>,
) {
  *state.lock().unwrap() = Some(end);
  let mut other = other.lock().unwrap();
  if !matches!(*other, Some(Transfer::Running { .. })) {
    *other = None;
  }
}

/// A transfer's progress into `state`, redrawing the window at most every 100 ms.
fn progress<T>(state: &Mutex<Option<Transfer<T>>>) -> impl FnMut(u64, u64) {
  let mut told = None::<Instant>;
  move |done, total| {
    *state.lock().unwrap() = Some(Transfer::Running { done, total });
    if told.is_none_or(|t: Instant| t.elapsed() >= Duration::from_millis(100)) {
      told = Some(Instant::now());
      redraw();
    }
  }
}

// MARK: Paste

struct GuiOutput;

impl TextOutput for GuiOutput {
  type Target = Option<Focused>;

  fn target(&mut self) -> Option<Focused> {
    focus::current()
  }

  /// By nimbo's `moved`, not `==`: an app that didn't answer for its window has not moved. An
  /// unknown target, as on Wayland, is never the same.
  fn moved(from: &Option<Focused>, to: &Option<Focused>) -> bool {
    match (from, to) {
      (Some(from), Some(to)) => from.moved(to),
      _ => true,
    }
  }

  /// Typed by the input method once enabled ([input_method]), else, or when it can't reach the
  /// field, nimbo's paste, on the main thread (see [nimbo::paste]): refused when the focus moved
  /// from `target` or sits in a password field; `keep` leaves the text on the clipboard.
  fn paste(&mut self, text: &str, target: &Option<Focused>, keep: bool) -> Result<(), NotPasted> {
    let typed = match input_method::ready() {
      true => type_in(text, target),
      false => Err(Typed::Paste(None)),
    };
    let why = match typed {
      Ok(()) if keep => return self.copy(text).map_err(|e| NotPasted::Failed(format!("{e:#}"))),
      Ok(()) => return Ok(()),
      Err(Typed::Refused(e)) => return Err(e),
      Err(Typed::Paste(why)) => why,
    };
    // Without Accessibility no paste either: why typing failed, or where to turn it on.
    if input_method::bundled().is_some() && !accessibility::allowed() {
      let off = "typing into other apps is off: turn it on in Settings › Permissions";
      return Err(why.unwrap_or_else(|| NotPasted::Failed(off.into())));
    }

    if let Some(why) = why {
      info!("not typed: {why}; pasting");
    }
    // Given up after MAIN_WAIT (PORTAL_WAIT on Wayland): when the main thread gets to it, it is not
    // pasted any more, and nimbo's paste stops just before then, as a clipboard or a focus that
    // doesn't answer holds it (no ⌘V a minute late).
    let wait = if focus::hidden() { PORTAL_WAIT } else { MAIN_WAIT };
    let deadline = Instant::now() + wait - Duration::from_millis(100);
    let opts = Paste::new(target.clone()).restore(!keep).deadline(deadline);
    let (text, late) = (text.to_owned(), Arc::new(AtomicBool::new(false)));
    let gave_up = late.clone();
    let paste = move |_: &mut Main| {
      if gave_up.load(Ordering::Acquire) {
        return Err(NotPasted::Failed("too late".into()));
      }

      paste::text(&text, opts).map_err(not_pasted)?;
      info!("paste: {} chars", text.chars().count());
      Ok(())
    };
    proxy().call(paste, wait).unwrap_or_else(|| {
      late.store(true, Ordering::Release);
      Err(busy())
    })
  }

  fn copy(&mut self, text: &str) -> Result<()> {
    let (text, late) = (text.to_owned(), Arc::new(AtomicBool::new(false)));
    let gave_up = late.clone();
    let copy = move |_: &mut Main| {
      if !gave_up.load(Ordering::Acquire) {
        SystemClipboard.write(text.as_str().into());
      }
    };
    proxy().call(copy, MAIN_WAIT).ok_or_else(|| {
      late.store(true, Ordering::Release);
      anyhow::anyhow!("the app was too busy")
    })
  }

  fn app(target: &Option<Focused>) -> Option<String> {
    target.as_ref().map(|f| f.name.clone()).filter(|name| !name.is_empty())
  }

  /// This process by its pid; where the OS tells none (Wayland), the window has the keys.
  fn own(&self, target: &Option<Focused>) -> bool {
    match target {
      Some(f) if f.pid != 0 => f.pid == std::process::id(),
      _ => KEYED.load(Ordering::Acquire),
    }
  }

  /// Also once the input method is enabled, which any account can.
  fn can_paste(&self) -> bool {
    accessibility::allowed() || !needs_admin() || input_method::bundled().is_some()
  }

  fn pastes(&self) -> bool {
    accessibility::allowed() || input_method::ready()
  }
}

/// How typing by the input method went, when not typed.
enum Typed {
  /// Not to be pasted either: the focus moved, a password field, or the text may be in already.
  Refused(NotPasted),
  /// Nothing typed: paste instead, with why when it was tried.
  Paste(Option<NotPasted>),
}

/// `text` typed into the focused field by the input method, unless the focus moved from `target`
/// or sits in a password field (as a paste is refused); off the main thread, which it waits up to
/// nimbo's [nimbo::input_method::WAIT] for the field to show it. A terminal gets no newlines.
fn type_in(text: &str, target: &Option<Focused>) -> Result<(), Typed> {
  use nimbo::input_method::NotInserted;

  let im = input_method::bundled().ok_or(Typed::Paste(None))?;
  if let (Some(from), Some(to)) = (target, focus::current())
    && from.moved(&to)
  {
    info!("not typed: the focus moved from {} to {}", from.name, to.name);
    return Err(Typed::Refused(NotPasted::FocusChanged));
  }

  let paste = |e: NotInserted| {
    Typed::Paste(Some(match e {
      NotInserted::Reopen(app) => NotPasted::Reopen(app),
      e => NotPasted::Failed(e.to_string()),
    }))
  };
  let client = im.client().map_err(paste)?;
  if client.secure {
    return Err(Typed::Refused(NotPasted::SecureField));
  }

  let text = input_method::for_app(text, &client.bundle_id);
  match im.insert(&text) {
    Ok(done) => {
      let ms = done.took.as_secs_f64() * 1000.0;
      let (n, app, sure) = (text.chars().count(), &done.client.bundle_id, done.confirmed);
      info!("typed: {n} chars into {app} in {ms:.1} ms, confirmed: {sure}");
      Ok(())
    }
    // It may be in the field: a paste could type it twice.
    Err(NotInserted::NoAnswer(e)) => {
      warn!("typing: no answer: {e}");
      Err(Typed::Refused(NotPasted::Failed("the input method did not answer".into())))
    }
    Err(e) => Err(paste(e)),
  }
}

/// nimbo's reason as the session keeps it: the moved focus and a password field have their own.
fn not_pasted(e: paste::NotPasted) -> NotPasted {
  match e {
    paste::NotPasted::FocusMoved { from, to } => {
      info!("not pasted: the focus moved from {from} to {to}");
      NotPasted::FocusChanged
    }
    paste::NotPasted::SecureField => NotPasted::SecureField,
    paste::NotPasted::Late => busy(),
    e => NotPasted::Failed(e.to_string()),
  }
}

/// The main thread didn't get to the paste in time, or the paste ran out of it.
fn busy() -> NotPasted {
  NotPasted::Failed("the app was too busy to paste".into())
}

#[cfg(test)]
#[test]
fn a_target_moves_by_what_both_told() {
  let at = |pid, window| {
    let mut f = Focused::default();
    (f.pid, f.name, f.window) = (pid, "app".into(), window);
    Some(f)
  };
  let (here, busy) = (at(7, Ok(None)), at(7, Err(nimbo::Error::System("no answer".into()))));
  assert!(!GuiOutput::moved(&here, &busy));
  assert!(GuiOutput::moved(&here, &at(8, Ok(None))), "another app");
  assert!(GuiOutput::moved(&None, &None), "Wayland");
}

/// The list says how the transfer that ended last went: an import's end drops the export's
/// before it, not one still running.
#[cfg(test)]
#[test]
fn the_last_transfer_to_end_is_said() {
  let export: Mutex<Option<Export>> = Mutex::new(Some(Transfer::Done(("a.zip".into(), 1))));
  let import: Mutex<Option<Import>> = Mutex::new(Some(Transfer::Running { done: 0, total: 0 }));
  ended(&import, Transfer::Failed("bad zip".into()), &export);
  assert_eq!(*export.lock().unwrap(), None);
  assert_eq!(*import.lock().unwrap(), Some(Transfer::Failed("bad zip".into())));
  *export.lock().unwrap() = Some(Transfer::Running { done: 1, total: 2 });
  ended(&import, Transfer::Failed("bad zip".into()), &export);
  assert_eq!(*export.lock().unwrap(), Some(Transfer::Running { done: 1, total: 2 }));
}

/// A dictation into this process's window is its own; where the OS tells no pid (Wayland), as
/// the window has the keys.
#[cfg(test)]
#[test]
fn a_target_in_this_process_is_its_own() {
  let at = |pid| {
    let mut f = Focused::default();
    f.pid = pid;
    Some(f)
  };
  assert!(GuiOutput.own(&at(std::process::id())));
  assert!(!GuiOutput.own(&at(std::process::id() + 1)));
  for keyed in [true, false] {
    KEYED.store(keyed, Ordering::Release);
    assert_eq!((GuiOutput.own(&None), GuiOutput.own(&at(0))), (keyed, keyed));
  }
}

#[cfg(all(test, target_os = "macos"))]
#[test]
fn needs_admin_is_not_in_the_admin_group() {
  let sh = r#"/usr/bin/dsmemberutil checkmembership -u "$(/usr/bin/id -u)" -G admin"#;
  let out = std::process::Command::new("/bin/sh").args(["-c", sh]).output().unwrap();
  let said = String::from_utf8(out.stdout).unwrap();
  assert_eq!(needs_admin(), said.contains("is not a member"), "{said}");
}

#[cfg(test)]
mod tests {
  use nimbo::input_method::Status;

  use super::*;

  /// Permissions opens once for whoever pastes and could type; not where typing is on, there is
  /// no input method, nothing pastes or pasting is turned off.
  #[test]
  fn typing_is_offered_once_to_who_pastes() {
    let s = Settings::default();
    for off in [Status::NotInstalled, Status::Outdated, Status::Disabled, Status::Unselected] {
      assert!(offers_typing(&s, Some(off), true), "{off:?}");
    }

    let off = Some(Status::NotInstalled);
    assert!(!offers_typing(&s, Some(Status::Ready), true));
    assert!(!offers_typing(&s, None, true));
    assert!(!offers_typing(&s, off, false));
    assert!(!offers_typing(&Settings { auto_paste: false, ..s.clone() }, off, true));
    assert!(!offers_typing(&Settings { typing_offered: true, ..s }, off, true));
  }
}
