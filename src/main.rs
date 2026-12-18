// Copyright (c) vladkens | MIT License | https://github.com/vladkens/wavo-app

//! wavo-app: local dictation and meeting recording, a menu bar or tray app; `uninstall` on the
//! command line, and commands to the running app.

// No console window next to the app on Windows; a command attaches to the one it runs in.
#![cfg_attr(windows, windows_subsystem = "windows")]

mod app;
mod audio;
#[cfg(any(target_os = "macos", test))]
mod call_detect;
#[cfg(any(target_os = "macos", test))]
mod call_prompt;
mod cleanup;
mod cli;
mod engine;
mod history;
mod hud;
mod live;
mod meeting;
mod meeting_text;
mod menu;
mod mic_start;
mod numbers;
mod session;
mod settings;
mod system_audio;
#[cfg(test)]
mod testing;
mod track;
mod transfer;
mod updater;
mod window;

use std::fs::{self, File};
use std::io;
use std::path::{Path, PathBuf};
use std::sync::Arc;

use anyhow::Result;
use clap::{Parser, Subcommand, ValueEnum};
use nimbo::desktop::Launcher;
use nimbo::{AppInfo, Config, Credit, Localizations, Png, Presence, t};
use tracing::warn;
use tracing_subscriber::filter::{LevelFilter, Targets};
use tracing_subscriber::fmt;
use tracing_subscriber::prelude::*;

/// The build, as the app shows it: `v0.1.0-12-g3672a1b` (build.rs's `WAVO_VERSION`).
const VERSION: &str = concat!("v", env!("WAVO_VERSION"));

/// The app this build is: [RELEASE], or [DEV] built with `WAVO_FLAVOR=dev` (build.rs).
const INFO: AppInfo = if cfg!(wavo_dev) { DEV } else { RELEASE };

/// Wavo, as released and installed: its id is in every install (data, permissions, login item).
const RELEASE: AppInfo = AppInfo::new("me.vladkens.wavo", "Wavo")
  .version(env!("CARGO_PKG_VERSION"))
  .credits(&CREDITS)
  .presence(Presence::Accessory);

/// Wavo Dev, `make run`'s: an app of its own beside the installed Wavo, with its own data,
/// permissions, login item and instance, all by its id. It never updates itself.
const DEV: AppInfo = AppInfo::new("me.vladkens.wavo-dev", "Wavo Dev")
  .version(env!("CARGO_PKG_VERSION"))
  .credits(&CREDITS)
  .presence(Presence::Accessory);

/// What Wavo is made with, in the About window (the app menu's About Wavo, General's version
/// line): three short paragraphs, the names linking to their pages on macOS.
const CREDITS: [Credit; 3] = [
  // Translators: in the About window; keep the names wavo and nimbo as they are, they link to
  // their pages.
  Credit::new(t!("Speech recognition by wavo, drawn with nimbo."), &[WAVO, NIMBO]),
  Credit::new(
    t!(
      // Translators: in the About window; keep the names as they are, transcribe.cpp and ggml
      // link to their pages. The spaces inside each model's name don't break.
      "Models: OpenAI Whisper, NVIDIA Parakeet, Sber GigaAM, Useful Sensors Moonshine, \
       converted by transcribe.cpp for ggml."
    ),
    &[TRANSCRIBE, GGML],
  ),
  // Translators: in the About window; keep the name Handy as it is, it links to its page.
  Credit::new(t!("Inspired by Handy."), &[HANDY]),
];
const WAVO: (&str, &str) = ("wavo", "https://github.com/vladkens/wavo");
const NIMBO: (&str, &str) = ("nimbo", "https://github.com/vladkens/nimbo");
const TRANSCRIBE: (&str, &str) =
  ("transcribe.cpp", "https://github.com/handy-computer/transcribe.cpp");
const GGML: (&str, &str) = ("ggml", "https://github.com/ggml-org/ggml");
const HANDY: (&str, &str) = ("Handy", "https://github.com/cjpais/Handy");

/// The app's icon, decoded by nimbo when first shown; Wavo Dev's is orange, as its bundle's
/// (build.rs, scripts/dev-icon.py).
#[cfg(not(wavo_dev))]
const ICON: &[u8] = include_bytes!("../assets/icon.png");
#[cfg(wavo_dev)]
const ICON: &[u8] = include_bytes!(concat!(env!("OUT_DIR"), "/dev-icon.png"));

/// The app's log in its home, [home]: `~/Library/Application Support/me.vladkens.wavo/wavo.log`,
/// `%LOCALAPPDATA%\me.vladkens.wavo\wavo.log`, `~/.local/share/me.vladkens.wavo/wavo.log` (Wavo
/// Dev's in `me.vladkens.wavo-dev`).
const LOG_FILE: &str = "wavo.log";
/// A log past this at launch is started over.
const LOG_MAX: u64 = 5 << 20;

/// The launcher entry on Linux, as the AppImage's .desktop has it (Cargo.toml's
/// `[package.metadata.shipo]`).
const LAUNCHER: Launcher = Launcher::new(Png::icon(ICON))
  .comment("Local dictation: hold a hotkey, speak, and the text lands where you were typing")
  .categories(&["Utility", "Accessibility"]);

/// The app's translations (`make i18n` keeps them): its English texts are the keys.
const LOCALES: Localizations = &[
  ("de", include_str!("../locales/de.po")),
  ("es", include_str!("../locales/es.po")),
  ("fr", include_str!("../locales/fr.po")),
  ("it", include_str!("../locales/it.po")),
  ("ja", include_str!("../locales/ja.po")),
  ("ko", include_str!("../locales/ko.po")),
  ("pl", include_str!("../locales/pl.po")),
  ("pt-BR", include_str!("../locales/pt-BR.po")),
  ("ru", include_str!("../locales/ru.po")),
  ("tr", include_str!("../locales/tr.po")),
  ("uk", include_str!("../locales/uk.po")),
  ("zh-Hans", include_str!("../locales/zh-Hans.po")),
];

/// The languages Advanced › Language offers besides the system's, each by its own name: English,
/// the texts' own, and those of [LOCALES].
const LANGUAGES: [(&str, &str); 13] = [
  ("en", "English"),
  ("de", "Deutsch"),
  ("es", "Español"),
  ("fr", "Français"),
  ("it", "Italiano"),
  ("ja", "日本語"),
  ("ko", "한국어"),
  ("pl", "Polski"),
  ("pt-BR", "Português (Brasil)"),
  ("ru", "Русский"),
  ("tr", "Türkçe"),
  ("uk", "Українська"),
  ("zh-Hans", "简体中文"),
];

/// `cfg` with the app's translations, and its icon in the title bar and taskbar; macOS shows the
/// bundle's. Every window's, the HUD's too.
fn app_config(cfg: Config) -> Config {
  #[cfg(not(target_os = "macos"))]
  let cfg = cfg.png_icon(Png::icon(ICON));

  cfg.localizations(LOCALES)
}

#[derive(Parser)]
#[command(version = VERSION, about = "Local dictation")]
struct Cli {
  #[command(subcommand)]
  command: Option<Command>,
}

#[derive(Subcommand)]
enum Command {
  #[command(about = cli::UNINSTALL)]
  Uninstall {
    /// Say what it would do, change nothing
    #[arg(long)]
    dry_run: bool,
    #[arg(short, long, help = cli::YES)]
    yes: bool,
  },
  /// Start or stop a dictation in the running app: for a shortcut in the desktop's own settings
  /// where Wavo's hotkey can't be (GNOME before 48 on Wayland)
  Toggle,
  /// Record a meeting in the running app, as the menu's items do: for a script or a call app's
  /// hook
  Meeting { what: Meeting },
  /// Quit the running app
  #[command(hide = true)]
  Quit,
}

#[derive(Clone, Copy, ValueEnum)]
enum Meeting {
  /// Record Meeting
  Start,
  /// Stop Recording
  Stop,
  /// Pause My Microphone: "Me" records silence
  PauseMic,
  /// The microphone again
  ResumeMic,
}

fn main() -> Result<()> {
  // First, before any thread: run as an update's installer it never returns; else the failure of
  // the update that started this app.
  let updated = shipo::finish();
  // Windows: only for arguments (a command, `--help`, a mistake), which print. Attached, the app
  // would print its logs after the prompt, and closing that console would end it without its quit
  // hook.
  if std::env::args_os().len() > 1 {
    nimbo::attach_console();
  }

  let cli = Cli::parse();
  // The app logs into a file too: launched from the desktop it has no stderr.
  init_tracing(cli.command.is_none().then(home).as_deref());
  match cli.command {
    None => app::run(updated),
    Some(Command::Uninstall { dry_run, yes }) => cli::uninstall(dry_run, yes),
    Some(Command::Toggle) => cli::send("toggle"),
    Some(Command::Meeting { what }) => cli::send(match what {
      Meeting::Start => "meeting-start",
      Meeting::Stop => "meeting-stop",
      Meeting::PauseMic => "meeting-pause-mic",
      Meeting::ResumeMic => "meeting-resume-mic",
    }),
    Some(Command::Quit) => cli::send("quit"),
  }
}

/// Settings, history and the log: `$WAVO_HOME`, else the platform's data dir of the app's id
/// ([INFO]). Models are in the Hugging Face cache, which Wavo Dev shares.
fn home() -> PathBuf {
  match std::env::var_os("WAVO_HOME") {
    Some(dir) if !dir.is_empty() => PathBuf::from(dir),
    _ => nimbo::paths::data_dir(INFO.id()),
  }
}

/// Logs go to stderr and, given a home, to its [LOG_FILE], filtered by `WAVO_LOG`
/// (`warn,wavo_app=debug`).
fn init_tracing(home: Option<&Path>) {
  let filter = std::env::var("WAVO_LOG").ok().and_then(|f| f.parse::<Targets>().ok());
  let filter = filter.unwrap_or_else(|| {
    Targets::new().with_default(LevelFilter::WARN).with_target("wavo_app", LevelFilter::INFO)
  });

  let (file, error) = match home.map(open_log).transpose() {
    Ok(file) => (file, None),
    Err(e) => (None, Some(e)),
  };

  tracing_subscriber::registry()
    .with(fmt::layer().with_writer(io::stderr))
    .with(file.map(|f| fmt::layer().with_ansi(false).with_writer(Arc::new(f))))
    .with(filter)
    .init();

  if let Some(e) = error {
    warn!("the log file: {e}");
  }
}

/// [LOG_FILE] in `home`, appended to; started over when past [LOG_MAX].
fn open_log(home: &Path) -> io::Result<File> {
  fs::create_dir_all(home)?;
  let path = home.join(LOG_FILE);
  if fs::metadata(&path).is_ok_and(|m| m.len() > LOG_MAX) {
    File::create(&path)?;
  }

  File::options().create(true).append(true).open(path)
}

#[cfg(test)]
mod tests {
  use std::io::Write;

  use super::*;
  use crate::testing::TempDir;

  /// Each language but English has its catalog, every text in it translated and none fuzzy:
  /// `make i18n` brings them up to the sources.
  #[test]
  fn every_catalog_is_complete() {
    for (tag, _) in LANGUAGES.iter().filter(|l| l.0 != "en") {
      let (_, po) = LOCALES.iter().find(|c| c.0 == *tag).expect("a catalog");
      for entry in po.split("\n\n").skip(1).filter(|e| !e.trim().is_empty()) {
        assert!(!entry.contains("#, fuzzy"), "{tag}: fuzzy: {entry}");
        let lines: Vec<&str> = entry.lines().collect();
        for (i, line) in lines.iter().enumerate() {
          let next = lines.get(i + 1).is_some_and(|l| l.starts_with('"'));
          let empty = line.starts_with("msgstr") && line.ends_with(" \"\"") && !next;
          assert!(!empty, "{tag}: not translated: {entry}");
        }
      }
    }
  }

  /// The About window's names link wherever a language puts them: each translation of the
  /// credits keeps them as they are.
  #[test]
  fn every_translation_of_the_credits_keeps_its_names() {
    // An entry's string, its quoted lines joined: `msgid` or `msgstr`.
    let field = |entry: &str, name: &str| -> String {
      let at = entry.lines().skip_while(|l| !l.starts_with(&format!("{name} ")));
      let mut lines = at.take_while(|l| l.starts_with(name) || l.starts_with('"'));
      let quoted = |l: &str| l[l.find('"').unwrap() + 1..l.len() - 1].replace("\\\"", "\"");
      lines.by_ref().map(quoted).collect()
    };
    for (tag, po) in LOCALES {
      for c in CREDITS {
        let entry = po.split("\n\n").find(|e| field(e, "msgid") == c.text.key());
        let text = field(entry.unwrap_or_else(|| panic!("{tag}: {}", c.text.key())), "msgstr");
        for (name, _) in c.links {
          assert!(text.contains(name), "{tag}: {name} in {text}");
        }
      }
    }
  }

  #[test]
  fn wavo_dev_is_an_app_of_its_own() {
    // What installs and macOS know Wavo by: never changed.
    assert_eq!((RELEASE.id(), RELEASE.name()), ("me.vladkens.wavo", "Wavo"));
    assert_eq!((DEV.id(), DEV.name()), ("me.vladkens.wavo-dev", "Wavo Dev"));
    let folder = |info: AppInfo| nimbo::paths::data_dir(info.id()).file_name().unwrap().to_owned();
    assert_eq!(folder(RELEASE), "me.vladkens.wavo");
    assert_eq!(folder(DEV), "me.vladkens.wavo-dev");
    assert_eq!(
      INFO.id(),
      RELEASE.id(),
      "without WAVO_FLAVOR, as `make test` and CI build, it is Wavo"
    );
  }

  #[test]
  fn wavo_dev_has_the_icon_in_orange() {
    let release = include_bytes!("../assets/icon.png");
    if !cfg!(wavo_dev) {
      assert_eq!(ICON, release, "Wavo shows its own icon");
      return;
    }

    // The PNG's chunks, kind and body: only the palette differs, the pixels stay.
    let chunks = |png: &'static [u8]| {
      let mut at = 8;
      let mut out = vec![];
      while at < png.len() {
        let size = u32::from_be_bytes(png[at..at + 4].try_into().unwrap()) as usize;
        out.push((&png[at + 4..at + 8], &png[at + 8..at + 8 + size]));
        at += 12 + size;
      }

      out
    };
    let (dev, release) = (chunks(ICON), chunks(release));
    assert_eq!(dev.len(), release.len());
    for ((kind, body), (release_kind, release_body)) in dev.into_iter().zip(release) {
      assert_eq!(kind, release_kind);
      if kind != b"PLTE" {
        assert_eq!(body, release_body, "{}", String::from_utf8_lossy(kind));
        continue;
      }

      assert_ne!(body, release_body, "the palette recoloured");
      // Orange or grey: red the most, blue the least.
      assert!(body.as_chunks::<3>().0.iter().all(|[r, g, b]| r >= g && g >= b), "{body:?}");
    }
  }

  #[test]
  fn the_log_is_appended_to_until_too_big() {
    let dir = TempDir::new("log");
    let home = dir.path().join("home");
    let path = home.join(LOG_FILE);
    writeln!(open_log(&home).unwrap(), "one").unwrap();
    writeln!(open_log(&home).unwrap(), "two").unwrap();
    assert_eq!(fs::read_to_string(&path).unwrap(), "one\ntwo\n", "the home made, then appended");

    File::options().write(true).open(&path).unwrap().set_len(LOG_MAX + 1).unwrap();
    writeln!(open_log(&home).unwrap(), "three").unwrap();
    assert_eq!(fs::read_to_string(&path).unwrap(), "three\n", "started over");
  }
}
