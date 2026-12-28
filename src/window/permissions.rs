// Copyright (c) vladkens | MIT License | https://github.com/vladkens/wavo-app

//! Settings › Permissions, the steps of the first launch and the place to come back to when
//! something stops: what the system allows Wavo, the tray icon where the desktop shows none, the
//! model and its download, and a field to try the key in, with what keeps the key from working.

use std::time::Duration;

use nimbo::permissions::{self, Access as Grant, Pane};
use nimbo::{
  Align, BorderedProminentButtonStyle, FormRow, FormStyle, Frame, Hotkey, Icon, Localized, Rect,
  Style, TextStyle, Ui, grow, px, t,
};
use wavo::hub::{self, ModelInfo};

use super::dictations::compact;
use super::general::{Key, shortcut_note};
use super::models::{Download, RECOMMENDED, model_languages, pretty, recommended, ring, size_text};
use super::{InputMethod, PAGE_X, Tab, Wavo};

const MICROPHONE_WHY: Localized = t!("Wavo hears you only while you hold the shortcut.");
const PASTE_WHY: Localized = t!("Your system asks once. Without it, the text isn't pasted.");
/// macOS 27.3+, which asks nothing: the steps in System Settings, by its own names.
const PASTE_STEPS: Localized = t!(
  "Click +, add Wavo and choose “Override System Protections”. Without it, the text isn't \
  pasted."
);
const NO_ADMIN: Localized =
  t!("Only an administrator can allow it on this Mac: the text isn't pasted.");
/// The input method's row, before the click: macOS's sheet warns that an input source can read
/// what is typed, so this says first that Wavo's reads nothing.
const TYPING_WHY: Localized = t!(
  "Wavo puts the text into the field itself, without the clipboard. macOS will warn that it could read what you type: it doesn’t."
);
/// After Enable…, while macOS's sheet waits.
const TYPING_ALLOW: Localized =
  t!("Click Allow in System Settings. Wavo’s input source reads nothing you type.");
/// Later: the sheet still waits, or macOS showed none.
const TYPING_AGAIN: Localized =
  t!("Click Allow in System Settings. No such window? Click Enable… again.");
/// How long the row waits for the Allow before it says so.
pub(super) const SHEET_WAIT: Duration = Duration::from_secs(10);
/// Accessibility beside the input method: what it still does, and for a single key as the shortcut.
const ACCESSIBILITY_LONE: Localized = t!("Needed for your shortcut, a single key.");
const ACCESSIBILITY_WHY: Localized =
  t!("Only for a single-key shortcut like fn, and as a fallback: ⌘V in apps where typing fails.");
/// macOS 27.3+, which asks nothing: the steps in System Settings, by its own names.
const ACCESSIBILITY_STEPS: Localized =
  t!("Click +, add Wavo and choose “Override System Protections”.");
const RESTART_WHY: Localized = t!("macOS may tell Wavo only after a restart.");
const NO_ADMIN_TYPING: Localized =
  t!("Only an administrator can allow it on this Mac. Wavo types without it.");
const SYSTEM_AUDIO_WHY: Localized =
  t!("For meetings. Without it, only your microphone is recorded.");
const NO_TRAY: Localized = t!(
  "The desktop shows no tray icons, so Wavo’s menu is not there: open Wavo again from the apps \
  to get here. On GNOME, the AppIndicator extension shows them."
);
/// An exclamation mark, in a [Step::Blocked] circle and on the page's tab.
pub(super) const BANG: Icon = Icon::new("M12 6.5v7M12 17.2v.3");

/// macOS's sheet, which Enable… asks for; macOS tells nothing of it but the Allow.
#[derive(Clone, Copy, Debug, Default, PartialEq)]
pub(super) enum Sheet {
  #[default]
  NotAsked,
  /// Asked for at this time ([Ui::now]).
  Waits(Duration),
  /// No Allow within [SHEET_WAIT].
  Late,
}

/// A permission's row: what it is, why it is asked, and what its button does.
struct Row {
  id: &'static str,
  name: String,
  why: String,
  done: bool,
  ask: Option<Ask>,
  /// Dictating needs it: on top, and its button may stand out; the rest is under Optional.
  needed: bool,
}

/// What a row's button does.
#[derive(Clone, Copy)]
enum Ask {
  /// The system's prompt while it can still ask (Allow…), else its pane (Open Settings…).
  Pane(Pane, bool),
  /// Wavo's input method installed and allowed, macOS's sheet in System Settings (Enable…).
  Typing,
}

/// A step's state, at its row's start.
#[derive(Clone, Copy)]
enum Step {
  Done,
  Todo,
  /// Downloading, the share done.
  Going(Option<f32>),
  /// Nothing here makes it work: what the row says instead.
  Blocked,
}

/// `2m 5s left`, `40s left` at `rate` bytes a second, as the window writes a length ([compact]);
/// whole seconds, an estimate has no tenths.
fn left(done: u64, total: u64, rate: Option<f64>) -> Option<String> {
  let secs = (total.saturating_sub(done) as f64 / rate.filter(|r| *r > 0.0)?).ceil() as i64;
  let time = match secs {
    s if s < 10 => t!("{n}s", n = s),
    s => compact(s * 1000),
  };
  // Translators: a download's time left: "2m 5s left".
  Some(t!("{time} left", time))
}

impl Wavo {
  pub(super) fn permissions(&mut self, ui: &mut Ui) {
    let fs = FormStyle::plates(&ui.theme());
    // The step's circle alone, no tile under it.
    let fs = fs.with_tile(Style::new().w(px(22.0)).h(px(22.0)).center());
    let t = ui.theme();
    if let Sheet::Waits(since) = self.sheet {
      match SHEET_WAIT.checked_sub(ui.now().saturating_sub(since)).filter(|left| !left.is_zero()) {
        Some(left) => ui.request_frame_in(left),
        None => self.sheet = Sheet::Late,
      }
    }

    let page = Style::new().w(grow()).pads([6.0, PAGE_X, 18.0, PAGE_X]).gap(6.0);
    let fill = Style::new().w(grow()).h(grow());
    ui.id(("page", Tab::Permissions as u8)).form_scroll(&fs, fill, |ui| {
      ui.col(page, |ui| {
        let intro = t!("Hold a key, speak, let go — the text lands where you type.");
        let s = TextStyle::new(t.font(), t.secondary()).line_h(18.0);
        ui.col(Style::new().w(grow()).pads([0.0, 2.0, 8.0, 2.0]), |ui| ui.text(intro, s));
        let (needed, optional): (Vec<Row>, Vec<Row>) =
          self.permission_list().into_iter().partition(|r| r.needed);
        ui.form_section(&fs, "", |ui| {
          self.permission_rows(ui, &fs, needed);
          self.tray_row(ui, &fs);
          self.model_step(ui, &fs);
        });
        self.try_it(ui);
        if !optional.is_empty() {
          // The heading stands over the card's edge, as Try it's does.
          let t = ui.theme();
          ui.col(Style::new().w(grow()).pads([14.0, 2.0, 0.0, 2.0]), |ui| {
            ui.text(t!("Optional"), TextStyle::new(t.bold(), t.text()));
          });
          ui.form_section(&fs, "", |ui| self.permission_rows(ui, &fs, optional));
        }
      });
    });
  }

  /// The microphone, typing (Wavo's input method), pasting (Accessibility) and the other side of
  /// calls (System Audio) on macOS: Allowed, or Allow… while the system can still ask, else Open
  /// Settings…, its pane; Enable… for typing. Where the input method types, Accessibility is
  /// optional but for a single key as the shortcut; calls always are. A Mac account that isn't an
  /// administrator can't allow Accessibility, and the row says so.
  fn permission_list(&self) -> Vec<Row> {
    let a = self.access;
    let mac = cfg!(target_os = "macos");
    // A denied microphone or system audio is not asked again: only the system's pane changes it.
    let asks = |g: Grant| !matches!(g, Grant::Denied | Grant::Restricted);
    let mut rows = vec![Row {
      id: "allow-microphone",
      name: t!("Microphone").to_string(),
      why: MICROPHONE_WHY.to_string(),
      done: a.microphone == Grant::Granted,
      ask: Some(Ask::Pane(Pane::Microphone, asks(a.microphone))),
      needed: true,
    }];
    if mac && let Some(im) = a.input_method {
      let why = match (self.sheet, im) {
        (Sheet::Waits(_), InputMethod::Disabled) => TYPING_ALLOW,
        (Sheet::Late, InputMethod::Disabled) => TYPING_AGAIN,
        _ => TYPING_WHY,
      };
      rows.push(Row {
        id: "enable-typing",
        name: t!("Type into other apps").to_string(),
        why: why.to_string(),
        done: im == InputMethod::Ready,
        ask: Some(Ask::Typing),
        needed: true,
      });
    }

    if mac {
      let prompts = permissions::accessibility_prompts();
      let ask = Some(Ask::Pane(Pane::Accessibility, prompts));
      let lone = self.settings.single_key();
      rows.push(match a.input_method {
        None => {
          let (why, ask) = match (a.needs_admin, prompts) {
            (true, _) => (NO_ADMIN.to_string(), None),
            (false, true) => (PASTE_WHY.to_string(), ask),
            (false, false) => (PASTE_STEPS.to_string(), ask),
          };
          let name = t!("Paste into other apps").to_string();
          let done = a.accessibility;
          Row { id: "allow-paste", name, why, done, ask, needed: true }
        }
        Some(_) => {
          let why = if lone { ACCESSIBILITY_LONE } else { ACCESSIBILITY_WHY };
          let (why, ask) = match (a.needs_admin, prompts) {
            _ if a.accessibility => (why.to_string(), None),
            (true, _) => (NO_ADMIN_TYPING.to_string(), None),
            (false, true) => (why.to_string(), ask),
            (false, false) => (format!("{why} {ACCESSIBILITY_STEPS}"), ask),
          };
          let name = t!("Accessibility").to_string();
          let done = a.accessibility;
          Row { id: "allow-paste", name, why, done, ask, needed: lone }
        }
      });
      rows.push(Row {
        id: "allow-system-audio",
        name: t!("Hear the other side of calls").to_string(),
        why: SYSTEM_AUDIO_WHY.to_string(),
        done: a.system_audio == Grant::Granted,
        ask: Some(Ask::Pane(Pane::SystemAudio, asks(a.system_audio))),
        needed: false,
      });
    }

    rows
  }

  /// Something here waits for a click before dictations work: a permission needed, or a model to
  /// download. Its tab shows it. Not what only an administrator can allow, nor, with auto-paste
  /// off, what only puts the text into other apps.
  pub(super) fn permissions_wait(&self) -> bool {
    let lone = self.settings.single_key();
    let unused = |id| match id {
      "enable-typing" => !self.settings.auto_paste,
      "allow-paste" => !self.settings.auto_paste && !lone,
      _ => false,
    };
    let row = |r: &Row| r.needed && !r.done && r.ask.is_some() && !unused(r.id);
    self.permission_list().iter().any(row) || self.model_waits()
  }

  /// Nothing transcribes and no download is on its way.
  fn model_waits(&self) -> bool {
    if self.transcribes() {
      return false;
    }

    // Any of them: the first one here is used when none is chosen.
    !crate::engine::models().chain(self.customs()).any(|m| {
      let state = self.shell.download_state(m.name);
      matches!(state, Some(Download::Running { .. } | Download::Preparing))
    })
  }

  fn permission_rows(&mut self, ui: &mut Ui, fs: &FormStyle, rows: Vec<Row>) {
    let a = self.access;
    let mut first = true;
    for Row { id, name, why, done, ask, needed } in rows {
      let asked = matches!(self.sheet, Sheet::Waits(_));
      let waits = asked && matches!(a.input_method, Some(InputMethod::Disabled));
      let step = match (done, ask) {
        (true, _) => Step::Done,
        // macOS's sheet waits for the person.
        (false, Some(Ask::Typing)) if waits => Step::Going(None),
        (false, Some(_)) => Step::Todo,
        (false, None) if needed => Step::Blocked,
        (false, None) => Step::Todo,
      };
      let row = FormRow::new(name.as_str()).tile(move |ui: &mut Ui, _: TextStyle| status(ui, step));
      // Accessibility says what it is still for once allowed too: it was all the pasting before.
      let says = !done || id == "allow-paste" && a.input_method.is_some();
      let row = if says { row.caption(why.as_str()) } else { row };
      ui.form_row(fs, row, |ui| {
        let t = ui.theme();
        if done {
          ui.text(t!("Allowed"), TextStyle::new(t.font(), t.secondary()).nowrap());
          return;
        }

        let Some(ask) = ask else { return };

        // The first step needed stands out.
        let ui = if needed && std::mem::take(&mut first) {
          ui.button_style(&BorderedProminentButtonStyle)
        } else {
          ui
        };
        let label = match ask {
          Ask::Pane(_, true) => t!("Allow…"),
          Ask::Pane(_, false) => t!("Open Settings…"),
          Ask::Typing => t!("Enable…"),
        };
        if ui.id(id).button(label.as_str()).clicked {
          match ask {
            Ask::Pane(pane, _) => self.shell.allow(pane),
            Ask::Typing => {
              self.sheet = Sheet::Waits(ui.now());
              self.shell.enable_typing();
            }
          }
        }
      });
      if id == "allow-paste" && ask.is_some() && !done && self.unseen {
        self.restart_row(ui, fs);
      }
    }
  }

  /// Under Accessibility once the person is back from System Settings and it doesn't show: allowed
  /// there, it may show only to a Wavo started since.
  fn restart_row(&mut self, ui: &mut Ui, fs: &FormStyle) {
    let row = FormRow::new(t!("Already allowed it?")).tile(|_: &mut Ui, _: TextStyle| {});
    ui.form_row(fs, row.caption(RESTART_WHY.as_str()), |ui| {
      if ui.id("restart").button(t!("Restart Wavo")).clicked {
        self.shell.restart();
      }
    });
  }

  /// Where the desktop shows no tray icon (Linux without AppIndicator): the menu isn't there, so
  /// this window is the way in.
  fn tray_row(&mut self, ui: &mut Ui, fs: &FormStyle) {
    if self.shell.no_tray().is_none() {
      return;
    }

    let tile = |ui: &mut Ui, _: TextStyle| status(ui, Step::Blocked);
    let row = FormRow::new(t!("Tray icon")).tile(tile).caption(NO_TRAY.as_str());
    ui.id("no-tray").form_row(fs, row, |_| {});
  }

  /// The model dictations go to: on disk, downloading with how far, or the one to download; a
  /// file of its own the settings name, there.
  fn model_step(&mut self, ui: &mut Ui, fs: &FormStyle) {
    let chosen = self.chosen_model();
    // Not wavo's model being prepared, which is not among the ready ones meanwhile.
    let file = self.pick.other.clone().filter(|o| o.1 && chosen.is_none()).map(|o| o.0);
    let active = self.active().map(|f| f.0);
    let model: &'static ModelInfo = match (chosen, active) {
      (Some(m), _) => m,
      (None, Some(m)) => m,
      (None, None) => self.first_model(),
    };
    let here = file.is_some() || self.found.iter().any(|f| f.0.name == model.name);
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

    let (name, what) = match (file, self.settings.model.clone()) {
      (Some(file), Some(path)) => (file, path),
      _ => (pretty(model), format!("{} · {}", model_languages(model), size_text(model.size))),
    };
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
          ui.frame(px(90.0), None).progress(*k);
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
            .id("permissions-download")
            .button(label.as_str())
            .clicked
          {
            go = Some(true);
          }

          ui
        }
        false => ui,
      };
      if ui.id("permissions-change").button(t!("Change…").as_str()).clicked {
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

  /// "Try it": what to do, the key written in it, and the key's recorder beside, which changes it;
  /// what keeps the key from working; a field to dictate into, whose dictations stay out of the
  /// history ([crate::session::TextOutput::own]).
  fn try_it(&mut self, ui: &mut Ui) {
    let t = ui.theme();
    let s = TextStyle::new(t.font(), t.secondary());
    let hotkey = &self.settings.hotkey;
    let key = Hotkey::parse(hotkey).map_or_else(|_| hotkey.clone(), |h| h.label());
    let mark = self.shortcut_mark(Key::Dictate);
    ui.col(Style::new().w(grow()).pads([14.0, 2.0, 0.0, 2.0]).gap(8.0), |ui| {
      ui.text(t!("Try it"), TextStyle::new(t.bold(), t.text()));
      ui.row(Style::new().w(grow()).gap(8.0).align(Align::Start, Align::Center), |ui| {
        // Translators: Permissions' Try it; the key as the platform writes it: "⌥Space".
        let say = t!("Click the field, hold {key} and speak.", key);
        ui.col(Style::new().w(grow()), |ui| ui.id("try-say").text(say, s));
        self.shortcut(ui, Key::Dictate);
      });
      shortcut_note(ui, "shortcut-note", mark, TextStyle::new(t.font().size(12.0), t.secondary()));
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
    Step::Blocked => {
      ui.col(circle.bg(t.warning()), |ui| ui.icon(BANG.stroke(2.4), 13.0, [1.0; 4]));
    }
    Step::Going(k) => {
      let inks = (t.accent(), t.line());
      // Its ink 20 across, 2 wide.
      let draw = move |f: &mut Frame, r: Rect| {
        ring(f, Rect::new(r.x + 1.0, r.y + 1.0, r.w - 2.0, r.h - 2.0), 2.0, k, inks, false)
      };
      ui.canvas(Style::new().w(px(22.0)).h(px(22.0)), draw);
    }
  }
}

#[cfg(test)]
mod tests {
  use super::*;

  /// A download's time left as the window writes a length, in whole seconds; none without a rate.
  #[test]
  fn the_time_left_is_compact() {
    let after = |secs: u64| left(0, secs * 1000, Some(1000.0)).unwrap();
    assert_eq!(
      [after(3), after(40), after(125), after(720)],
      ["3s left", "40s left", "2m 5s left", "12m left"]
    );
    assert_eq!(left(0, 1000, None), None);
  }
}
