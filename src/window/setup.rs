// Copyright (c) vladkens | MIT License | https://github.com/vladkens/wavo-app

//! Settings › Setup, the steps of the first launch and the place to come back to when something
//! stops: what the system allows Wavo, the model and its download, and a field to try the key in.

use nimbo::permissions::{Access as Grant, Pane};
use nimbo::{
  Align, BorderedProminentButtonStyle, FormRow, FormStyle, Icon, Localized, Style, TextStyle, Ui,
  grow, px, t,
};
use wavo::hub::{self, ModelInfo};

use super::models::{Download, RECOMMENDED, model_languages, pretty, recommended, ring, size_text};
use super::{PAGE_X, Tab, Wavo};

const MICROPHONE_WHY: Localized = t!("Wavo hears you only while you hold the shortcut.");
const PASTE_WHY: Localized = t!("Your system asks once. Without it, the text is only copied.");
const NO_ADMIN: Localized =
  t!("Only an administrator can allow it on this Mac: the text is only copied, paste it with ⌘V.");
const SYSTEM_AUDIO_WHY: Localized =
  t!("For meetings. Without it, only your microphone is recorded.");

/// A step's state, at its row's start.
#[derive(Clone, Copy)]
enum Step {
  Done,
  Todo,
  /// Downloading, the share done.
  Going(Option<f32>),
}

/// `2 min left`, `40 s left` at `rate` bytes a second.
fn left(done: u64, total: u64, rate: Option<f64>) -> Option<String> {
  let secs = (total.saturating_sub(done) as f64 / rate.filter(|r| *r > 0.0)?).ceil() as u64;
  Some(match secs {
    s if s < 60 => t!("{seconds} s left", seconds = s),
    s => t!("{minutes} min left", minutes = s.div_ceil(60)),
  })
}

impl Wavo {
  pub(super) fn setup(&mut self, ui: &mut Ui) {
    let fs = FormStyle::plates(&ui.theme());
    // The step's circle alone, no tile under it.
    let fs = fs.with_tile(Style::new().w(px(22.0)).h(px(22.0)).center());
    let t = ui.theme();
    let page = Style::new().w(grow()).pads([6.0, PAGE_X, 18.0, PAGE_X]).gap(6.0);
    ui.id(("page", Tab::Setup as u8)).form_scroll(&fs, Style::new().grow(), |ui| {
      ui.col(page, |ui| {
        let intro = t!(
          "Hold a key, speak, let go — the text lands where you type.\nWavo needs these to work. \
          Come back here if something stops."
        );
        let s = TextStyle::new(t.font(), t.secondary()).line_h(18.0);
        ui.col(Style::new().w(grow()).pads([0.0, 2.0, 8.0, 2.0]), |ui| ui.text(intro, s));
        ui.form_section(&fs, "", |ui| {
          self.permission_rows(ui, &fs);
          self.model_step(ui, &fs);
        });
        self.try_it(ui);
      });
    });
  }

  /// The microphone, pasting (Accessibility) and the other side of calls (System Audio) on macOS:
  /// Allowed, or Allow…, which asks or opens the system's pane.
  fn permission_rows(&mut self, ui: &mut Ui, fs: &FormStyle) {
    let a = self.access;
    let mac = cfg!(target_os = "macos");
    let mut first = true;
    let mut rows = vec![(
      "allow-microphone",
      t!("Microphone").to_string(),
      MICROPHONE_WHY.to_string(),
      a.microphone == Grant::Granted,
      Some(Pane::Microphone),
    )];
    if mac {
      let (why, pane) = match a.needs_admin {
        true => (NO_ADMIN.to_string(), None),
        false => (PASTE_WHY.to_string(), Some(Pane::Accessibility)),
      };
      rows.push((
        "allow-paste",
        t!("Paste into other apps").to_string(),
        why,
        a.accessibility,
        pane,
      ));
      let audio = a.system_audio == Grant::Granted;
      let why = SYSTEM_AUDIO_WHY.to_string();
      let name = t!("Hear the other side of calls").to_string();
      rows.push(("allow-system-audio", name, why, audio, Some(Pane::SystemAudio)));
    }

    for (id, name, why, done, pane) in rows {
      let step = if done { Step::Done } else { Step::Todo };
      let row = FormRow::new(name.as_str()).tile(move |ui: &mut Ui, _: TextStyle| status(ui, step));
      let row = if done { row } else { row.caption(why.as_str()) };
      ui.form_row(fs, row, |ui| {
        let t = ui.theme();
        if done {
          ui.text(t!("Allowed"), TextStyle::new(t.font(), t.secondary()).nowrap());
          return;
        }

        let Some(pane) = pane else { return };

        // The first step to do stands out.
        let ui = if std::mem::take(&mut first) {
          ui.button_style(&BorderedProminentButtonStyle)
        } else {
          ui
        };
        if ui.id(id).button(t!("Allow…").as_str()).clicked {
          self.shell.allow(pane);
        }
      });
    }
  }

  /// The model dictations go to: on disk, downloading with how far, or the one to download.
  fn model_step(&mut self, ui: &mut Ui, fs: &FormStyle) {
    let chosen = self.chosen().and_then(|n| hub::lookup(n).ok());
    let active = self.active().map(|f| f.0);
    let model: &'static ModelInfo = match (chosen, active) {
      (Some(m), _) => m,
      (None, Some(m)) => m,
      (None, None) => self.first_model(),
    };
    let here = self.found.iter().any(|f| f.0.name == model.name);
    let state = if here { None } else { self.shell.download_state(model.name) };
    let step = match &state {
      _ if here => Step::Done,
      Some(Download::Running { done, total, .. }) => {
        Step::Going(Some(*done as f32 / (*total).max(1) as f32))
      }
      Some(Download::Preparing) => Step::Going(None),
      _ => Step::Todo,
    };
    let progress = match &state {
      Some(Download::Running { done, total, rate }) => {
        let k = *done as f32 / (*total).max(1) as f32;
        let mut text = format!("{:.0}%", k * 100.0);
        if let Some(left) = left(*done, *total, *rate) {
          text = format!("{text} · {left}");
        }

        Some((Some(k), text))
      }
      Some(Download::Preparing) => Some((None, t!("Preparing for the Neural Engine…").to_string())),
      Some(Download::Failed(e)) => Some((Some(0.0), t!("Could not download: {e}", e))),
      None => None,
    };

    let name = pretty(model);
    let what = format!("{} · {}", model_languages(model), size_text(model.size));
    let small = fs.caption();
    let label = |ui: &mut Ui, s: TextStyle| {
      ui.text(&name, s.line_limit(1));
      ui.text(&what, small.line_limit(1));
    };
    let mut row = FormRow::new(label).tile(move |ui: &mut Ui, _: TextStyle| status(ui, step));
    if let Some((k, text)) = &progress {
      let line = move |ui: &mut Ui, s: TextStyle| {
        let line = Style::new().w(grow()).gap(10.0).pads([4.0, 0.0, 0.0, 0.0]);
        ui.row(line.align(Align::Start, Align::Center), |ui| {
          ui.col(Style::new().w(px(200.0)), |ui| ui.progress(*k));
          ui.text(text, s.line_limit(1));
        });
      };
      row = row.caption(line);
    }

    let failed = matches!(state, Some(Download::Failed(_)));
    let mut go = None;
    ui.form_row(fs, row, |ui| {
      let ui = match !here && (state.is_none() || failed) {
        true => {
          let label = if failed { t!("Retry") } else { t!("Download") };
          if ui
            .button_style(&BorderedProminentButtonStyle)
            .id("setup-download")
            .button(label.as_str())
            .clicked
          {
            go = Some(true);
          }

          ui
        }
        false => ui,
      };
      if ui.id("setup-change").link(t!("Change…").as_str()).clicked {
        go = Some(false);
      }
    });
    match go {
      Some(true) => {
        self.shell.download(model);
        self.use_model(model.name);
      }
      Some(false) => self.tab = Some(Tab::Models),
      None => {}
    }
  }

  /// The model to download first: the one recommended for the language set, else
  /// [RECOMMENDED].
  fn first_model(&self) -> &'static ModelInfo {
    let lang = self.settings.engine_language().filter(|_| !self.settings.follows_keyboard());
    let best = lang.as_deref().and_then(recommended);
    best.unwrap_or_else(|| hub::lookup(RECOMMENDED).expect("wavo's model"))
  }

  /// "Try it": the key, which changes there, and a field to dictate into.
  fn try_it(&mut self, ui: &mut Ui) {
    let t = ui.theme();
    let s = TextStyle::new(t.font(), t.secondary());
    ui.col(Style::new().w(grow()).pads([14.0, 2.0, 0.0, 2.0]).gap(6.0), |ui| {
      ui.text(t!("Try it"), TextStyle::new(t.bold(), t.text()));
      ui.row(Style::new().w(grow()).gap(6.0).align(Align::Start, Align::Center), |ui| {
        ui.text(t!("Click the field, hold"), s);
        self.shortcut(ui);
        ui.text(t!("and speak. Click the key to change it."), s);
      });
      let ready = self.transcribes();
      let prompt = match ready {
        true => t!("Dictate here"),
        false => t!("Ready when the model is downloaded"),
      };
      ui.disabled(!ready).id("try-it").text_field(&mut self.tried, prompt.as_str());
    });
  }
}

/// A step's circle: a green one with a check when done, an empty ring to do, the download's share
/// as a ring.
fn status(ui: &mut Ui, step: Step) {
  let t = ui.theme();
  let circle = Style::new().w(px(22.0)).h(px(22.0)).radius(11.0).center();
  match step {
    Step::Done => {
      ui.col(circle.bg(t.success()), |ui| ui.icon(Icon::CHECK.stroke(2.4), 13.0, [1.0; 4]));
    }
    Step::Todo => _ = ui.el(circle.border(1.5, t.tertiary())),
    Step::Going(k) => {
      let inks = (t.accent(), t.line());
      ui.canvas(Style::new().w(px(22.0)).h(px(22.0)), move |f, r| ring(f, r, k, inks, false));
    }
  }
}
