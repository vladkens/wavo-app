// Copyright (c) vladkens | MIT License | https://github.com/vladkens/wavo-app

//! `settings.json` in the data home: a missing file or field is the default; a file that does not
//! parse is copied to `settings.json.bad` and the defaults are used. The window shows General's
//! eight and Advanced's nine, the code following each as stored, and only the defaults differ by
//! mode ([Settings::without_paste]); the rest are fixed (`#[serde(skip)]`): one behaviour for
//! everyone, whatever an older file says, and not written back.

use std::collections::BTreeMap;
use std::fs::{self, File};
use std::io::{ErrorKind, Write};
use std::path::Path;
use std::sync::OnceLock;
use std::time::Duration;

use anyhow::{Context, Result};
use isolang::Language;
use nimbo::{Hotkey, Locale, Localized, t};
use serde::{Deserialize, Serialize};

use crate::audio::Microphone;
use crate::history::Retention;

pub const FILE: &str = "settings.json";
/// [Settings::language] that follows the keyboard layout: its language, its row's model.
pub const KEYBOARD: &str = "keyboard";
// Option-Space on macOS, as dictation apps there have it; Ctrl+Alt+Space elsewhere, where Alt+Space
// opens a window's menu.
const DEFAULT_HOTKEY: &str =
  if cfg!(target_os = "macos") { "option+space" } else { "ctrl+alt+space" };
// The same with Shift.
const DEFAULT_INSERT_HOTKEY: &str =
  if cfg!(target_os = "macos") { "option+shift+space" } else { "ctrl+alt+shift+space" };

#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
#[serde(default)]
pub struct Settings {
  pub schema_version: u32,
  /// A chord (`option+space`) or a modifier alone (`left_option`, `fn`), nimbo's hotkey grammar.
  pub hotkey: String,
  /// Inserts the last dictation where the person types now, in the same grammar; `None` is off.
  pub insert_hotkey: Option<String>,
  pub activation: Activation,
  pub microphone: Microphone,
  /// A language code, `auto` for the model to detect it, or [KEYBOARD].
  pub language: String,
  /// A model name or a GGUF file path; `None` is the first model found.
  pub model: Option<String>,
  /// With [KEYBOARD], the model of a layout's language (`ru`: `gigaam-v3`), `None` for `model`,
  /// picked as the default; a language without an entry is `model`'s too.
  pub keyboard_models: BTreeMap<String, Option<String>>,
  pub auto_paste: bool,
  /// A text not pasted (auto-paste off, no Accessibility, the focus moved) goes on the clipboard.
  pub copy_unpasted: bool,
  /// Leave the text on the clipboard instead of restoring it after the paste.
  #[serde(skip)]
  pub keep_in_clipboard: bool,
  /// The text comes without hesitation sounds, and its paste ends with a space and goes on a
  /// sentence the paste before it left open.
  #[serde(skip)]
  pub clean_text: bool,
  /// Free the idle model after this many minutes: 0 right after each dictation, `None` never.
  pub unload_after_minutes: Option<u32>,
  /// Parakeet and GigaAM run on the Neural Engine once prepared for it, else on the GPU.
  #[serde(skip)]
  pub neural_engine: bool,
  pub history_retention: Retention,
  /// Launch at login.
  pub autostart: bool,
  pub hud_position: HudPosition,
  pub hud_style: HudStyle,
  /// The HUD shows the text while the person speaks ([crate::live]).
  pub live_preview: bool,
  /// After each dictation the HUD says how long the text took: a debugging aid.
  #[serde(skip)]
  pub show_transcription_time: bool,
  /// Wayland's GlobalShortcuts portal took the hotkey once: later launches bind it without a click
  /// (the desktop remembers the person's answer).
  pub hotkey_portal: bool,
  /// Check for a new version at launch and once a day, and offer it in the menu (a release only).
  #[serde(skip)]
  pub auto_update: bool,
  /// The answer to the ask for a star on GitHub: starred, never asked again; or put off in a
  /// [STAR_ROUND], asked again in a later one.
  pub star: Option<Star>,
  /// An answer before [Settings::star]: put off in the first round.
  #[serde(skip_serializing)]
  pub(crate) star_asked: bool,
  /// Since when dictations and meetings count toward that ask (Unix ms): the first start that
  /// asks, so an update with many dictations behind it, or a round after the one put off, doesn't
  /// ask at once.
  pub star_since: Option<i64>,
  /// Permissions opened once by itself for whoever pasted before Wavo could type
  /// ([crate::input_method]).
  pub typing_offered: bool,
  /// The language of Wavo's own texts, a tag of [crate::LANGUAGES] (`ru`); `None` is the
  /// system's.
  pub app_language: Option<String>,
  /// A dictation during a meeting is in its transcript, as pasted; else its words are left out.
  #[serde(skip)]
  pub meetings_dictations: bool,
  /// Words of "Them" that come back through the microphone are dropped from "Me".
  #[serde(skip)]
  pub meetings_echo: bool,
  /// "Them" is told apart by voice ([crate::engine::diarizer]): "Them 1", "Them 2"….
  #[serde(skip)]
  pub meetings_speakers: bool,
  /// What a call's start does (`call_detect`, macOS).
  pub meetings_calls: OnCall,
  /// The apps whose calls neither ask nor record: `call_detect`'s app ids.
  pub meetings_ignored_apps: Vec<String>,
  /// A call's end stops the recording that saw it (`call_detect`, macOS).
  #[serde(skip)]
  pub meetings_stop_with_call: bool,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Default, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum Activation {
  /// Records while the hotkey is held; a tap starts a recording the next press stops.
  #[default]
  HoldOrToggle,
  PushToTalk,
  Toggle,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Default, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum HudPosition {
  #[default]
  Bottom,
  Top,
}

/// The round of the ask for a star: a release that raises it asks again whoever put it off,
/// counting from its first start; who starred isn't asked again.
pub const STAR_ROUND: u32 = 1;

/// The answer to the ask for a star.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum Star {
  Starred,
  /// Put off in this [STAR_ROUND].
  Later(u32),
}

/// What a call's start does: ask whether to record it, record it, or nothing.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Default, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum OnCall {
  #[default]
  Ask,
  Always,
  Never,
}

/// The HUD's pill under a dictation: the icon's colours flowing, or the plain pill of the system's
/// appearance.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Default, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum HudStyle {
  #[default]
  Gradient,
  Plain,
}

/// The text while speaking is on by default where the model keeps up with it: on a Mac, or with a
/// discrete GPU; an integrated or software one would be busy all the time while speaking. Probed
/// once: wavo reads the adapters' info only, in milliseconds.
fn live_default() -> bool {
  static FAST: OnceLock<bool> = OnceLock::new();
  *FAST.get_or_init(|| {
    cfg!(target_os = "macos")
      || wavo::devices()
        .is_ok_and(|d| d.first().is_some_and(|d| d.kind == wavo::DeviceKind::DiscreteGpu))
  })
}

impl Default for Settings {
  fn default() -> Self {
    Self {
      schema_version: 1,
      hotkey: DEFAULT_HOTKEY.into(),
      insert_hotkey: Some(DEFAULT_INSERT_HOTKEY.into()),
      activation: Activation::HoldOrToggle,
      microphone: Microphone::Automatic,
      language: "auto".into(),
      model: None,
      keyboard_models: BTreeMap::new(),
      auto_paste: true,
      copy_unpasted: false,
      keep_in_clipboard: false,
      clean_text: true,
      unload_after_minutes: Some(15),
      neural_engine: true,
      history_retention: Retention::Unlimited,
      autostart: false,
      hud_position: HudPosition::Bottom,
      hud_style: HudStyle::Gradient,
      live_preview: live_default(),
      show_transcription_time: false,
      hotkey_portal: false,
      auto_update: true,
      star: None,
      star_asked: false,
      star_since: None,
      typing_offered: false,
      app_language: None,
      meetings_dictations: true,
      meetings_echo: true,
      meetings_speakers: true,
      meetings_calls: OnCall::Ask,
      meetings_ignored_apps: Vec::new(),
      meetings_stop_with_call: true,
    }
  }
}

impl Settings {
  /// The defaults where pasting can't work (a Mac account that isn't an administrator).
  pub fn without_paste() -> Self {
    Self { auto_paste: false, copy_unpasted: true, ..Self::default() }
  }

  /// The settings at `path`, and a warning when they could not be used.
  pub fn load(path: &Path) -> (Self, Option<String>) {
    let bytes = match fs::read(path) {
      Ok(bytes) => bytes,
      Err(e) if e.kind() == ErrorKind::NotFound => return (Self::default(), None),
      // Moved aside, as one that does not parse: the next save must not write over it.
      Err(e) => {
        let bad = path.with_extension("json.bad");
        let moved = fs::rename(path, &bad);
        let (path, kept) = (path.display(), bad.display());
        let warning = match moved {
          Ok(()) => t!("{path}: {e}; using the defaults, the file kept as {kept}", path, e, kept),
          Err(_) => t!("{path}: {e}; using the defaults", path, e),
        };
        return (Self::default(), Some(warning));
      }
    };

    match serde_json::from_slice::<Self>(&bytes) {
      Ok(mut settings) => {
        if std::mem::take(&mut settings.star_asked) && settings.star.is_none() {
          settings.star = Some(Star::Later(1));
        }

        // From before the insert shortcut, whose default the person dictates with: off.
        let had = serde_json::from_slice::<serde_json::Value>(&bytes);
        let new = had.is_ok_and(|v| v.get("insert_hotkey").is_none());
        let insert = settings.insert_hotkey.as_deref().and_then(|h| Hotkey::parse(h).ok());
        if new && insert == Hotkey::parse(&settings.hotkey).ok() {
          settings.insert_hotkey = None;
        }

        // A custom model wavo has built in since: by wavo's name.
        let rows = settings.keyboard_models.values_mut().flatten();
        for model in settings.model.iter_mut().chain(rows) {
          let named = |m: &&wavo::hub::ModelInfo| *model == format!("{}/{}", m.repo(), m.file());
          if let Some(m) = wavo::hub::MODELS.iter().find(named) {
            *model = m.name.into();
          }
        }

        (settings, None)
      }
      Err(e) => {
        let bad = path.with_extension("json.bad");
        let _ = fs::write(&bad, &bytes);
        let (path, kept) = (path.display(), bad.display());
        let warning =
          t!("{path} is invalid ({e}); using the defaults, the file kept as {kept}", path, e, kept);
        (Self::default(), Some(warning))
      }
    }
  }

  /// Writes through a temporary file renamed into place: the old file or the new one, never half.
  pub fn save(&self, path: &Path) -> Result<()> {
    let dir = path.parent().unwrap();
    fs::create_dir_all(dir).with_context(|| format!("create {}", dir.display()))?;

    let mut json = serde_json::to_vec_pretty(self)?;
    json.push(b'\n');

    let tmp = path.with_extension("json.tmp");
    let mut file = File::create(&tmp)?;
    file.write_all(&json)?;
    file.sync_all()?;
    fs::rename(&tmp, path)?;
    Ok(())
  }

  /// The ask for a star is due in this [STAR_ROUND]: not answered yet, or put off in an earlier
  /// round.
  pub fn star_due(&self) -> bool {
    match self.star {
      None => true,
      Some(Star::Later(round)) => round < STAR_ROUND,
      Some(Star::Starred) => false,
    }
  }

  /// A shortcut is a modifier key alone (`fn`, `right_option`), which only the event tap hears: it
  /// needs Accessibility on macOS.
  pub fn single_key(&self) -> bool {
    let keys = [Some(&self.hotkey), self.insert_hotkey.as_ref()];
    keys.into_iter().flatten().any(|h| matches!(Hotkey::parse(h), Ok(Hotkey::Modifier(_))))
  }

  /// The insert shortcut turned on: its default, or the dictation's when that one has it.
  pub fn insert_default(&self) -> String {
    let taken = Hotkey::parse(&self.hotkey) == Hotkey::parse(DEFAULT_INSERT_HOTKEY);
    if taken { DEFAULT_HOTKEY } else { DEFAULT_INSERT_HOTKEY }.into()
  }

  /// The paste puts the clipboard back afterwards, which needs reading it.
  pub fn restores_clipboard(&self) -> bool {
    self.auto_paste && !self.keep_in_clipboard
  }

  /// The language chosen for the engine; `None` (empty, `auto` or [KEYBOARD]) leaves it to the
  /// model, or to the layout.
  pub fn engine_language(&self) -> Option<String> {
    chosen_language(&self.language)
  }

  pub fn follows_keyboard(&self) -> bool {
    self.language == KEYBOARD
  }

  /// The model choice and the language of a dictation while the keyboard layout's language is
  /// `keyboard`: with [KEYBOARD] its row's model, else `model`, asked in that language (detected
  /// for a layout without one); otherwise the ones chosen.
  pub fn route(&self, keyboard: Option<&str>) -> (Option<String>, Option<String>) {
    if !self.follows_keyboard() {
      return (self.model.clone(), self.engine_language());
    }

    let row = keyboard.and_then(|k| self.keyboard_models.get(k)).and_then(Option::as_ref);
    let model = row.or(self.model.as_ref());
    (model.cloned(), keyboard.map(str::to_owned))
  }

  /// The language of the app's texts: [Settings::app_language], the system's when it is none of
  /// [crate::LANGUAGES].
  pub fn locale(&self) -> Locale {
    let tag = self.app_language.as_deref();
    let known = crate::LANGUAGES.iter().find(|l| Some(l.0) == tag);
    known.map_or(Locale::System, |l| Locale::Tag(l.0))
  }

  /// [Settings::locale] of the file at `path`, read without a word: [Settings::load]'s warning
  /// and its copy aside are the session's.
  pub fn locale_at(path: &Path) -> Locale {
    let settings = fs::read(path).ok().and_then(|b| serde_json::from_slice::<Self>(&b).ok());
    settings.unwrap_or_default().locale()
  }

  pub fn unload_after(&self) -> Option<Duration> {
    self.unload_after_minutes.map(|m| Duration::from_secs(u64::from(m) * 60))
  }
}

/// `language` unless it is empty, `auto` or [KEYBOARD].
fn chosen_language(language: &str) -> Option<String> {
  let code = language.trim();
  let chosen = !code.is_empty() && !code.eq_ignore_ascii_case("auto") && code != KEYBOARD;
  chosen.then(|| code.to_owned())
}

// MARK: Languages

/// A language's name in the app's language by the code wavo's models list it under (`ru`:
/// `Russian`): ISO 639-1, else 639-3, and Whisper's `jw` for Javanese; a code the table misses by
/// its English name, an unknown one as it is.
pub fn language_name(code: &str) -> String {
  language(code).map_or_else(|| english_name(code), |l| l.as_str().to_owned())
}

/// A language's English name by its code, as [language_name] takes it: for a search in either.
pub fn english_name(code: &str) -> String {
  if let Some(l) = language(code) {
    return l.key().to_owned();
  }

  let lower = code.to_ascii_lowercase();
  let language = Language::from_639_1(&lower).or_else(|| Language::from_639_3(&lower));
  language.map_or_else(|| code.to_owned(), |l| l.to_name().to_owned())
}

/// The name of the language `code` (any case, `jw` for `jv`) to translate.
fn language(code: &str) -> Option<Localized> {
  let lower = code.to_ascii_lowercase();
  let lower = if lower == "jw" { "jv" } else { lower.as_str() };
  NAMES.iter().find(|n| n.0 == lower).map(|n| n.1)
}

/// The names of the languages of wavo's models, in English as isolang names them, but the
/// names in use where isolang's are formal (Modern Greek, Panjabi, Yue Chinese).
const NAMES: [(&str, Localized); 104] = [
  // Translators: a language, as a list of languages names it.
  ("af", t!("Afrikaans")),
  ("am", t!("Amharic")),
  ("ar", t!("Arabic")),
  ("as", t!("Assamese")),
  ("az", t!("Azerbaijani")),
  ("ba", t!("Bashkir")),
  ("be", t!("Belarusian")),
  ("bg", t!("Bulgarian")),
  ("bn", t!("Bengali")),
  ("bo", t!("Tibetan")),
  ("br", t!("Breton")),
  ("bs", t!("Bosnian")),
  ("ca", t!("Catalan")),
  ("cs", t!("Czech")),
  ("cy", t!("Welsh")),
  ("da", t!("Danish")),
  ("de", t!("German")),
  ("el", t!("Greek")),
  ("en", t!("English")),
  ("es", t!("Spanish")),
  ("et", t!("Estonian")),
  ("eu", t!("Basque")),
  ("fa", t!("Persian")),
  ("fi", t!("Finnish")),
  ("fil", t!("Filipino")),
  ("fo", t!("Faroese")),
  ("fr", t!("French")),
  ("gl", t!("Galician")),
  ("gu", t!("Gujarati")),
  ("ha", t!("Hausa")),
  ("haw", t!("Hawaiian")),
  ("he", t!("Hebrew")),
  ("hi", t!("Hindi")),
  ("hr", t!("Croatian")),
  ("ht", t!("Haitian Creole")),
  ("hu", t!("Hungarian")),
  ("hy", t!("Armenian")),
  ("id", t!("Indonesian")),
  ("is", t!("Icelandic")),
  ("it", t!("Italian")),
  ("ja", t!("Japanese")),
  ("jv", t!("Javanese")),
  ("ka", t!("Georgian")),
  ("kk", t!("Kazakh")),
  ("km", t!("Khmer")),
  ("kn", t!("Kannada")),
  ("ko", t!("Korean")),
  ("ku", t!("Kurdish")),
  ("ky", t!("Kyrgyz")),
  ("la", t!("Latin")),
  ("lb", t!("Luxembourgish")),
  ("ln", t!("Lingala")),
  ("lo", t!("Lao")),
  ("lt", t!("Lithuanian")),
  ("lv", t!("Latvian")),
  ("mg", t!("Malagasy")),
  ("mi", t!("Maori")),
  ("mk", t!("Macedonian")),
  ("ml", t!("Malayalam")),
  ("mn", t!("Mongolian")),
  ("mr", t!("Marathi")),
  ("ms", t!("Malay")),
  ("mt", t!("Maltese")),
  ("my", t!("Burmese")),
  ("ne", t!("Nepali")),
  ("nl", t!("Dutch")),
  ("nn", t!("Norwegian Nynorsk")),
  ("no", t!("Norwegian")),
  ("oc", t!("Occitan")),
  ("or", t!("Odia")),
  ("pa", t!("Punjabi")),
  ("pl", t!("Polish")),
  ("ps", t!("Pashto")),
  ("pt", t!("Portuguese")),
  ("ro", t!("Romanian")),
  ("ru", t!("Russian")),
  ("sa", t!("Sanskrit")),
  ("sd", t!("Sindhi")),
  ("si", t!("Sinhala")),
  ("sk", t!("Slovak")),
  ("sl", t!("Slovenian")),
  ("sn", t!("Shona")),
  ("so", t!("Somali")),
  ("sq", t!("Albanian")),
  ("sr", t!("Serbian")),
  ("su", t!("Sundanese")),
  ("sv", t!("Swedish")),
  ("sw", t!("Swahili")),
  ("ta", t!("Tamil")),
  ("te", t!("Telugu")),
  ("tg", t!("Tajik")),
  ("th", t!("Thai")),
  ("tk", t!("Turkmen")),
  ("tl", t!("Tagalog")),
  ("tr", t!("Turkish")),
  ("tt", t!("Tatar")),
  ("uk", t!("Ukrainian")),
  ("ur", t!("Urdu")),
  ("uz", t!("Uzbek")),
  ("vi", t!("Vietnamese")),
  ("yi", t!("Yiddish")),
  ("yo", t!("Yoruba")),
  ("yue", t!("Cantonese")),
  ("zh", t!("Chinese")),
];

/// The code wavo's models list a language under, from a language tag's (`ru`): Whisper's `jw` for
/// Javanese's `jv`.
pub fn model_language(code: String) -> String {
  if code == "jv" { "jw".to_owned() } else { code }
}

#[cfg(test)]
mod tests {
  use super::*;
  use crate::audio::Choice;
  use crate::testing::TempDir;

  #[test]
  fn saves_and_loads_back() {
    let dir = TempDir::new("settings-save");
    let path = dir.path().join("nested").join(FILE);
    assert_eq!(Settings::load(&path), (Settings::default(), None));

    let settings = Settings {
      hotkey: "fn".into(),
      activation: Activation::Toggle,
      microphone: Microphone::Device(Choice {
        id: Some("uid-1".into()),
        name: "RØDE PodMic USB".into(),
      }),
      language: "ru".into(),
      unload_after_minutes: None,
      history_retention: Retention::Days30,
      hud_position: HudPosition::Top,
      hud_style: HudStyle::Plain,
      ..Settings::default()
    };
    settings.save(&path).unwrap();
    assert_eq!(Settings::load(&path), (settings, None));
    let text = fs::read_to_string(&path).unwrap();
    assert!(
      text.contains(r#""history_retention": "30d""#) && text.contains(r#""hud_style": "plain""#)
    );
    assert_eq!(fs::read_dir(path.parent().unwrap()).unwrap().count(), 1, "no temporary file left");

    // An older file: missing fields are the defaults, a retired one is dropped.
    fs::write(&path, r#"{"hotkey": "fn", "start_in_tray": true}"#).unwrap();
    let older = Settings { hotkey: "fn".into(), ..Settings::default() };
    assert_eq!(Settings::load(&path), (older, None));

    // One from before the redesign keeps the values of settings; a fixed one's is dropped, and
    // not written back.
    let before = r#"{"activation": "push_to_talk", "auto_paste": false, "hud_style": "plain",
      "unload_after_minutes": null, "app_language": "ru", "meetings_language": "de",
      "meetings_echo": false, "auto_update": false, "keep_in_clipboard": true}"#;
    fs::write(&path, before).unwrap();
    let kept = Settings {
      activation: Activation::PushToTalk,
      auto_paste: false,
      hud_style: HudStyle::Plain,
      unload_after_minutes: None,
      app_language: Some("ru".into()),
      ..Settings::default()
    };
    assert_eq!(Settings::load(&path), (kept, None));
    Settings::load(&path).0.save(&path).unwrap();
    let text = fs::read_to_string(&path).unwrap();
    let dropped = ["meetings_echo", "keep_in_clipboard", "meetings_language"];
    assert!(dropped.iter().all(|k| !text.contains(k)), "{text}");

    // The microphone as stored: `null` is the system default, as before Automatic.
    for (stored, mic) in [("null", Microphone::System), (r#""automatic""#, Microphone::Automatic)] {
      fs::write(&path, format!(r#"{{"microphone": {stored}}}"#)).unwrap();
      assert_eq!(Settings::load(&path).0.microphone, mic, "{stored}");
      Settings { microphone: mic, ..Settings::default() }.save(&path).unwrap();
      assert!(fs::read_to_string(&path).unwrap().contains(&format!(r#""microphone": {stored}"#)));
    }

    // The star's ask answered before its rounds: put off in the first; written as its answer.
    fs::write(&path, r#"{"star_asked": true}"#).unwrap();
    let put_off = Settings { star: Some(Star::Later(1)), ..Settings::default() };
    assert_eq!(Settings::load(&path), (put_off.clone(), None));
    put_off.save(&path).unwrap();
    let text = fs::read_to_string(&path).unwrap();
    let star = serde_json::from_str::<serde_json::Value>(&text).unwrap()["star"].clone();
    assert!(star == serde_json::json!({"later": 1}) && !text.contains("star_asked"), "{text}");
    for (star, due) in [(None, true), (Some(Star::Starred), false)]
      .into_iter()
      .chain([(Some(Star::Later(STAR_ROUND)), false), (Some(Star::Later(STAR_ROUND - 1)), true)])
    {
      assert_eq!(Settings { star, ..Settings::default() }.star_due(), due, "{star:?}");
    }

    // The history kept until Wavo quits.
    let memory = Settings { history_retention: Retention::UntilQuit, ..Settings::default() };
    memory.save(&path).unwrap();
    assert!(fs::read_to_string(&path).unwrap().contains(r#""history_retention": "until_quit""#));
    assert_eq!(Settings::load(&path), (memory, None));
  }

  /// The layout's row, else the model, in the layout's language; any other choice as chosen,
  /// whatever the layout.
  #[test]
  fn a_dictation_routes_by_the_keyboard_layout() {
    let rows =
      BTreeMap::from([("ru".to_owned(), Some("gigaam-v3".to_owned())), ("de".into(), None)]);
    let model = Some("parakeet-v3".to_owned());
    let keyboard =
      Settings { language: KEYBOARD.into(), model, keyboard_models: rows, ..Settings::default() };
    let some = |s: &str| Some(s.to_owned());
    assert_eq!(keyboard.route(Some("ru")), (some("gigaam-v3"), some("ru")));
    assert_eq!(keyboard.route(Some("en")), (some("parakeet-v3"), some("en")));
    assert_eq!(keyboard.route(Some("de")), (some("parakeet-v3"), some("de")), "the default picked");
    assert_eq!(keyboard.route(None), (some("parakeet-v3"), None), "a layout without a language");
    assert_eq!(keyboard.engine_language(), None);

    let fixed = Settings { language: "de".into(), ..keyboard.clone() };
    assert_eq!(fixed.route(Some("ru")), (some("parakeet-v3"), some("de")));
    let auto = Settings { language: "auto".into(), ..keyboard };
    assert_eq!(auto.route(Some("ru")), (some("parakeet-v3"), None));
  }

  /// A file from before the insert shortcut gets the default; one turned off stays off.
  #[test]
  fn the_insert_shortcut_is_on_unless_turned_off() {
    let dir = TempDir::new("settings-insert");
    let path = dir.path().join(FILE);
    let load = |text: &str| {
      fs::write(&path, text).unwrap();
      Settings::load(&path).0.insert_hotkey
    };
    assert_eq!(load(r#"{"hotkey": "fn"}"#).as_deref(), Some(DEFAULT_INSERT_HOTKEY));
    assert_eq!(load(r#"{"insert_hotkey": null}"#), None);
    let taken = format!(r#"{{"hotkey": "{DEFAULT_INSERT_HOTKEY}"}}"#);
    assert_eq!(load(&taken), None, "the person dictates with it");
    let off = Settings { insert_hotkey: None, ..Settings::default() };
    off.save(&path).unwrap();
    assert_eq!(Settings::load(&path).0, off);
  }

  #[test]
  fn a_file_that_does_not_parse_is_kept_aside() {
    let dir = TempDir::new("settings-bad");
    let path = dir.path().join(FILE);
    for text in [r#"{"hotkey": "#, r#"{"history_retention": "sometimes"}"#] {
      fs::write(&path, text).unwrap();
      let (settings, warning) = Settings::load(&path);
      assert_eq!(settings, Settings::default());
      assert!(warning.unwrap().contains("settings.json.bad"));
      assert_eq!(fs::read_to_string(dir.path().join("settings.json.bad")).unwrap(), text);
    }
  }

  /// The app's language: one of [crate::LANGUAGES] by its tag, else the system's.
  #[test]
  fn the_locale_is_the_app_language_set() {
    let locale = |tag: Option<&str>| {
      Settings { app_language: tag.map(str::to_owned), ..Settings::default() }.locale()
    };
    assert_eq!(locale(None), Locale::System);
    assert_eq!(locale(Some("ru")), Locale::Tag("ru"));
    assert_eq!(locale(Some("en")), Locale::Tag("en"));
    assert_eq!(locale(Some("xx")), Locale::System, "a language the app has no catalog for");
    let dir = crate::testing::TempDir::new("settings-locale");
    let path = dir.path().join(FILE);
    assert_eq!(Settings::locale_at(&path), Locale::System, "no file");
    fs::write(&path, r#"{"app_language": "ru"}"#).unwrap();
    assert_eq!(Settings::locale_at(&path), Locale::Tag("ru"));
  }

  #[test]
  fn a_custom_model_built_in_since_goes_by_wavos_name() {
    let dir = std::env::temp_dir().join(format!("wavo-settings-dev-{}", std::process::id()));
    let path = dir.join("settings.json");
    let (dev, other) = ("alesha-pro/GigaAM-Dev-GGUF/GigaAM-Dev-Q8_0.gguf", "org/repo/a.gguf");
    let rows = [("ru", Some(dev)), ("en", Some(other)), ("de", None)];
    let rows = rows.map(|(k, m)| (k.to_owned(), m.map(str::to_owned)));
    let saved = Settings {
      model: Some(dev.into()),
      keyboard_models: rows.into_iter().collect(),
      ..Settings::default()
    };
    saved.save(&path).unwrap();
    let (s, warning) = Settings::load(&path);
    fs::remove_dir_all(&dir).unwrap();
    assert_eq!((s.model.as_deref(), warning), (Some("gigaam-v4-dev"), None));
    let row = |k: &str| s.keyboard_models[k].as_deref();
    assert_eq!([row("ru"), row("en"), row("de")], [Some("gigaam-v4-dev"), Some(other), None]);
  }

  #[test]
  fn every_language_of_wavos_models_has_a_name() {
    assert_eq!((language_name("EN"), language_name("jw")), ("English".into(), "Javanese".into()));
    for code in wavo::hub::MODELS.iter().chain(crate::tiny::models()).flat_map(|m| m.langs) {
      assert!(language(code).is_some(), "{code} has no name to translate");
    }

    // The English names are isolang's, which named them before, but the plain ones.
    let plain = [
      ("el", "Greek"),
      ("ht", "Haitian Creole"),
      ("ky", "Kyrgyz"),
      ("or", "Odia"),
      ("pa", "Punjabi"),
      ("ps", "Pashto"),
      ("yue", "Cantonese"),
    ];
    for (code, name) in NAMES {
      let language = Language::from_639_1(code).or_else(|| Language::from_639_3(code));
      let isolang = language.map(|l| l.to_name());
      let want = plain.iter().find(|p| p.0 == code).map_or(isolang, |p| Some(p.1));
      assert_eq!(want, Some(name.key()), "{code}");
    }

    // A layout's Javanese is the models' `jw`; the rest as they are.
    assert_eq!(
      (model_language("jv".into()), model_language("ru".into())),
      ("jw".into(), "ru".into())
    );
  }
}
