// Copyright (c) vladkens | MIT License | https://github.com/vladkens/wavo-app

//! Settings › General: the seven settings, by what they are for (what records and in which
//! language, the key, calls, the system), and the version, the links and the credits under them;
//! the rest are under Advanced.

use std::collections::BTreeMap;

use nimbo::autostart::State as Autostart;
use nimbo::{
  Align, FormRow, FormStyle, Hotkey, Icon, Id, Localized, Section, Style, Tag, TextStyle, Ui, grow,
  open, paths, t,
};
use tracing::info;
use wavo::hub::{self, ModelInfo};

use super::models::{pretty, rank, recommended, shown};
use super::{Mark, PAGE_X, Tab, Wavo, marked, pick};
use crate::audio::{self, Auto, Choice, Microphone, Transport};
use crate::history::{RECORDINGS_DIR, Retention};
use crate::session::label;
use crate::settings::{Activation, KEYBOARD, Settings, language_name};
use crate::updater::{self, State as Update};
use crate::{meeting, mic_start};

const SOURCE: &str = "https://github.com/vladkens/wavo-app";
const COFFEE: &str = "https://buymeacoffee.com/vladkens";
const CREDITS: &str = "credits";
/// The last of [ACKS], the one name to translate.
const THE_MODELS: Localized = t!("The models");

/// `(name, what, url)`.
const ACKS: [(&str, Localized, &str); 6] = [
  ("wavo", t!("Speech recognition on this machine"), "https://github.com/vladkens/wavo"),
  ("nimbo", t!("The UI toolkit Wavo is drawn with"), "https://github.com/vladkens/nimbo"),
  ("Handy", t!("The app that inspired Wavo"), "https://github.com/cjpais/Handy"),
  (
    "transcribe.cpp",
    t!("The models’ GGUF conversions"),
    "https://github.com/handy-computer/transcribe.cpp",
  ),
  (
    "ggml",
    t!("The tensor library and model format, by Georgi Gerganov and others"),
    "https://github.com/ggml-org/ggml",
  ),
  (
    THE_MODELS.key(),
    t!("OpenAI Whisper, NVIDIA Parakeet, Sber GigaAM, Useful Sensors Moonshine"),
    "https://huggingface.co/handy-computer",
  ),
];

// What Automatic does here ([audio::automatic]): macOS tells the built-in microphone from a
// headset on its jack, and the lid; Windows tells USB and Bluetooth, and counts its board's sound
// (HDAUDIO), the jack too, as built-in; Linux (ALSA) tells no transport and lists no default.
const MIC_HELP: Localized = match () {
  _ if cfg!(target_os = "macos") => {
    t!(
      "Automatic takes a USB microphone first, then the built-in one while the lid is open, then a \
     wired one, and a Bluetooth headset only when there is no other: it records at call quality \
     and loses the first words. System Default uses whatever the system picks."
    )
  }
  _ if cfg!(windows) => {
    t!(
      "Automatic takes a USB microphone first, then the computer’s own or a wired one, and a \
     Bluetooth headset only when there is no other: it records at call quality and loses the \
     first words. System Default uses whatever the system picks."
    )
  }
  _ => {
    t!(
      "Automatic and System Default both use the system’s input. Linux doesn’t tell Wavo how a \
     microphone is attached, so neither skips a Bluetooth headset."
    )
  }
};
// The menu's slow start warning ([mic_start]) in the Microphone row: what happens, what to do.
const SLOW_MIC: Localized = t!(
  "The microphone takes longer and longer to start, so the first words get \
  lost. Unplug it and plug it back in."
);
// Where the person turns launch at login back on, which the system turned off.
const LOGIN_APPROVAL: Localized = if cfg!(windows) {
  t!("Turn Wavo on in Task Manager › Startup apps.")
} else {
  t!("Allow Wavo in System Settings › General › Login Items.")
};
const AUTO_HELP: Localized = t!(
  "The model tells the language of each dictation by itself. Short \
  phrases, an accent or two languages mixed can mislead it: choose the language you speak, or \
  Keyboard layout to follow the layout you type with."
);
const KEYBOARD_HELP: Localized = t!(
  "Each dictation is in the language of the keyboard layout in use when \
  it ends, with the model chosen for that language below. Switch the layout while you speak and \
  the whole dictation follows it."
);
const MODEL_KEYBOARD_HELP: Localized = t!(
  "With Keyboard layout, each language under Language goes to \
  the model chosen there. This one takes a language set to it, one no model knows, and a layout \
  of any other language."
);
/// How far a keyboard language sits in from the Language row's name.
const KEYBOARD_INDENT: f32 = 16.0;
const FN_NOTE: Localized = t!("In Keyboard Settings, set “Press 🌐 key to” to “Do Nothing”.");
const SECURE_INPUT_NOTE: Localized = t!(
  "Secure Input is on (a password field, or a terminal’s Secure \
  Keyboard Entry): the shortcut works through a backup path, and Esc may not cancel."
);
const LONE_KEY_NOTE: Localized = t!(
  "A single key needs Accessibility, which only an administrator can \
  allow on this Mac. Use a combination like ⌥Space."
);
// The call rule ([crate::call_detect]): what starts a recording, and what stops it.
const RECORD_CALLS_HELP: Localized = t!(
  "A call is an app other than Wavo that uses the microphone and plays sound for 5 s: Wavo then \
  presses Record Meeting, unless a meeting already records. A recording you stop during a call \
  starts again only with the next call."
);
pub(super) const STOP_WITH_CALL_HELP: Localized = t!(
  "Once the call’s app hasn’t used the microphone for 20 s, Wavo presses Stop Recording, also when \
  you started the recording yourself. Some apps let the microphone go while you’re muted: a mute \
  of 20 s ends the call too."
);
pub(super) const NO_UPDATES: Localized = t!("This copy of Wavo doesn’t update itself.");

fn retentions() -> [Tag<'static, Retention>; 4] {
  [
    // Translators: how long to keep the dictations.
    Tag::new(Retention::Unlimited, t!("Forever").as_str()),
    Tag::new(Retention::Days30, t!("30 days").as_str()),
    Tag::new(Retention::Days7, t!("7 days").as_str()),
    Tag::new(Retention::UntilQuit, t!("Until Wavo quits").as_str()),
  ]
}

/// A choice of the old settings, kept while it is the stored one.
fn legacy(r: Retention) -> Option<Tag<'static, Retention>> {
  let label = match r {
    Retention::Count(100) => t!("The last 100 dictations"),
    Retention::Count(1000) => t!("The last 1,000 dictations"),
    Retention::Count(_) => t!("The last 10,000 dictations"),
    Retention::Days3 => t!("3 days"),
    Retention::Weeks2 => t!("2 weeks"),
    Retention::Months3 => t!("3 months"),
    _ => return None,
  };
  Some(Tag::new(r, label.as_str()))
}

/// What keeps the shortcut from working ([Wavo::shortcut_mark]) in `s`, after its icon: an ⓘ, or a
/// warning's triangle in its colour.
pub(super) fn shortcut_note(ui: &mut Ui, mark: Mark, s: TextStyle) {
  let t = ui.theme();
  let (icon, ink, note) = match mark {
    Mark::None => return,
    Mark::Info(note) => (Icon::INFO.stroke(1.6), t.secondary(), note),
    Mark::Warning(note) => (Icon::WARNING, t.warning(), note),
  };
  ui.row(Style::new().w(grow()).gap(6.0).align(Align::Start, Align::Start), |ui| {
    ui.icon(icon, 14.0, ink);
    ui.id("shortcut-note").text(note, s);
  });
}

/// The languages of keyboard `layouts` ([super::Shell::keyboard_layouts]), each once by its name,
/// with the names of its layouts: `(ru, Russian – PC)`.
fn keyboard_languages(layouts: &[(String, String)]) -> Vec<(String, String)> {
  let mut by: BTreeMap<String, (String, Vec<&str>)> = BTreeMap::new();
  for (lang, layout) in layouts {
    let entry = by.entry(language_name(lang)).or_insert_with(|| (lang.clone(), Vec::new()));
    if !entry.1.contains(&layout.as_str()) {
      entry.1.push(layout);
    }
  }

  by.into_values().map(|(lang, names)| (lang, names.join(", "))).collect()
}

impl Wavo {
  /// The seven settings in four plates, the version and the links at the page's foot.
  pub(super) fn general(&mut self, ui: &mut Ui) {
    let fs = FormStyle::plates(&ui.theme());
    let page = Style::new().grow().pads([6.0, PAGE_X, 18.0, PAGE_X]).gap(20.0);
    ui.id(("page", Tab::General as u8)).form_scroll(&fs, Style::new().grow(), |ui| {
      ui.col(page, |ui| {
        ui.form_section(&fs, "", |ui| {
          self.microphone_row(ui, &fs);
          self.language_row(ui, &fs);
          self.model_row(ui, &fs);
        });

        // How the key records, as Advanced › Activation has it.
        let how = match self.settings.activation {
          Activation::HoldOrToggle => t!("Hold to talk, or tap once to start and again to stop."),
          Activation::PushToTalk => t!("Hold to talk."),
          Activation::Toggle => t!("Tap once to start and again to stop."),
        };
        ui.form_section(&fs, Section::new("").footer(how), |ui| self.shortcut_row(ui, &fs));
        if cfg!(target_os = "macos") {
          ui.form_section(&fs, "", |ui| {
            // The call's end stops it as Advanced › Stop recording when the call ends says.
            let (help, caption) = match self.settings.meetings_stop_with_call {
              true => (
                format!("{RECORD_CALLS_HELP}\n\n{STOP_WITH_CALL_HELP}"),
                t!("Starts with a call in any app and stops when the call ends."),
              ),
              false => (RECORD_CALLS_HELP.to_string(), t!("Starts with a call in any app.")),
            };
            let id = Some(Id::of("record-calls-row").key("info"));
            let name = marked(t!("Record calls automatically"), Mark::Info(&help), id);
            let row = FormRow::new(name).caption(caption);
            ui.form_row(&fs, row, |ui| {
              let mut on = self.settings.meetings_record_calls;
              if ui.id("record-calls").toggle(&mut on, ()).changed {
                self.edit(move |s| s.meetings_record_calls = on);
              }
            });
          });
        }

        ui.form_section(&fs, "", |ui| {
          self.login(ui, &fs);
          self.keep_row(ui, &fs);
        });
        ui.spacer();
        self.about(ui);
      });
    });
  }

  fn microphone_row(&mut self, ui: &mut Ui, fs: &FormStyle) {
    let (devices, saved) = (&self.devices, &self.settings.microphone);
    let (mics, at) = microphones(devices, saved, self.lid_closed);
    let labels: Vec<String> = mics.iter().map(|m| m.0.clone()).collect();
    // One unplugged or only Bluetooth first: what records matters more than how fast it starts.
    let slow = self.status.warnings.iter().any(|w| w == mic_start::SLOW.as_str());
    let warning =
      mic_warning(devices, saved, self.lid_closed).or_else(|| slow.then(|| SLOW_MIC.to_string()));
    let mark = match &warning {
      Some(warning) => Mark::Warning(warning),
      None => Mark::Info(MIC_HELP.as_str()),
    };
    let row = FormRow::new(marked(t!("Microphone"), mark, Some(Id::of("mic-row").key("info"))));
    let mut picked = None;
    ui.id("mic-row").form_row(fs, row, |ui| {
      ui.col(Style::new().max_w(320.0), |ui| picked = pick(ui, "mic", &labels, at, &[1]));
    });
    if let Some(i) = picked {
      let choice = mics[i].1.clone();
      self.edit(move |s| s.microphone = choice.clone());
    }
  }

  /// Auto-detect, Keyboard layout where the system tells it, then the languages of the model in
  /// use; the one set, when the model isn't meant for it.
  fn languages(&self) -> (Vec<(String, String)>, usize) {
    let codes = self.active().map_or(&[][..], |f| f.0.langs);
    let mut langs: Vec<(String, String)> =
      codes.iter().map(|c| (language_name(c), (*c).to_owned())).collect();
    langs.sort();
    langs.insert(0, (t!("Auto-detect").to_string(), "auto".to_owned()));
    let keyboard = self.settings.follows_keyboard();
    if keyboard || !self.layouts.is_empty() {
      langs.insert(1, (t!("Keyboard layout").to_string(), KEYBOARD.to_owned()));
    }

    if keyboard {
      return (langs, 1);
    }

    let Some(current) = self.settings.engine_language() else { return (langs, 0) };

    if let Some(i) = langs.iter().position(|(_, c)| c.eq_ignore_ascii_case(&current)) {
      return (langs, i);
    }

    let lang = language_name(&current);
    langs.push((t!("{lang} (not one the model is meant for)", lang), current));
    let at = langs.len() - 1;
    (langs, at)
  }

  /// The language; with Keyboard layout, its languages under it, each with its layouts' names
  /// and its model.
  fn language_row(&mut self, ui: &mut Ui, fs: &FormStyle) {
    let (langs, at) = self.languages();
    let labels: Vec<String> = langs.iter().map(|l| l.0.clone()).collect();
    let head = langs.iter().position(|l| l.1 == KEYBOARD).unwrap_or(0);
    let keyboard = self.settings.follows_keyboard();
    let auto = self.auto_help();
    let mark = match () {
      _ if keyboard => Mark::Info(KEYBOARD_HELP.as_str()),
      _ if self.settings.engine_language().is_none() => Mark::Info(&auto),
      _ => Mark::None,
    };
    let label = marked(t!("Language"), mark, Some(Id::of("lang-row").key("info")));
    let rows = if keyboard { keyboard_languages(&self.layouts) } else { Vec::new() };
    let choices: Vec<_> = rows.iter().map(|(lang, _)| self.keyboard_choices(lang)).collect();
    let mut row = FormRow::new(label);
    let mut chosen = None;
    if !rows.is_empty() {
      let (label_style, chosen, rows, choices) = (fs.label(), &mut chosen, &rows, &choices);
      row = row.footer(move |ui: &mut Ui, s: TextStyle| {
        let list = Style::new().w(grow()).gap(4.0).pads([2.0, 0.0, 0.0, KEYBOARD_INDENT]);
        ui.col(list, |ui| {
          for (i, ((lang, layouts), (labels, _, at))) in rows.iter().zip(choices).enumerate() {
            let line = Style::new().w(grow()).gap(6.0).align(Align::Start, Align::Center);
            ui.row(line, |ui| {
              ui.text(language_name(lang), label_style.line_limit(1));
              // The label's size, dimmed: one baseline with the name.
              ui.text(layouts.as_str(), label_style.color(s.get_color()).line_limit(1));
              ui.el(Style::new().w(grow()));
              let id = format!("keyboard-{lang}");
              if let Some(p) = pick(ui, &id, labels, *at, &[0, labels.len() - 2]) {
                *chosen = Some((i, p));
              }
            });
          }
        });
      });
    }

    let mut picked = None;
    ui.form_row(fs, row, |ui| picked = pick(ui, "lang", &labels, at, &[head]));
    if let Some(i) = picked {
      let code = langs[i].1.clone();
      // Keyboard layout starts a language not seen before on its best model downloaded; one the
      // person set, the default too, keeps it.
      let mut rows = self.settings.keyboard_models.clone();
      if code == KEYBOARD {
        for (lang, _) in keyboard_languages(&self.layouts) {
          if let Some(m) = self.models_for(&lang).first().filter(|_| !rows.contains_key(&lang)) {
            rows.insert(lang, Some(m.name.to_owned()));
          }
        }
      }

      self.edit(move |s| (s.language, s.keyboard_models) = (code.clone(), rows.clone()));
    }

    let Some((i, p)) = chosen else { return };
    let ((lang, _), (labels, models, _)) = (&rows[i], &choices[i]);
    let lang = lang.clone();
    if p == 0 {
      info!("settings: {lang} goes to the default model");
      self.edit(move |s| _ = s.keyboard_models.insert(lang.clone(), None));
    } else if p + 1 == labels.len() {
      self.models.show(&lang);
      self.tab = Some(Tab::Models);
    } else if let Some(&model) = models.get(p - 1) {
      info!("settings: {lang} goes to {model}");
      self.edit(move |s| _ = s.keyboard_models.insert(lang.clone(), Some(model.to_owned())));
    }
  }

  /// A keyboard language's choices: the default model (none of the language's own), the
  /// downloaded models that know `lang`, best first, the one chosen when it is not on disk, and
  /// Download More…; the models' names, and the choice in use.
  pub(super) fn keyboard_choices(&self, lang: &str) -> (Vec<String>, Vec<&'static str>, usize) {
    let models = self.models_for(lang);
    let default = match (self.active(), &self.pick.other) {
      (_, Some((name, _))) => shown(name),
      (Some(f), None) => pretty(f.0),
      // Translators: no model, as the default model of a keyboard language.
      (None, None) => t!("none").to_string(),
    };
    // Translators: a model in a list of models.
    let mut labels = vec![t!("{default} (default)", default)];
    labels.extend(models.iter().map(|m| pretty(m)));
    let at = match self.settings.keyboard_models.get(lang).and_then(Option::as_ref) {
      None => 0,
      Some(c) => {
        let name = hub::lookup(c).ok().map(|m| m.name);
        match models.iter().position(|m| name == Some(m.name)) {
          Some(i) => i + 1,
          None => {
            labels.push(t!("{name} (not on disk)", name = shown(&label(c))));
            labels.len() - 1
          }
        }
      }
    };

    labels.push(t!("Download More…").to_string());
    (labels, models.iter().map(|m| m.name).collect(), at)
  }

  /// What Auto-detect does with the model in use: one of one language always takes its own.
  fn auto_help(&self) -> String {
    match self.active().map(|f| f.0) {
      Some(m) if let [code] = m.langs => {
        let lang = language_name(code);
        t!("{model} knows {lang} only, so every dictation is in {lang}.", model = pretty(m), lang)
      }
      _ => AUTO_HELP.to_string(),
    }
  }

  /// The downloaded models that know `lang`, the recommended one first, then by fewest errors.
  fn models_for(&self, lang: &str) -> Vec<&'static ModelInfo> {
    let best = recommended(lang).map(|m| m.name);
    let mut models: Vec<&'static ModelInfo> =
      self.found.iter().map(|f| f.0).filter(|m| m.langs.contains(&lang)).collect();
    models.sort_by_key(|m| rank(lang, best, m));
    models
  }

  /// The downloaded models, the chosen one when it is none of them, then Download More…, which
  /// opens Models; with none, a button to it.
  fn model_row(&mut self, ui: &mut Ui, fs: &FormStyle) {
    let mut labels: Vec<String> = self.found.iter().map(|f| pretty(f.0)).collect();
    let mut at = self.pick.active.unwrap_or_default();
    let other = match &self.pick.other {
      Some((name, true)) => Some(shown(name)),
      // Translators: a model in a list of models.
      Some((name, false)) => Some(t!("{name} (not on disk)", name = shown(name))),
      None => None,
    };
    if let Some(other) = other {
      labels.push(other);
      at = labels.len() - 1;
    }

    labels.push(t!("Download More…").to_string());
    let note = self.model_note();
    let keyboard = self.settings.follows_keyboard();
    let mark = match note.as_deref() {
      Some(note) => Mark::Warning(note),
      None if keyboard => Mark::Info(MODEL_KEYBOARD_HELP.as_str()),
      None => Mark::None,
    };
    let name = if keyboard { t!("Default model") } else { t!("Model") };
    let row = FormRow::new(marked(name, mark, Some(Id::of("model-row").key("info"))));
    let none = self.found.is_empty() && self.pick.other.is_none();
    let mut picked = None;
    ui.form_row(fs, row, |ui| {
      if !none {
        picked = pick(ui, "model", &labels, at, &[labels.len() - 2]);
      } else if ui.id("download-model").button(t!("Download a Model…")).clicked {
        picked = Some(labels.len() - 1);
      }
    });
    match picked {
      Some(i) if i + 1 == labels.len() => self.tab = Some(Tab::Models),
      Some(i) if i < self.found.len() => self.use_model(self.found[i].0.name),
      _ => {}
    }
  }

  pub(super) fn use_model(&mut self, name: &'static str) {
    info!("settings: use model {name}");
    self.edit(move |s| s.model = Some(name.to_owned()));
  }

  /// The shortcut, and under it what keeps it from working.
  fn shortcut_row(&mut self, ui: &mut Ui, fs: &FormStyle) {
    let mark = self.shortcut_mark();
    let mut row = FormRow::new(t!("Dictation shortcut"));
    if !matches!(mark, Mark::None) {
      row = row.footer(move |ui: &mut Ui, s: TextStyle| shortcut_note(ui, mark, s));
    }

    ui.form_row(fs, row, |ui| self.shortcut(ui));
  }

  /// What keeps the shortcut from working, or works against it: a single key no administrator
  /// can allow, Secure Input, macOS's own use of 🌐. Here and in Setup's Try it.
  pub(super) fn shortcut_mark(&self) -> Mark<'static> {
    let note = match (self.access.secure_input, self.settings.hotkey == "fn") {
      (true, _) => Some(SECURE_INPUT_NOTE.as_str()),
      (false, true) => Some(FN_NOTE.as_str()),
      (false, false) => None,
    };
    // A modifier alone needs the event tap, and so Accessibility.
    let lone = matches!(Hotkey::parse(&self.settings.hotkey), Ok(Hotkey::Modifier(_)));
    match note {
      _ if lone && self.access.needs_admin => Mark::Warning(LONE_KEY_NOTE.as_str()),
      Some(note) => Mark::Info(note),
      None => Mark::None,
    }
  }

  pub(super) fn shortcut(&mut self, ui: &mut Ui) {
    let mut hotkey = Hotkey::parse(&self.settings.hotkey).ok();
    // Where hotkeys are chords only (Linux), a modifier key alone would leave no hotkey at all.
    let alone = |h: &Hotkey| !nimbo::hotkey::modifier_alone() && matches!(h, Hotkey::Modifier(_));
    let changed = ui.id("hotkey").hotkey_recorder(&mut hotkey).changed;
    if changed && let Some(hotkey) = hotkey.filter(|h| !alone(h)) {
      let hotkey = hotkey.to_string();
      info!("settings: hotkey {hotkey}");
      self.edit(move |s| s.hotkey = hotkey.clone());
    }

    let default = Settings::default().hotkey;
    let off = Hotkey::parse(&self.settings.hotkey).ok() == Hotkey::parse(&default).ok();
    if off {
      return;
    }

    let ui = ui.help(t!("Back to the default shortcut").as_str());
    if ui.id("reset").icon_button(Icon::RESET).clicked {
      self.edit(move |s| s.hotkey = default.clone());
    }
  }

  /// The switch shows the change at once and stays disabled until the system answers
  /// ([Wavo::autostart_set]).
  fn login(&mut self, ui: &mut Ui, fs: &FormStyle) {
    let login = &self.login;
    let note = match (&login.error, &login.state) {
      (Some(e), _) => Some(e.clone()),
      (None, Ok(Autostart::RequiresApproval)) if login.busy.is_none() => {
        Some(LOGIN_APPROVAL.to_string())
      }
      (None, Err(why)) if !why.is_empty() => Some(why.clone()),
      _ => None,
    };
    let state = login.state.as_ref().map_or(self.settings.autostart, |s| s.wanted());
    let mut on = login.busy.unwrap_or(state);
    let off = login.state.is_err() || login.busy.is_some();
    let mark = note.as_deref().map_or(Mark::None, Mark::Info);
    ui.disabled(off).form_row(fs, FormRow::new(marked(t!("Open at login"), mark, None)), |ui| {
      if ui.id("login").toggle(&mut on, ()).changed {
        self.login.busy = Some(on);
        self.login.error = None;
        self.shell.set_autostart(on);
      }
    });
  }

  /// How long the dictations stay, and the folder their recordings and the meetings are in, shown
  /// in the file manager.
  fn keep_row(&mut self, ui: &mut Ui, fs: &FormStyle) {
    let mut cur = self.settings.history_retention;
    let mut items = retentions().to_vec();
    items.extend(legacy(cur));
    // The recordings' folder selected, the meetings' beside it; the data folder before either.
    let dirs = [self.home.join(RECORDINGS_DIR), self.home.join(meeting::FOLDER)];
    let dir = dirs.into_iter().find(|d| d.is_dir()).unwrap_or_else(|| self.home.clone());
    let mut reveal = false;
    // The link on a line of its own, the row's, as System Settings' links under a description.
    let caption = |ui: &mut Ui, s: TextStyle| {
      ui.col(Style::new().w(grow()).gap(2.0).align(Align::Start, Align::Start), |ui| {
        ui.text(t!("Meetings stay until you delete them."), s);
        let show = t!("Show Recordings in {app}", app = open::file_manager());
        let ui = ui.help(&paths::display(&dir));
        reveal = ui.id("reveal-data").link(show.as_str()).clicked;
      });
    };
    let row = FormRow::new(t!("Keep dictations")).caption(caption);
    ui.form_row(fs, row, |ui| {
      if ui.id("retention").picker(&mut cur, &items).changed {
        info!("settings: keep dictations {cur:?}");
        self.edit(move |s| s.history_retention = cur);
      }
    });
    if reveal {
      self.shell.reveal(&dir);
    }
  }

  /// `Wavo 0.5.0`, under it what the updater does, and the links.
  fn about(&mut self, ui: &mut Ui) {
    let t = ui.theme();
    let small = TextStyle::new(t.font().size(12.0), t.secondary()).line_limit(1);
    let line = format!("{} {}", crate::INFO.name(), crate::VERSION);
    let update = self.shell.update_state();
    // Check for Updates opens the update's window, as the menu's item did: in every state but
    // a check running, where the state has no step of its own.
    let check = Some(t!("Check for Updates"));
    let (said, act) = match &update {
      None => (Some(NO_UPDATES.to_string()), None),
      Some(Update::Idle | Update::Relaunched(_)) => (None, check),
      Some(Update::Checking) => (Some(t!("Checking…").to_string()), None),
      Some(Update::UpToDate) => (Some(t!("Up to date").to_string()), check),
      Some(Update::Available(r)) => {
        let version = updater::shown(&r.version);
        (Some(t!("{version} is available", version)), Some(t!("Update…")))
      }
      Some(Update::Downloading(r, p)) => {
        let version = updater::shown(&r.version);
        (Some(t!("Downloading {version}… {percent}%", version, percent = p)), check)
      }
      Some(Update::Restarting(_)) => (Some(t!("Restarts to update").to_string()), check),
      Some(Update::Failed(..)) => (Some(t!("Update failed").to_string()), Some(t!("Retry"))),
    };
    let foot = Style::new().w(grow()).pads([0.0, 2.0, 4.0, 2.0]).gap(14.0);
    ui.row(foot.align(Align::Start, Align::Center), |ui| {
      ui.col(Style::new().w(grow()).gap(2.0), |ui| {
        ui.text(line, small);
        ui.row(Style::new().w(grow()).gap(8.0).align(Align::Start, Align::Center), |ui| {
          if let Some(said) = said {
            ui.id("update-state").text(said, small);
          }

          if let Some(act) = act
            && ui.id("updates").link(act.as_str()).clicked
          {
            self.shell.check_updates();
          }
        });
      });
      if ui.id(("link", "source")).link("GitHub").clicked {
        self.shell.open_url(SOURCE);
      }

      if ui.id(("link", "coffee")).link(t!("Buy Me a Coffee").as_str()).clicked {
        self.shell.open_url(COFFEE);
      }

      let r = ui.id(CREDITS).link(t!("Credits").as_str());
      if r.clicked {
        self.credits = !self.credits;
      }

      self.credits(ui, r.id);
    });
  }

  /// What Wavo is made with, each a link, in a popover over Credits.
  fn credits(&mut self, ui: &mut Ui, anchor: Id) {
    let mut shown = self.credits;
    let t = ui.theme();
    let mut open = None;
    ui.popover(anchor, &mut shown, |ui| {
      ui.col(Style::new().w(nimbo::px(300.0)).gap(10.0), |ui| {
        ui.text(t!("Acknowledgements"), TextStyle::new(t.bold(), t.text()));
        for (name, what, url) in ACKS {
          let label = if name == THE_MODELS.key() { THE_MODELS.as_str() } else { name };
          ui.col(Style::new().w(grow()).gap(1.0), |ui| {
            if ui.id(("link", name)).link(label).clicked {
              open = Some(url);
            }

            ui.text(what, TextStyle::new(t.font().size(11.5), t.secondary()));
          });
        }
      });
    });
    self.credits = shown;
    if let Some(url) = open {
      self.shell.open_url(url);
    }
  }
}

// MARK: Microphones

/// Automatic with the device it picks, the system default, the `devices`, and the `saved` one when
/// it is not connected; the index of the current one. Here and in the menu.
pub fn microphones(
  devices: &[audio::Device],
  saved: &Microphone,
  lid_closed: bool,
) -> (Vec<(String, Microphone)>, usize) {
  let default = devices.iter().find(|d| d.default);
  let automatic = match (audio::automatic(devices, lid_closed), default) {
    (Auto::Device(i), _) => t!("Automatic ({device})", device = devices[i].name),
    // Only virtual ones, or a closed lid's with a virtual default: the system's.
    (Auto::System, Some(d)) => t!("Automatic ({device})", device = d.name),
    (Auto::System, None) => t!("Automatic").to_string(),
    (Auto::Nothing, _) => t!("Automatic (none: the lid is closed)").to_string(),
  };
  let default = match default {
    Some(d) => t!("System Default ({device})", device = d.name),
    None => t!("System Default").to_string(),
  };
  let mut items = vec![(automatic, Microphone::Automatic), (default, Microphone::System)];
  for d in devices {
    let choice = Choice { id: d.id.clone(), name: d.name.clone() };
    items.push((d.name.clone(), Microphone::Device(choice)));
  }

  let saved = match saved {
    Microphone::Automatic => return (items, 0),
    Microphone::System => return (items, 1),
    Microphone::Device(choice) => choice,
  };
  if let Some(i) = audio::position(devices, saved) {
    return (items, i + 2);
  }

  let name = t!("{device} (not connected)", device = saved.name);
  items.push((name, Microphone::Device(saved.clone())));
  let at = items.len() - 1;
  (items, at)
}

/// While the `saved` microphone isn't connected: its name, and what records in its place, the
/// system's input ([audio::in_use]), [Auto::Nothing] when there is no input. Here and in the menu.
pub fn not_connected<'a>(
  devices: &[audio::Device],
  saved: &'a Microphone,
  lid_closed: bool,
) -> Option<(&'a str, Auto)> {
  let Microphone::Device(choice) = saved else { return None };
  let missing = audio::position(devices, choice).is_none();
  missing.then(|| (choice.name.as_str(), audio::in_use(devices, saved, lid_closed)))
}

/// A listed microphone's name, the built-in one's under a closed lid saying so, as Automatic's
/// does: it hears nothing.
pub fn mic_name(device: &audio::Device, lid_closed: bool) -> String {
  match lid_closed && device.transport == Transport::BuiltIn {
    true => t!("{device} (the lid is closed)", device = device.name),
    false => device.name.clone(),
  }
}

/// The Microphone row's warning: the one chosen isn't connected, and what records instead; or
/// Automatic has only a Bluetooth one.
fn mic_warning(devices: &[audio::Device], saved: &Microphone, lid_closed: bool) -> Option<String> {
  let Some((name, instead)) = not_connected(devices, saved, lid_closed) else {
    return bluetooth_only(devices, saved, lid_closed).map(str::to_owned);
  };

  Some(match instead {
    Auto::Device(i) => {
      let other = mic_name(&devices[i], lid_closed);
      t!("{name} isn’t connected: Wavo records with {other}", name, other)
    }
    Auto::System => t!("{name} isn’t connected: Wavo records with the system’s input", name),
    Auto::Nothing => t!("{name} isn’t connected, and there is no other microphone", name),
  })
}

/// Under Automatic when the device it picks is a Bluetooth one: there is no other.
pub fn bluetooth_only(
  devices: &[audio::Device],
  saved: &Microphone,
  lid_closed: bool,
) -> Option<&'static str> {
  let auto = (*saved == Microphone::Automatic).then(|| audio::automatic(devices, lid_closed))?;
  match auto {
    Auto::Device(i) if devices[i].transport == Transport::Bluetooth => {
      Some(t!("Only a Bluetooth mic: the sound is worse").as_str())
    }
    _ => None,
  }
}
