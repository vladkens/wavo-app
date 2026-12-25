// Copyright (c) vladkens | MIT License | https://github.com/vladkens/wavo-app

//! Settings › Advanced: the six settings past General's, by what they shape: how a dictation
//! records and lands, the HUD, the model's memory, the app's language.

use std::iter;

use nimbo::{FormRow, FormStyle, Localized, Picker, Style, Tag, Ui, grow, t};
use tracing::info;

use super::{Mark, PAGE_X, Tab, Wavo, marked};
use crate::settings::{Activation, HudPosition, HudStyle};

const ACTIVATION_HELP: Localized = t!(
  "How the shortcut records.\n\nHold to talk: while you hold it.\n\nTap to start and stop: from \
  one press to the next.\n\nHold to talk, or tap to start and stop: a long press records while \
  you hold it, a short tap until the next press."
);
// What [crate::session]'s delivery does: the paste goes where the dictation started, with the
// clipboard put back after it ([crate::settings::Settings::restores_clipboard]); a text not pasted
// goes on the clipboard only with the copy switch. On macOS the paste needs Accessibility.
const PASTE_HELP: Localized = if cfg!(target_os = "macos") {
  t!(
    "On: the text lands where you were typing when you started to speak. After a paste, what \
    was on the clipboard comes back.\n\nIf you switched to another place meanwhile, the text \
    isn't pasted.\n\nWavo types it with its input source, or pastes it with the Accessibility \
    permission: both under Permissions."
  )
} else {
  t!(
    "On: the text is pasted where you were typing when you started to speak. What was on the \
    clipboard comes back.\n\nIf you switched to another place meanwhile, the text isn't pasted."
  )
};
const COPY_HELP: Localized = if cfg!(target_os = "macos") {
  t!(
    "On: a text that isn't pasted goes on the clipboard; paste it with ⌘V.\n\nOff: the \
    clipboard keeps what you copied; the text is in Dictations."
  )
} else {
  t!(
    "On: a text that isn't pasted goes on the clipboard; paste it with Ctrl+V.\n\nOff: the \
    clipboard keeps what you copied; the text is in Dictations."
  )
};
const LIVE_HELP: Localized = t!(
  "The HUD shows the words as you speak, recognized again every half second.\n\nThe text pasted \
  is still recognized from the whole recording after the stop.\n\nOn by default on a Mac or with \
  a discrete GPU: an integrated one is kept busy while you speak."
);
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
  /// model behind it; then the app.
  pub(super) fn advanced(&mut self, ui: &mut Ui) {
    let fs = FormStyle::plates(&ui.theme());
    // The sections' titles keep them apart.
    let page = Style::new().w(grow()).pads([6.0, PAGE_X, 18.0, PAGE_X]);
    ui.id(("page", Tab::Advanced as u8)).form_scroll(&fs, Style::new().w(grow()).h(grow()), |ui| {
      ui.col(page, |ui| {
        ui.form_section(&fs, t!("Dictation"), |ui| self.dictation_rows(ui, &fs));
        ui.form_section(&fs, t!("HUD"), |ui| self.hud_rows(ui, &fs));
        ui.form_section(&fs, t!("Model"), |ui| self.unload_row(ui, &fs));
        ui.form_section(&fs, t!("App"), |ui| self.app_language_row(ui, &fs));
      });
    });
  }

  /// How the key records, then whether the text is pasted, and copied when it isn't.
  fn dictation_rows(&mut self, ui: &mut Ui, fs: &FormStyle) {
    let row = FormRow::new(marked(t!("Activation"), Mark::Info(ACTIVATION_HELP.as_str()), None));
    ui.form_row(fs, row, |ui| {
      let mut cur = self.settings.activation;
      if ui.id("activation").picker(&mut cur, &activations()).changed {
        info!("settings: activation {cur:?}");
        self.edit(move |s| s.activation = cur);
      }
    });

    // Only an administrator can allow pasting on this Mac, and no input method types: Permissions
    // says so; the switch stays.
    let row =
      FormRow::new(marked(t!("Paste automatically"), Mark::Info(PASTE_HELP.as_str()), None));
    let off = self.access.needs_admin && self.access.input_method.is_none();
    ui.disabled(off).form_row(fs, row, |ui| {
      let mut on = self.settings.auto_paste;
      if ui.id("paste").toggle(&mut on, ()).changed {
        info!("settings: paste automatically {on}");
        self.edit(move |s| s.auto_paste = on);
      }
    });

    let row =
      FormRow::new(marked(t!("Copy when not pasted"), Mark::Info(COPY_HELP.as_str()), None));
    ui.form_row(fs, row, |ui| {
      let mut on = self.settings.copy_unpasted;
      if ui.id("copy").toggle(&mut on, ()).changed {
        info!("settings: copy when not pasted {on}");
        self.edit(move |s| s.copy_unpasted = on);
      }
    });
  }

  /// Where the HUD shows, how it looks, and whether it shows the text while you speak.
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

    let row = FormRow::new(marked(
      t!("Show the text while speaking"),
      Mark::Info(LIVE_HELP.as_str()),
      None,
    ));
    ui.form_row(fs, row, |ui| {
      let mut on = self.settings.live_preview;
      if ui.id("live").toggle(&mut on, ()).changed {
        info!("settings: live text {on}");
        self.edit(move |s| s.live_preview = on);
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
