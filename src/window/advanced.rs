// Copyright (c) vladkens | MIT License | https://github.com/vladkens/wavo-app

//! Settings › Advanced: the settings past General's seven, by what they shape: how a dictation
//! records and lands, what the HUD shows, the model's memory and where it runs, meetings, the app.

use std::iter;

use nimbo::{FormRow, FormStyle, Id, Localized, Picker, Style, Tag, Ui, grow, t};
use tracing::info;
use wavo::hub;

use super::general::{NO_UPDATES, STOP_WITH_CALL_HELP};
use super::models::{pretty, shown, size_text};
use super::{Mark, PAGE_X, Tab, Wavo, marked, pick};
use crate::engine;
use crate::session::label;
use crate::settings::{Activation, HudPosition, HudStyle, language_name};

const ACTIVATION_HELP: Localized = t!(
  "How the hotkey records: while you hold it, from one press to the \
  next, or both (a short tap latches the recording on)."
);
const KEEP_HELP: Localized = t!(
  "On: the dictated text stays on the clipboard, pasted or not. Off: after \
  a paste the clipboard gets back what it held, and a text that couldn’t be pasted stays on it; \
  with pasting off, the text is only in Dictations."
);
const CLIPBOARD_NOTE: Localized = t!(
  "Wavo can’t put the clipboard back after a paste: allow it in System \
  Settings › Privacy & Security › Paste from Other Apps."
);
const CLEAN_HELP: Localized = t!(
  "Adds a space after each paste. A paste into the same window less than \
  20 s after one that ended mid-sentence starts in lower case, unless its first word is in Latin \
  letters. Hesitation sounds like “э-э” and “um” are left out in Russian and English, when you \
  choose the language or the model has only one. In Russian, a number of more than one word, or \
  from 11 to 19, is written in digits: “семьдесят шестой” becomes “76-й”, and “1 000” \
  becomes “1000”."
);
const LIVE_HELP: Localized = t!(
  "The HUD shows the words as you speak, recognized again every half second. \
  The text pasted is still recognized from the whole recording after the stop. On by default on a \
  Mac or with a discrete GPU: an integrated one is kept busy while you speak."
);
const TOOK_HELP: Localized = t!(
  "After each dictation the HUD shows for a second how long the text took after \
  the stop."
);
const UNLOAD_HELP: Localized = t!(
  "Frees the model's memory after Wavo has been idle this long. The next \
  dictation loads it again, which takes a moment."
);
const ANE_HELP: Localized = t!(
  "Models marked ANE run on the Neural Engine: as fast as on the GPU at a \
  fraction of the energy. Each new version of Wavo prepares such a model once, in the background \
  (10–30 s); meanwhile it runs on the GPU. Other models always run on the GPU."
);
const DICTATIONS_HELP: Localized = t!(
  "On: a dictation during a meeting is in its transcript as a line of “Me” with its time and the \
  app it went to, its text as pasted. Off: what you dictated is left out of the transcript. The \
  recording keeps it either way."
);
const ECHO_HELP: Localized = t!(
  "Without headphones the microphone also hears the call from the speakers: words of “Them” that \
  come back in “Me” a moment later are left out of “Me”. Moonshine doesn’t time words, so with it \
  most of the echo stays and some of your own words may go."
);
const UPDATE_HELP: Localized = t!(
  "Wavo looks for a new version at launch and once a day; the menu says \
  when there is one. Off, it looks only when you choose Check for Updates."
);

fn activations() -> [Tag<'static, Activation>; 3] {
  [
    Tag::new(Activation::HoldOrToggle, t!("Hold to talk, or tap to start and stop").as_str()),
    Tag::new(Activation::PushToTalk, t!("Hold to talk").as_str()),
    Tag::new(Activation::Toggle, t!("Tap to start and stop").as_str()),
  ]
}

fn huds() -> [Tag<'static, HudPosition>; 2] {
  [
    Tag::new(HudPosition::Bottom, t!("Bottom of the screen").as_str()),
    Tag::new(HudPosition::Top, t!("Top of the screen").as_str()),
  ]
}

fn hud_styles() -> [Tag<'static, HudStyle>; 2] {
  [
    // Translators: a look of the HUD, its background a gradient.
    Tag::new(HudStyle::Gradient, t!("Gradient").as_str()),
    // Translators: a look of the HUD, its background one colour.
    Tag::new(HudStyle::Plain, t!("Plain").as_str()),
  ]
}

fn unloads() -> [Tag<'static, Option<u32>>; 7] {
  [
    // Translators: when to unload the model.
    Tag::new(None, t!("Never").as_str()),
    Tag::new(Some(0), t!("Right after each dictation").as_str()),
    Tag::new(Some(2), t!("After 2 minutes").as_str()),
    Tag::new(Some(5), t!("After 5 minutes").as_str()),
    Tag::new(Some(10), t!("After 10 minutes").as_str()),
    Tag::new(Some(15), t!("After 15 minutes").as_str()),
    Tag::new(Some(60), t!("After 60 minutes").as_str()),
  ]
}

/// The app's languages: the system's, then each of [crate::LANGUAGES] by its own name; `None` for
/// the system's.
fn app_languages() -> Vec<Tag<'static, Option<&'static str>>> {
  // Translators: the app's language, the system's.
  let system = Tag::new(None, t!("System").as_str());
  let own = crate::LANGUAGES.iter().map(|&(tag, name)| Tag::new(Some(tag), name));
  iter::once(system).chain(own).collect()
}

impl Wavo {
  /// One page of titled plates, as the settings of a dictation go: how it records and lands, what
  /// the HUD shows of it, the model behind it; then meetings and the app.
  pub(super) fn advanced(&mut self, ui: &mut Ui) {
    let fs = FormStyle::plates(&ui.theme());
    // The sections' titles keep them apart.
    let page = Style::new().w(grow()).pads([6.0, PAGE_X, 18.0, PAGE_X]);
    ui.id(("page", Tab::Advanced as u8)).form_scroll(&fs, Style::new().grow(), |ui| {
      ui.col(page, |ui| {
        ui.form_section(&fs, t!("Dictation"), |ui| self.dictation_rows(ui, &fs));
        ui.form_section(&fs, t!("HUD"), |ui| self.hud_rows(ui, &fs));
        ui.form_section(&fs, t!("Model"), |ui| self.engine_rows(ui, &fs));
        ui.form_section(&fs, t!("Meetings"), |ui| self.meeting_rows(ui, &fs));
        ui.form_section(&fs, t!("App"), |ui| self.app_rows(ui, &fs));
      });
    });
  }

  /// How the key records, then where the text goes: pasted, on the clipboard, cleaned up.
  fn dictation_rows(&mut self, ui: &mut Ui, fs: &FormStyle) {
    let row = FormRow::new(marked(t!("Activation"), Mark::Info(ACTIVATION_HELP.as_str()), None));
    ui.form_row(fs, row, |ui| {
      let mut cur = self.settings.activation;
      if ui.id("activation").picker(&mut cur, &activations()).changed {
        info!("settings: activation {cur:?}");
        self.edit(move |s| s.activation = cur);
      }
    });

    // Only an administrator can allow pasting on this Mac: Setup says so; the switch stays.
    let locked = self.access.needs_admin;
    let row = FormRow::new(t!("Paste the text into the app you dictate in"));
    ui.disabled(locked).form_row(fs, row, |ui| {
      let mut on = self.settings.auto_paste;
      if ui.id("paste").toggle(&mut on, ()).changed {
        self.edit(move |s| s.auto_paste = on);
      }
    });

    let restores = self.settings.restores_clipboard() && !locked;
    let help = match self.access.clipboard_unread && restores {
      true => format!("{KEEP_HELP}\n\n{CLIPBOARD_NOTE}"),
      false => KEEP_HELP.to_string(),
    };
    let row = FormRow::new(marked(t!("Keep the text on the clipboard"), Mark::Info(&help), None));
    ui.form_row(fs, row, |ui| {
      let mut on = self.settings.keep_in_clipboard;
      if ui.id("keep").toggle(&mut on, ()).changed {
        self.edit(move |s| s.keep_in_clipboard = on);
      }
    });

    let row = FormRow::new(marked(t!("Clean up the text"), Mark::Info(CLEAN_HELP.as_str()), None));
    ui.form_row(fs, row, |ui| {
      let mut on = self.settings.clean_text;
      if ui.id("clean").toggle(&mut on, ()).changed {
        self.edit(move |s| s.clean_text = on);
      }
    });
  }

  /// Where the HUD is and how it looks, then what it shows besides the recording.
  fn hud_rows(&mut self, ui: &mut Ui, fs: &FormStyle) {
    ui.form_row(fs, FormRow::new(t!("Show the HUD at")), |ui| {
      let mut cur = self.settings.hud_position;
      if ui.id("hud").picker(&mut cur, &huds()).changed {
        self.edit(move |s| s.hud_position = cur);
      }
    });

    ui.form_row(fs, FormRow::new(t!("HUD style")), |ui| {
      let mut cur = self.settings.hud_style;
      if ui.id("hud-style").picker(&mut cur, &hud_styles()).changed {
        self.edit(move |s| s.hud_style = cur);
      }
    });

    let toggles = [
      ("live", t!("Show the text while speaking"), LIVE_HELP),
      ("took", t!("Show the transcription time"), TOOK_HELP),
    ];
    for (id, name, help) in toggles {
      let row = FormRow::new(marked(name, Mark::Info(help.as_str()), None));
      ui.form_row(fs, row, |ui| {
        let live = id == "live";
        let s = &self.settings;
        let mut on = if live { s.live_preview } else { s.show_transcription_time };
        if ui.id(id).toggle(&mut on, ()).changed {
          match live {
            true => self.edit(move |s| s.live_preview = on),
            false => self.edit(move |s| s.show_transcription_time = on),
          }
        }
      });
    }
  }

  /// When the idle model leaves memory, and the Neural Engine where there is one: Apple silicon
  /// with macOS 15 or later.
  fn engine_rows(&mut self, ui: &mut Ui, fs: &FormStyle) {
    let row = FormRow::new(marked(t!("Unload the model"), Mark::Info(UNLOAD_HELP.as_str()), None));
    ui.form_row(fs, row, |ui| {
      let mut cur = self.settings.unload_after_minutes;
      let unloads = unloads();
      let p = Picker::new(&mut cur).options(&unloads[..1]).divider().options(&unloads[1..]);
      if p.show(ui.id("unload")).changed {
        self.edit(move |s| s.unload_after_minutes = cur);
      }
    });

    if self.shell.has_neural_engine() {
      let row =
        FormRow::new(marked(t!("Use the Neural Engine"), Mark::Info(ANE_HELP.as_str()), None));
      ui.form_row(fs, row, |ui| {
        let mut on = self.settings.neural_engine;
        if ui.id("ane").toggle(&mut on, ()).changed {
          self.edit(move |s| s.neural_engine = on);
        }
      });
    }
  }

  /// The meetings' model and language, what their transcripts tell apart and keep, and the end
  /// of a call on macOS, where Wavo sees calls.
  fn meeting_rows(&mut self, ui: &mut Ui, fs: &FormStyle) {
    let (labels, at) = self.meetings_models();
    let mut picked = None;
    ui.form_row(fs, FormRow::new(t!("Model")), |ui| {
      picked = pick(ui, "meetings-model", &labels, at, &[0, labels.len() - 2]);
    });
    match picked {
      Some(0) => self.edit(|s| s.meetings_model = None),
      Some(i) if i + 1 == labels.len() => self.tab = Some(Tab::Models),
      Some(i) if i <= self.found.len() => {
        let name = self.found[i - 1].0.name;
        info!("settings: meetings use {name}");
        self.edit(move |s| s.meetings_model = Some(name.to_owned()));
      }
      _ => {}
    }

    let (langs, at) = self.meetings_languages();
    let labels: Vec<String> = langs.iter().map(|l| l.0.clone()).collect();
    let mut picked = None;
    ui.form_row(fs, FormRow::new(t!("Language")), |ui| {
      picked = pick(ui, "meetings-lang", &labels, at, &[0]);
    });
    if let Some(i) = picked {
      let code = langs[i].1.clone();
      self.edit(move |s| s.meetings_language = code.clone());
    }

    let diarizer = engine::diarizer();
    let speakers = t!(
      "Nemotron Diarization tells up to 8 voices apart in “Them”: one voice stays “Them”, two or \
      more are “Them 1”, “Them 2”… in the order they first speak. “Me”, your microphone, is never \
      split. Its {size} download comes with the first meeting, and a transcript waits for it.",
      size = size_text(diarizer.size)
    );
    let mut toggles = vec![
      ("meetings-speakers", t!("Tell speakers apart"), speakers),
      (
        "meetings-dictations",
        t!("Include dictations in the transcript"),
        DICTATIONS_HELP.to_string(),
      ),
      ("meetings-echo", t!("Remove echo from my track"), ECHO_HELP.to_string()),
    ];
    if cfg!(target_os = "macos") {
      let stop = t!("Stop recording when the call ends");
      toggles.push(("meetings-stop-with-call", stop, STOP_WITH_CALL_HELP.to_string()));
    }

    for (id, name, help) in toggles {
      let row = FormRow::new(marked(name, Mark::Info(&help), None));
      ui.form_row(fs, row, |ui| {
        let s = &self.settings;
        let mut on = match id {
          "meetings-speakers" => s.meetings_speakers,
          "meetings-dictations" => s.meetings_dictations,
          "meetings-echo" => s.meetings_echo,
          _ => s.meetings_stop_with_call,
        };
        if ui.id(id).toggle(&mut on, ()).changed {
          match id {
            "meetings-speakers" => self.edit(move |s| s.meetings_speakers = on),
            "meetings-dictations" => self.edit(move |s| s.meetings_dictations = on),
            "meetings-echo" => self.edit(move |s| s.meetings_echo = on),
            _ => self.edit(move |s| s.meetings_stop_with_call = on),
          }
        }
      });
    }
  }

  /// The meetings' model choices: Same as Dictation, the models on disk, the one chosen when it
  /// isn't, Download More….
  fn meetings_models(&self) -> (Vec<String>, usize) {
    let mut labels = vec![t!("Same as Dictation").to_string()];
    labels.extend(self.found.iter().map(|f| pretty(f.0)));
    let at = match &self.settings.meetings_model {
      None => 0,
      Some(c) => {
        let name = hub::lookup(c).ok().map(|m| m.name);
        match self.found.iter().position(|f| name == Some(f.0.name)) {
          Some(i) => i + 1,
          None => {
            labels.push(t!("{name} (not on disk)", name = shown(&label(c))));
            labels.len() - 1
          }
        }
      }
    };

    labels.push(t!("Download More…").to_string());
    (labels, at)
  }

  /// Auto-detect and the languages of the meetings' model; the one set, when the model isn't
  /// meant for it.
  fn meetings_languages(&self) -> (Vec<(String, String)>, usize) {
    let chosen = self.settings.meetings_model.as_deref().and_then(|c| hub::lookup(c).ok());
    let model = match chosen {
      Some(m) => self.found.iter().find(|f| f.0.name == m.name),
      None => self.active(),
    };
    let codes = model.map_or(&[][..], |f| f.0.langs);
    let mut langs: Vec<(String, String)> =
      codes.iter().map(|c| (language_name(c), (*c).to_owned())).collect();
    langs.sort();
    langs.insert(0, (t!("Auto-detect").to_string(), "auto".to_owned()));
    let Some(current) = self.settings.meetings_engine_language() else { return (langs, 0) };

    if let Some(i) = langs.iter().position(|(_, c)| c.eq_ignore_ascii_case(&current)) {
      return (langs, i);
    }

    let lang = language_name(&current);
    langs.push((t!("{lang} (not one the model is meant for)", lang), current));
    let at = langs.len() - 1;
    (langs, at)
  }

  /// The app's language, by its own name in each: the one to go back to in any; then updates,
  /// disabled where this copy doesn't update itself, the setting kept.
  fn app_rows(&mut self, ui: &mut Ui, fs: &FormStyle) {
    ui.form_row(fs, FormRow::new(t!("Language")), |ui| {
      let tag = self.settings.app_language.as_deref();
      let mut cur = crate::LANGUAGES.iter().find(|l| Some(l.0) == tag).map(|l| l.0);
      let items = app_languages();
      let p = Picker::new(&mut cur).options(&items[..1]).divider().options(&items[1..]);
      if p.show(ui.id("app-language")).changed {
        info!("settings: app language {}", cur.unwrap_or("system"));
        self.edit(move |s| s.app_language = cur.map(str::to_owned));
      }
    });

    let updates = self.shell.update_state().is_some();
    let help = if updates { UPDATE_HELP } else { NO_UPDATES };
    let id = Some(Id::of("auto-update-row").key("info"));
    let row = FormRow::new(marked(t!("Check for updates"), Mark::Info(help.as_str()), id));
    ui.disabled(!updates).id("auto-update-row").form_row(fs, row, |ui| {
      let mut on = self.settings.auto_update;
      if ui.id("auto-update").toggle(&mut on, ()).changed {
        self.edit(move |s| s.auto_update = on);
      }
    });
  }
}
