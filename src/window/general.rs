// Copyright (c) vladkens | MIT License | https://github.com/vladkens/wavo-app

//! Settings › General: the seven settings, by what they are for (what records and in which
//! language, the key, calls, the system), and the version and the links under them; the rest are
//! under Advanced.

use std::cell::Cell;
use std::collections::BTreeMap;

use nimbo::autostart::State as Autostart;
use nimbo::{
  Align, BorderedProminentButtonStyle, ButtonConfiguration, ButtonStyle, ControlSize, Dim, FormRow,
  FormStyle, Hotkey, Icon, Id, Localized, Png, Section, Style, Tag, TextStyle, Tone, Ui, grow, px,
  t,
};
use tracing::info;
use wavo::hub::ModelInfo;

use super::models::{names, pretty, rank, recommended, shown};
use super::{Mark, PAGE_X, Tab, Wavo, marked, pick};
use crate::audio::{self, Auto, Choice, Microphone, Transport};
use crate::history::Retention;
use crate::mic_start;
use crate::session::label;
use crate::settings::{Activation, KEYBOARD, OnCall, Settings, language_name};
use crate::updater::{self, Act, State as Update};

const SOURCE: &str = "https://github.com/vladkens/wavo-app";
const COFFEE: &str = "https://buymeacoffee.com/vladkens";

// What Automatic does here ([audio::automatic]): macOS tells the built-in microphone from a
// headset on its jack, and the lid; Windows tells USB and Bluetooth, and counts its board's sound
// (HDAUDIO), the jack too, as built-in; Linux (ALSA) tells no transport and lists no default.
const MIC_HELP: Localized = match () {
  _ if cfg!(target_os = "macos") => {
    t!(
      "Automatic takes a USB microphone first, then the built-in one while the lid is open, then a \
      wired one.\n\nIt takes a Bluetooth headset only when there is no other: it records at call \
      quality and loses the first words.\n\nSystem Default uses whatever the system picks."
    )
  }
  _ if cfg!(windows) => {
    t!(
      "Automatic takes a USB microphone first, then the computer’s own or a wired one.\n\nIt \
      takes a Bluetooth headset only when there is no other: it records at call quality and loses \
      the first words.\n\nSystem Default uses whatever the system picks."
    )
  }
  _ => {
    t!(
      "Automatic and System Default both use the system’s input.\n\nLinux doesn’t tell Wavo how a \
      microphone is attached, so neither skips a Bluetooth headset."
    )
  }
};
// The menu's slow start warning ([mic_start]) in the Microphone row: what happens, what to do.
const SLOW_MIC: Localized = t!(
  "The microphone takes longer and longer to start, so the first words get lost.\n\nUnplug it \
  and plug it back in."
);
// Where the person turns launch at login back on, which the system turned off.
const LOGIN_APPROVAL: Localized = if cfg!(windows) {
  t!("Turn Wavo on in Task Manager › Startup apps.")
} else {
  t!("Allow Wavo in System Settings › General › Login Items.")
};
const AUTO_HELP: Localized = t!(
  "The model tells the language of each dictation by itself.\n\nShort phrases, an accent or two \
  languages mixed can mislead it.\n\nThen choose the language you speak, or Keyboard layout to \
  follow the layout you type with."
);
const KEYBOARD_HELP: Localized = t!(
  "Each dictation is in the language of the keyboard layout in use when it ends.\n\nIt goes to \
  the model chosen for that language below.\n\nSwitch the layout while you speak, and the whole \
  dictation follows it."
);
const MODEL_KEYBOARD_HELP: Localized = t!(
  "With Keyboard layout, each language under Language goes to the model chosen there.\n\nThis \
  one takes the rest: a language set to it, one no model knows, and the layouts of any other \
  language."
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
  "A call is an app other than Wavo that uses the microphone and plays sound for 5 s.\n\nWavo \
  then asks whether to record it, or records it at once with Always, unless a meeting already \
  records. Never for an app in the question leaves its calls alone.\n\nA recording you stop \
  during a call starts again only with the next call."
);
const STOP_WITH_CALL_HELP: Localized = t!(
  "Once the call’s app has neither used the microphone nor played sound for 20 s, the recording \
  stops 15 s later, also when you started it yourself: Keep Recording keeps it going.\n\nA mute \
  doesn’t end the call, as its app still plays sound. Other sound from it, like a video in the \
  same browser, keeps the call going too."
);
// Under the call rule where calls aren't told ([Wavo::calls]): Windows, Linux.
const NOT_HERE: Localized =
  t!("Wavo doesn’t detect calls on this system yet. Pull requests are welcome.");

fn calls() -> [Tag<'static, OnCall>; 3] {
  [
    // Translators: whether to record a call when it starts.
    Tag::new(OnCall::Ask, t!("Ask each time").as_str()),
    Tag::new(OnCall::Always, t!("Always").as_str()),
    Tag::new(OnCall::Never, t!("Never").as_str()),
  ]
}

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
        self.update_plate(ui);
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
        ui.form_section(&fs, "", |ui| self.record_calls_row(ui, &fs));

        ui.form_section(&fs, "", |ui| {
          self.login(ui, &fs);
          self.keep_row(ui, &fs);
        });
        ui.spacer();
        self.foot(ui);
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
      Some(c) => match models.iter().position(|m| names(c, m)) {
        Some(i) => i + 1,
        None => {
          labels.push(t!("{name} (not on disk)", name = shown(&label(c))));
          labels.len() - 1
        }
      },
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
  /// can allow, Secure Input, macOS's own use of 🌐. Here and in Permissions' Try it.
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

  /// Record calls, a beta: where calls are told ([Wavo::calls], macOS), its choice; elsewhere the
  /// row shows disabled, with its stored value, and says it isn't built there yet. The apps never
  /// asked about follow, with Ask Again.
  fn record_calls_row(&mut self, ui: &mut Ui, fs: &FormStyle) {
    let here = self.calls;
    let mut help = format!("{RECORD_CALLS_HELP}\n\n{STOP_WITH_CALL_HELP}");
    if !here {
      help = format!("{help}\n\n{NOT_HERE}");
    }

    let mut cur = self.settings.meetings_calls;
    let caption = match (here, cur) {
      (false, _) => Some(t!("Only on macOS for now.")),
      (true, OnCall::Ask) => {
        Some(t!("Asks when a call starts in any app, and stops when it ends."))
      }
      (true, OnCall::Always) => {
        Some(t!("Starts with a call in any app and stops when the call ends."))
      }
      (true, OnCall::Never) => None,
    };
    let name = move |ui: &mut Ui, s: TextStyle| {
      ui.text(t!("Record calls"), s);
      // Translators: a tag after a setting's name: it works, but is still being finished.
      ui.control_size(ControlSize::Small).id("beta").badge(t!("Beta"), Tone::Neutral);
      _ = ui.help(&help).with_id(Id::of("record-calls-row").key("info"));
      ui.info_button();
    };
    let row = FormRow::new(name);
    let row = match caption {
      Some(caption) => row.caption(caption),
      None => row,
    };
    ui.form_row(fs, row, |ui| {
      if ui.disabled(!here).id("record-calls").picker(&mut cur, &calls()).changed {
        info!("settings: record calls {cur:?}");
        self.edit(move |s| s.meetings_calls = cur);
      }
    });

    #[cfg(any(target_os = "macos", test))]
    if !self.settings.meetings_ignored_apps.is_empty() {
      let names: Vec<String> =
        self.settings.meetings_ignored_apps.iter().map(|a| crate::call_detect::name(a)).collect();
      let names = names.join(", ");
      let row = FormRow::new(t!("Never asked about")).caption(names.as_str());
      ui.form_row(fs, row, |ui| {
        if ui.id("ask-again").button(t!("Ask Again").as_str()).clicked {
          info!("settings: calls of every app asked about again");
          self.edit(|s| s.meetings_ignored_apps.clear());
        }
      });
    }
  }

  /// How long the dictations stay; its ⓘ says the meetings stay until deleted.
  fn keep_row(&mut self, ui: &mut Ui, fs: &FormStyle) {
    let mut cur = self.settings.history_retention;
    let mut items = retentions().to_vec();
    items.extend(legacy(cur));
    let help = t!("Meetings stay until you delete them.");
    let row = FormRow::new(marked(t!("Keep dictations"), Mark::Info(help.as_str()), None));
    ui.form_row(fs, row, |ui| {
      if ui.id("retention").picker(&mut cur, &items).changed {
        info!("settings: keep dictations {cur:?}");
        self.edit(move |s| s.history_retention = cur);
      }
    });
  }

  /// An update to act on, above the settings as System Settings' Software Update row: the app's
  /// icon, what goes on, and its one step, Update or Try Again; the download's progress, the
  /// restart's wait; nothing when there is none.
  fn update_plate(&mut self, ui: &mut Ui) {
    let Some(state) = self.shell.update_state() else { return };
    let name = crate::INFO.name();
    let (title, why, step) = match &state {
      Update::Available(r) => {
        let version = updater::shown(&r.version);
        // Translators: General's update plate: "Wavo v1.2.0 is available".
        let title = t!("{name} {version} is available", name, version);
        (title, None, Some((t!("Update"), Act::Install)))
      }
      Update::Downloading(r, _) => {
        let version = updater::shown(&r.version);
        (t!("Downloading {name} {version}…", name, version), None, None)
      }
      // Translators: General's update plate, once the update is downloaded: the app quits and
      // starts again as the new version.
      Update::Restarting(_) => (t!("{name} restarts to update", name), None, None),
      Update::Failed(Some(_), why) | Update::Relaunched(why) => {
        (t!("The update failed").to_string(), Some(why), Some((t!("Try Again"), Act::Retry)))
      }
      Update::Failed(None, why) => {
        let title = t!("Couldn’t check for updates").to_string();
        (title, Some(why), Some((t!("Try Again"), Act::Retry)))
      }
      Update::Idle | Update::Checking | Update::UpToDate => return,
    };

    // The icon as high as a title and a caption, so the plate keeps its height from state to state.
    let side = Style::new().w(px(40.0)).h(px(40.0));
    let fs = FormStyle::plates(&ui.theme()).with_tile(side);
    let why = why.map(|w| updater::sentence(w));
    let mark = why.as_deref().map_or(Mark::None, Mark::Info);
    let tile = |ui: &mut Ui, _: TextStyle| ui.image(ICON, side);
    let label = marked(title, mark, Some(Id::of("update-plate").key("info")));
    let mut row = FormRow::new(label).tile(tile);
    let act = Cell::new(None);
    match &state {
      Update::Available(r) if r.notes.is_some() => {
        // A caption's line, as the other states' captions: the plate keeps its height.
        row = row.caption(|ui: &mut Ui, s: TextStyle| {
          let line = Style::new().min_h(ui.line_height(s)).align(Align::Start, Align::Center);
          ui.row(line, |ui| {
            let ui = ui.control_size(ControlSize::Small);
            if ui.id("plate-notes").link(&t!("Release notes")).clicked {
              act.set(Some(Act::Notes));
            }
          });
        });
      }
      Update::Downloading(_, done) => {
        let done = *done;
        row = row.caption(move |ui: &mut Ui, s: TextStyle| {
          let line = Style::new().w(grow()).gap(10.0).align(Align::Start, Align::Center);
          ui.row(line, |ui| {
            ui.col(Style::new().w(px(200.0)), |ui| ui.progress(Some(f32::from(done) / 100.0)));
            ui.id("plate-percent").text(format!("{done}%"), s.line_limit(1));
          });
        });
      }
      Update::Restarting(_) => row = row.caption(t!("When nothing is recording.")),
      _ => {}
    }

    ui.form_section(&fs, "", |ui| {
      ui.id("update-plate").form_row(&fs, row, |ui| {
        let Some((label, then)) = step else { return };
        let ui = ui.button_style(&BorderedProminentButtonStyle);
        if ui.id("plate-step").button(label.as_str()).clicked {
          act.set(Some(then));
        }
      });
    });
    if let Some(act) = act.get() {
      self.shell.update(act);
    }
  }

  /// One line under the settings: `Wavo 0.5.0`, which opens the About window, beside it the
  /// updater's calm states (Check for Updates, Checking…, Up to date: an update to act on is the
  /// plate's), and the links; a copy that doesn't update itself shows the version alone.
  fn foot(&mut self, ui: &mut Ui) {
    let small = foot_text(ui);
    let name = crate::INFO.name();
    let line = format!("{name} {}", crate::VERSION);
    let said = match self.shell.update_state() {
      Some(Update::Checking) => Some(t!("Checking…")),
      Some(Update::UpToDate) => Some(t!("Up to date")),
      _ => None,
    };
    let check = matches!(self.shell.update_state(), Some(Update::Idle));
    // Only a dev build's long version gives way, cut short: the rest stay whole.
    let whole = Style::new().w(Dim::Rigid);
    let foot = Style::new().w(grow()).pads([0.0, 2.0, 4.0, 2.0]).gap(14.0);
    ui.row(foot.align(Align::Start, Align::Center), |ui| {
      // As the links beside it: no tip, no underline.
      if ui.button_style(&QuietLink).id("version").button(line.as_str()).clicked {
        self.shell.about();
      }

      if let Some(said) = said {
        ui.row(whole, |ui| ui.id("update-state").text(said, small));
      }

      let link = |ui: &mut Ui, id: Id, label: &str| {
        let mut clicked = false;
        ui.row(whole, |ui| clicked = ui.with_id(id).link(label).clicked);
        clicked
      };
      // The update's window, as the menu's Check for Updates… opens it.
      if check && link(ui, Id::of("updates"), &t!("Check for Updates")) {
        self.shell.check_updates();
      }

      ui.spacer();
      if link(ui, Id::of(("link", "source")), "GitHub") {
        self.shell.open_url(SOURCE);
      }

      if link(ui, Id::of(("link", "coffee")), &t!("Buy Me a Coffee")) {
        self.shell.open_url(COFFEE);
      }
    });
  }
}

/// The app's icon on the update plate: 80 px, 40 points at 2x.
const ICON: Png = Png::new(crate::ICON).side(80);

/// The foot's version and the updater's state: 12 points, secondary.
fn foot_text(ui: &Ui) -> TextStyle {
  let t = ui.theme();
  TextStyle::new(t.font().size(12.0), t.secondary()).line_limit(1)
}

/// The version line's look: the foot's text, the pointing hand over it as over the links beside
/// it.
struct QuietLink;

impl ButtonStyle for QuietLink {
  fn make_body(&self, ui: &mut Ui<'_>, mut c: ButtonConfiguration<'_>) {
    let s = foot_text(ui);
    ui.row(Style::new().align(Align::Start, Align::Center), |ui| c.label(ui, s));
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
