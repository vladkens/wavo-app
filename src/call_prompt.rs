// Copyright (c) vladkens | MIT License | https://github.com/vladkens/wavo-app

//! The call's notice: a card in an overlay over every app at Wavo's tray icon (under the menu
//! bar's, above the taskbar's), or at the screen edge the HUD isn't at where the OS gives no place
//! for the icon, which takes clicks but never the focus, so the call's app keeps it. A call's start
//! asks whether to record it (Record, Not Now, Never for This App) for [OFFER_FOR]; the end of the
//! call a recording saw counts down [STOP_IN] to its stop (Keep Recording, Stop Now). The app acts
//! on the answer and on the time running out ([crate::app]).

use std::time::Duration;

use nimbo::{
  Align, Anchor, App, BorderedProminentButtonStyle, Config, Rect, Shadow, Style, TextStyle, Ui,
  grow, t,
};

use crate::call_detect;
use crate::settings::HudPosition;

/// How long the question of a call's start shows: then it goes, recording nothing.
pub const OFFER_FOR: Duration = Duration::from_secs(30);
/// How long after the call's end the recording stops.
pub const STOP_IN: Duration = Duration::from_secs(15);

// Points.
const WIDTH: f32 = 440.0;
const HEIGHT: f32 = 104.0;
// Room for the card's shadow.
const MARGIN: f32 = 16.0;
const MS: Duration = Duration::from_millis(1);
const CARD: &str = "card";

/// What the notice asks.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum Ask {
  /// A call started in `app` (its id, [call_detect::Sample::app]): record it?
  Record(String),
  /// The call the recording saw ended: it stops in [STOP_IN].
  Stop,
}

impl Ask {
  /// Whether it still asks anything with a call `on` and a meeting `recording`: to record a call
  /// that goes on unrecorded, to stop a recording whose call ended.
  pub fn holds(&self, on: bool, recording: bool) -> bool {
    match self {
      Ask::Record(_) => on && !recording,
      Ask::Stop => !on && recording,
    }
  }
}

/// What the person chose; the time running out is Not Now for [Ask::Record], Stop Now for
/// [Ask::Stop].
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Answer {
  Record,
  NotNow,
  /// Never for this app: its calls ask nothing again.
  Never,
  Keep,
  Stop,
}

/// The overlay at the tray icon's frame `icon`, else at the edge the HUD at `hud` isn't at, hidden
/// until shown.
pub fn config(icon: Option<Rect>, hud: HudPosition) -> Config {
  let edge = match hud {
    HudPosition::Bottom => Anchor::Top(8.0),
    HudPosition::Top => Anchor::Bottom(44.0),
  };
  let anchor = icon.map_or(edge, Anchor::Icon);

  let cfg = Config::new(crate::INFO.name(), WIDTH + 2.0 * MARGIN, HEIGHT + 2.0 * MARGIN);
  crate::app_config(cfg.overlay(anchor).allows_hit_testing(true).hidden())
}

/// The notice of one [Ask]: what the person chooses goes to `chosen`.
pub struct Notice {
  ask: Ask,
  /// When the countdown of [Ask::Stop] began, on the view's clock.
  since: Option<Duration>,
  chosen: Box<dyn Fn(Answer)>,
}

impl Notice {
  pub fn new(ask: Ask, chosen: impl Fn(Answer) + 'static) -> Self {
    Self { ask, since: None, chosen: Box::new(chosen) }
  }
}

impl App for Notice {
  fn view(&mut self, ui: &mut Ui) {
    let left = match self.ask {
      Ask::Record(_) => None,
      Ask::Stop => {
        let since = *self.since.get_or_insert(ui.now());
        let left = STOP_IN.saturating_sub(ui.now().saturating_sub(since));
        // The next whole second, when the count changes.
        if !left.is_zero() {
          ui.request_frame_in(Duration::new(0, left.subsec_nanos()).max(MS));
        }

        Some(left.as_secs() + u64::from(left.subsec_nanos() > 0))
      }
    };

    if let Some(answer) = view(ui, &self.ask, left) {
      (self.chosen)(answer);
    }
  }
}

/// The card: what it asks, and its buttons along the bottom; `left` the seconds to the stop.
fn view(ui: &mut Ui, ask: &Ask, left: Option<u64>) -> Option<Answer> {
  let t = ui.theme();
  let (title, text) = match ask {
    Ask::Record(app) => {
      (t!("Call in {app}", app = call_detect::name(app)), t!("Record it as a meeting?").to_string())
    }
    Ask::Stop => (
      t!("The call ended").to_string(),
      t!("The recording stops in {n} s.", n = left.unwrap_or_default()),
    ),
  };

  let mut answer = None;
  let shadow = Shadow::new(4.0, 16.0, t.shadow());
  let card = Style::new()
    .w(grow())
    .h(grow())
    .pads([14.0, 16.0, 14.0, 16.0])
    .gap(4.0)
    .bg(t.dialog_fill())
    .border(1.0, t.line())
    .radius(14.0)
    .shadow(shadow);
  ui.col(Style::new().w(grow()).h(grow()).pad(MARGIN), |ui| {
    ui.id(CARD).col(card, |ui| {
      ui.text(&title, TextStyle::new(t.bold(), t.text()).line_limit(1));
      ui.text(&text, t.muted().line_limit(1));
      ui.spacer();
      let bar = Style::new().w(grow()).gap(8.0).align(Align::Start, Align::Center);
      ui.row(bar, |ui| {
        let mut button = |ui: &mut Ui, id, label: &str, then, primary| {
          let ui = if primary { ui.button_style(&BorderedProminentButtonStyle) } else { ui };
          if ui.id(id).button(label).clicked {
            answer = Some(then);
          }
        };

        match ask {
          Ask::Record(_) => {
            button(ui, "never", t!("Never for This App").as_str(), Answer::Never, false);
            ui.spacer();
            button(ui, "not-now", t!("Not Now").as_str(), Answer::NotNow, false);
            button(ui, "record", t!("Record").as_str(), Answer::Record, true);
          }
          Ask::Stop => {
            ui.spacer();
            button(ui, "keep", t!("Keep Recording").as_str(), Answer::Keep, false);
            button(ui, "stop", t!("Stop Now").as_str(), Answer::Stop, true);
          }
        }
      });
    });
  });

  answer
}

#[cfg(test)]
mod tests {
  use std::cell::RefCell;
  use std::path::PathBuf;
  use std::rc::Rc;

  use nimbo::{Appearance, Event, Harness, Id};

  use super::*;

  const ZOOM: &str = "/Applications/zoom.us.app";

  /// The notice of `ask` in `appearance`, and what the person chose in it.
  fn notice(ask: Ask, appearance: Appearance) -> (Harness<Notice>, Rc<RefCell<Vec<Answer>>>) {
    let answers = Rc::new(RefCell::new(Vec::new()));
    let chosen = answers.clone();
    let n = Notice::new(ask, move |a| chosen.borrow_mut().push(a));
    let mut h = Harness::new(n, config(None, HudPosition::Bottom).size(), 2.0);
    crate::testing::shots_locale(&mut h);
    h.set_transparent(true);
    h.event(Event::Appearance(appearance));
    h.render();
    (h, answers)
  }

  #[test]
  fn a_call_asks_with_its_apps_name() {
    for (id, answer) in
      [("never", Answer::Never), ("not-now", Answer::NotNow), ("record", Answer::Record)]
    {
      let (mut h, answers) = notice(Ask::Record(ZOOM.into()), Appearance::LIGHT);
      let tree = h.a11y();
      for shown in ["\"Call in zoom.us\"", "\"Record it as a meeting?\"", "\"Never for This App\""]
      {
        assert!(tree.contains(shown), "{shown} in\n{tree}");
      }

      assert!(h.click_id(Id::of(id)), "{id}");
      assert_eq!(*answers.borrow(), [answer], "{id}");
    }
  }

  /// The question to record goes with its call, unanswered, or once a meeting records; the
  /// countdown, with a call back or the recording stopped.
  #[test]
  fn a_question_holds_while_its_call_does() {
    let record = Ask::Record(ZOOM.into());
    assert!(record.holds(true, false));
    assert!(!record.holds(false, false), "the call ended unanswered");
    assert!(!record.holds(true, true), "recorded by hand");
    assert!(Ask::Stop.holds(false, true));
    assert!(!Ask::Stop.holds(true, true), "a call back");
    assert!(!Ask::Stop.holds(false, false), "stopped by hand");
  }

  /// The end counts the seconds down, a frame asked for at each; Keep Recording and Stop Now.
  #[test]
  fn the_end_counts_down_to_the_stop() {
    let (mut h, answers) = notice(Ask::Stop, Appearance::LIGHT);
    assert!(h.a11y().contains("\"The recording stops in 15 s.\""), "{}", h.a11y());
    h.advance(Duration::from_millis(4200));
    h.render();
    assert!(h.a11y().contains("\"The recording stops in 11 s.\""), "{}", h.a11y());
    h.advance(STOP_IN);
    h.render();
    assert!(h.a11y().contains("\"The recording stops in 0 s.\""), "{}", h.a11y());
    assert!(answers.borrow().is_empty(), "the app stops it, not the view");

    for (id, answer) in [("keep", Answer::Keep), ("stop", Answer::Stop)] {
      let (mut h, answers) = notice(Ask::Stop, Appearance::LIGHT);
      assert!(h.click_id(Id::of(id)), "{id}");
      assert_eq!(*answers.borrow(), [answer], "{id}");
    }
  }

  /// Both cards' buttons fit inside them in every language, beside the longest app name's title.
  #[test]
  fn the_buttons_fit_in_every_language() {
    let long = "/Applications/Microsoft Teams (work or school).app";
    for ask in [Ask::Record(long.into()), Ask::Stop] {
      let (mut h, _) = notice(ask.clone(), Appearance::LIGHT);
      for (tag, _) in crate::LANGUAGES {
        h.set_locale(nimbo::Locale::Tag(tag), crate::LOCALES);
        h.frame();
        let card = h.rect(Id::of(CARD)).unwrap();
        let ids: &[&str] = match ask {
          Ask::Record(_) => &["never", "not-now", "record"],
          Ask::Stop => &["keep", "stop"],
        };
        let rects: Vec<_> = ids.iter().map(|id| h.rect(Id::of(*id)).unwrap()).collect();
        let (first, last) = (rects[0], rects[rects.len() - 1]);
        let inside = first.x >= card.x + 15.0 && last.x + last.w <= card.x + card.w - 15.0;
        assert!(inside, "{tag} {ask:?}: {rects:?} in {card:?}");
        assert!(rects.windows(2).all(|w| w[0].x + w[0].w < w[1].x), "{tag} {ask:?}: {rects:?}");
      }
    }
  }

  /// The overlay is at the tray icon wherever the HUD is; with no frame for the icon, at the top
  /// under the HUD at the bottom, and at the bottom under it at the top.
  #[test]
  fn the_notice_goes_to_the_icon_else_clear_of_the_hud() {
    let icon = Rect::new(1200.0, 0.0, 30.0, 24.0);
    for hud in [HudPosition::Bottom, HudPosition::Top] {
      assert_eq!(config(Some(icon), hud).get_overlay(), Some(Anchor::Icon(icon)));
    }

    assert_eq!(config(None, HudPosition::Bottom).get_overlay(), Some(Anchor::Top(8.0)));
    assert_eq!(config(None, HudPosition::Top).get_overlay(), Some(Anchor::Bottom(44.0)));
  }

  /// Shots of both asks in both looks into `WAVO_SHOTS`, a long app name's never cut.
  #[test]
  fn shots() {
    let dir = std::env::var_os("WAVO_SHOTS").map(PathBuf::from);
    let asks = [
      ("record", Ask::Record(ZOOM.into())),
      ("record-long", Ask::Record("/Applications/Microsoft Teams.app".into())),
      ("stop", Ask::Stop),
    ];
    for (look, appearance) in [("light", Appearance::LIGHT), ("dark", Appearance::DARK)] {
      for (name, ask) in &asks {
        let (mut h, _) = notice(ask.clone(), appearance);
        let corner = h.render().pixel(2.0, 2.0);
        assert_eq!(corner[3], 0, "{name} {look}: the margin is clear");
        if let Some(dir) = &dir {
          std::fs::create_dir_all(dir).unwrap();
          h.shot(&dir.join(format!("call-{name}-{look}.png"))).unwrap();
        }
      }
    }
  }
}
