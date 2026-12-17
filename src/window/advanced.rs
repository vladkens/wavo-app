// Copyright (c) vladkens | MIT License | https://github.com/vladkens/wavo-app

//! Settings › Advanced: the eight settings past General's, by what they shape: how a dictation
//! records and lands, the HUD, the model's memory, meetings, the app's language.

use std::iter;

use nimbo::{FormRow, FormStyle, Localized, Picker, Style, Tag, Ui, grow, t};
use tracing::info;
use wavo::hub;

use super::models::{pretty, shown};
use super::{Mark, PAGE_X, Tab, Wavo, marked, pick};
use crate::session::label;
use crate::settings::{Activation, HudPosition, HudStyle, language_name};

const ACTIVATION_HELP: Localized = t!(
  "How the shortcut records.\n\nHold to talk: while you hold it.\n\nTap to start and stop: from \
  one press to the next.\n\nHold to talk, or tap to start and stop: a long press records while \
  you hold it, a short tap until the next press."
);
// What [crate::session]'s delivery does: the paste goes where the dictation started, with the
// clipboard put back after it ([crate::settings::Settings::restores_clipboard]); a text not pasted
// is copied. On macOS the paste needs Accessibility.
const PASTE_HELP: Localized = if cfg!(target_os = "macos") {
  t!(
    "On: the text is pasted where you were typing when you started to speak. What was on the \
    clipboard comes back.\n\nIf you switched to another place meanwhile, the text is only \
    copied.\n\nOff: the text is only copied; paste it with ⌘V.\n\nPasting needs the \
    Accessibility permission, under Permissions."
  )
} else {
  t!(
    "On: the text is pasted where you were typing when you started to speak. What was on the \
    clipboard comes back.\n\nIf you switched to another place meanwhile, the text is only \
    copied.\n\nOff: the text is only copied; paste it with Ctrl+V."
  )
};
const UNLOAD_HELP: Localized = t!(
  "Frees the model’s memory after Wavo has been idle this long.\n\nThe next dictation loads it \
  again, which takes a moment."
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
  /// One page of titled plates: how a dictation records and lands, the HUD that shows it, the
  /// model behind it; then meetings and the app.
  pub(super) fn advanced(&mut self, ui: &mut Ui) {
    let fs = FormStyle::plates(&ui.theme());
    // The sections' titles keep them apart.
    let page = Style::new().w(grow()).pads([6.0, PAGE_X, 18.0, PAGE_X]);
    ui.id(("page", Tab::Advanced as u8)).form_scroll(&fs, Style::new().grow(), |ui| {
      ui.col(page, |ui| {
        ui.form_section(&fs, t!("Dictation"), |ui| self.dictation_rows(ui, &fs));
        ui.form_section(&fs, t!("HUD"), |ui| self.hud_rows(ui, &fs));
        ui.form_section(&fs, t!("Model"), |ui| self.unload_row(ui, &fs));
        ui.form_section(&fs, t!("Meetings"), |ui| self.meeting_rows(ui, &fs));
        ui.form_section(&fs, t!("App"), |ui| self.app_language_row(ui, &fs));
      });
    });
  }

  /// How the key records, then whether the text is pasted or only copied.
  fn dictation_rows(&mut self, ui: &mut Ui, fs: &FormStyle) {
    let row = FormRow::new(marked(t!("Activation"), Mark::Info(ACTIVATION_HELP.as_str()), None));
    ui.form_row(fs, row, |ui| {
      let mut cur = self.settings.activation;
      if ui.id("activation").picker(&mut cur, &activations()).changed {
        info!("settings: activation {cur:?}");
        self.edit(move |s| s.activation = cur);
      }
    });

    // Only an administrator can allow pasting on this Mac: Permissions says so; the switch stays.
    let row =
      FormRow::new(marked(t!("Paste automatically"), Mark::Info(PASTE_HELP.as_str()), None));
    ui.disabled(self.access.needs_admin).form_row(fs, row, |ui| {
      let mut on = self.settings.auto_paste;
      if ui.id("paste").toggle(&mut on, ()).changed {
        info!("settings: paste automatically {on}");
        self.edit(move |s| s.auto_paste = on);
      }
    });
  }

  /// Where the HUD shows, and how it looks.
  fn hud_rows(&mut self, ui: &mut Ui, fs: &FormStyle) {
    // Translators: where the HUD shows on the screen.
    ui.form_row(fs, FormRow::new(t!("Position")), |ui| {
      let mut cur = self.settings.hud_position;
      if ui.id("hud").picker(&mut cur, &huds()).changed {
        self.edit(move |s| s.hud_position = cur);
      }
    });

    // Translators: how the HUD looks, its background a gradient or one colour.
    ui.form_row(fs, FormRow::new(t!("Style")), |ui| {
      let mut cur = self.settings.hud_style;
      if ui.id("hud-style").picker(&mut cur, &hud_styles()).changed {
        self.edit(move |s| s.hud_style = cur);
      }
    });
  }

  /// When the idle model leaves memory.
  fn unload_row(&mut self, ui: &mut Ui, fs: &FormStyle) {
    let row = FormRow::new(marked(t!("Unload the model"), Mark::Info(UNLOAD_HELP.as_str()), None));
    ui.form_row(fs, row, |ui| {
      let mut cur = self.settings.unload_after_minutes;
      let unloads = unloads();
      let p = Picker::new(&mut cur).options(&unloads[..1]).divider().options(&unloads[1..]);
      if p.show(ui.id("unload")).changed {
        self.edit(move |s| s.unload_after_minutes = cur);
      }
    });
  }

  /// The meetings' model and language.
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

  /// The app's language, by its own name in each: the one to go back to in any.
  fn app_language_row(&mut self, ui: &mut Ui, fs: &FormStyle) {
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
  }
}
