// Copyright (c) vladkens | MIT License | https://github.com/vladkens/wavo-app

//! Settings › About: the icon, the name and the version, what the updater does with its button,
//! the links; then the folders Wavo keeps its data and its models in, and what it is made with.

use std::path::PathBuf;

use nimbo::{
  Align, FormRow, FormStyle, Localized, Png, Style, TextAlignment, TextStyle, Ui, grow, open,
  paths, px, t,
};

use super::{PAGE_X, Tab, Wavo};
use crate::updater::{self, State as Update};

const SOURCE: &str = "https://github.com/vladkens/wavo-app";
const COFFEE: &str = "https://buymeacoffee.com/vladkens";
/// The icon at twice the size it is drawn.
const ICON: Png = Png::new(crate::ICON).side(192);
const NO_UPDATES: Localized = t!("This copy of Wavo doesn’t update itself.");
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

impl Wavo {
  /// The app centred at the top, as a Mac app's About window has it; the folders and the
  /// acknowledgements in plates under it.
  pub(super) fn about(&mut self, ui: &mut Ui) {
    let fs = FormStyle::plates(&ui.theme());
    let page = Style::new().w(grow()).pads([10.0, PAGE_X, 18.0, PAGE_X]);
    ui.id(("page", Tab::About as u8)).form_scroll(&fs, Style::new().grow(), |ui| {
      ui.col(page, |ui| {
        self.app(ui);
        ui.form_section(&fs, t!("Folders"), |ui| self.folders(ui, &fs));
        ui.form_section(&fs, t!("Acknowledgements"), |ui| self.acks(ui, &fs));
      });
    });
  }

  /// The icon, `Wavo` and its version, what the updater does with the button for its next step,
  /// and the links.
  fn app(&mut self, ui: &mut Ui) {
    let t = ui.theme();
    let small = TextStyle::new(t.font().size(12.0), t.secondary()).alignment(TextAlignment::Center);
    let update = self.shell.update_state();
    // Check for Updates opens the update's window, as the menu's item does: in every state but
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

    let head = Style::new().w(grow()).pads([0.0, 0.0, 8.0, 0.0]).gap(4.0);
    ui.col(head.align(Align::Center, Align::Start), |ui| {
      ui.image(ICON, Style::new().w(px(96.0)).h(px(96.0)));
      let name = TextStyle::new(t.font().size(20.0).weight(nimbo::Weight::Semibold), t.text());
      ui.el(Style::new().h(px(4.0)));
      ui.text(crate::INFO.name(), name);
      ui.id("version").text(crate::VERSION, small);
      ui.el(Style::new().h(px(10.0)));
      if let Some(said) = said {
        ui.id("update-state").text(said, small);
      }

      if let Some(act) = act {
        ui.el(Style::new().h(px(4.0)));
        if ui.id("updates").button(act.as_str()).clicked {
          self.shell.check_updates();
        }
      }

      ui.el(Style::new().h(px(10.0)));
      ui.row(Style::new().gap(18.0).align(Align::Center, Align::Center), |ui| {
        if ui.id(("link", "source")).link("GitHub").clicked {
          self.shell.open_url(SOURCE);
        }

        if ui.id(("link", "coffee")).link(t!("Buy Me a Coffee").as_str()).clicked {
          self.shell.open_url(COFFEE);
        }
      });
    });
  }

  /// The data home (the recordings, the meetings, the settings) and the models' cache, each in
  /// the file manager, its path in the button's tip.
  fn folders(&mut self, ui: &mut Ui, fs: &FormStyle) {
    let show = t!("Show in {app}", app = open::file_manager());
    let rows: [(&str, Localized, Localized, PathBuf); 2] = [
      ("data-folder", t!("Data"), t!("Recordings, meetings and settings"), self.home.clone()),
      ("models-folder", t!("Models"), t!("The models downloaded"), self.hub.root().to_owned()),
    ];
    for (id, name, what, dir) in rows {
      ui.form_row(fs, FormRow::new(name).caption(what), |ui| {
        let ui = ui.help(&paths::display(&dir)).disabled(!dir.is_dir());
        if ui.id(id).button(show.as_str()).clicked {
          self.shell.reveal(&dir);
        }
      });
    }
  }

  /// What Wavo is made with, each by its name as a link, and what it gives.
  fn acks(&mut self, ui: &mut Ui, fs: &FormStyle) {
    let mut open = None;
    for (name, what, url) in ACKS {
      let label = if name == THE_MODELS.key() { THE_MODELS.as_str() } else { name };
      let open = &mut open;
      let link = move |ui: &mut Ui, _: TextStyle| {
        if ui.id(("link", name)).link(label).clicked {
          *open = Some(url);
        }
      };
      ui.form_row(fs, FormRow::new(link).caption(what), |_| {});
    }

    if let Some(url) = open {
      self.shell.open_url(url);
    }
  }
}
