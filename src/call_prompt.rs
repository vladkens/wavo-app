// Copyright (c) vladkens | MIT License | https://github.com/vladkens/wavo-app

//! The call's notice: a card in an overlay over every app at Wavo's tray icon (under the menu
//! bar's, above the taskbar's), or at the screen edge the HUD isn't at where the OS gives no place
//! for the icon, which takes clicks but never the focus, so the call's app keeps it. A call's start
//! asks whether to record it (Record, Not Now, Never for This App) for [OFFER_FOR]; the end of the
//! call a recording saw counts down [STOP_IN] to its stop (Keep Recording, Stop Now). The app acts
//! on the answer and on the time running out ([crate::app]).

use std::time::Duration;

use nimbo::{
  Align, Anchor, App, BorderedProminentButtonStyle, Button, ButtonConfiguration, ButtonStyle,
  Color, Config, Float, Icon, Id, Point, Rect, Shadow, Style, TextStyle, Ui, UnitPoint, Weight,
  alpha, grow, mix, px, rgb, t,
};

use crate::call_detect;
use crate::settings::HudPosition;

/// How long the question of a call's start shows: then it goes, recording nothing.
pub const OFFER_FOR: Duration = Duration::from_secs(30);
/// How long after the call's end the recording stops.
pub const STOP_IN: Duration = Duration::from_secs(15);

// Points: the card's width and height.
const WIDTH: f32 = 340.0;
const HEIGHT: f32 = 102.0;
// Room for the card's shadow.
const MARGIN: f32 = 16.0;
// Over a card at the tray icon, its arrow's tip a point under the icon (the window touches it),
// then the arrow.
const TIP: f32 = 1.0;
const ARROW: f32 = 9.0;
// The card's padding, a notification banner's and the callout's.
const BOX_PAD: f32 = 16.0;
// The close button's size, and its middle in from the card's top-right corner: on the arc of the
// callout's 16-point corner, 16 (1 - 1/√2) in.
const CLOSE_D: f32 = 18.0;
const CLOSE_IN: f32 = 4.7;
// The × in it, and its stroke.
const CROSS: f32 = 7.0;
const CROSS_W: f32 = 1.5;
// Never for This App's padding beside its text, its hover's fill out past the text.
const NEVER_PAD: f32 = 6.0;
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
  /// The card closed: Not Now to a call's start; at its end, the countdown still stops the
  /// recording, out of sight.
  Close,
  Keep,
  Stop,
}

/// The overlay at the tray icon's frame `icon`, its arrow at it, else at the edge the HUD at `hud`
/// isn't at, hidden until shown.
pub fn config(icon: Option<Rect>, hud: HudPosition) -> Config {
  let edge = match hud {
    HudPosition::Bottom => Anchor::Top(8.0),
    HudPosition::Top => Anchor::Bottom(44.0),
  };
  let anchor = icon.map_or(edge, Anchor::Icon);
  let top = if icon.is_some() { TIP + ARROW } else { MARGIN };

  let cfg = Config::new(crate::INFO.name(), WIDTH + 2.0 * MARGIN, HEIGHT + top + MARGIN);
  crate::app_config(cfg.overlay(anchor).allows_hit_testing(true).hidden())
}

/// The notice of one [Ask]: what the person chooses goes to `chosen`.
pub struct Notice {
  ask: Ask,
  /// Placed at the tray icon: the room for the arrow stays once it is dragged away.
  at_icon: bool,
  /// When the countdown of [Ask::Stop] began, on the view's clock.
  since: Option<Duration>,
  chosen: Box<dyn Fn(Answer)>,
}

impl Notice {
  /// The notice of `ask`, its window placed at the tray icon if `at_icon` ([config]).
  pub fn new(ask: Ask, at_icon: bool, chosen: impl Fn(Answer) + 'static) -> Self {
    Self { ask, at_icon, since: None, chosen: Box::new(chosen) }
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

    if let Some(answer) = view(ui, &self.ask, self.at_icon, left) {
      (self.chosen)(answer);
    }
  }
}

/// The card: what it asks, and its buttons along the bottom; `left` the seconds to the stop. It
/// points at the tray icon `at_icon` until dragged away, the close button at its corner while the
/// pointer is over it.
fn view(ui: &mut Ui, ask: &Ask, at_icon: bool, left: Option<u64>) -> Option<Answer> {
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
  // The arrow's tip under the tray icon's middle while the window is placed under it.
  let tip = ui.tray_icon().filter(|i| i.y + i.h <= 1.0).map(|i| Point::new(i.x + i.w / 2.0, 0.0));
  let top = match (at_icon, tip) {
    (true, Some(_)) => TIP,
    (true, None) => TIP + ARROW,
    (false, _) => MARGIN,
  };
  let bold = TextStyle::new(t.font().weight(Weight::Semibold), t.text()).line_limit(1);
  let body = TextStyle::new(t.font(), t.text()).line_limit(1);
  let shown = ui.hovered(Id::of(CARD)) || ui.hovered(Id::of("close"));
  ui.col(Style::new().w(grow()).h(grow()).pads([top, MARGIN, MARGIN, MARGIN]), |ui| {
    // The card moves the window, its buttons aside: a notice dragged off its icon stays put.
    ui.id(CARD).drags_window().callout(tip, |ui| {
      ui.col(Style::new().w(px(WIDTH - 2.0 * BOX_PAD)).gap(2.0), |ui| {
        ui.text(&title, bold);
        ui.text(&text, body);
      });

      let bar = Style::new().w(grow()).gap(8.0).align(Align::Start, Align::Center);
      ui.row(bar, |ui| {
        let mut button =
          |ui: &mut Ui, id, label: &str, then, style: Option<&'static dyn ButtonStyle>| {
            let ui = match style {
              Some(style) => ui.button_style(style),
              None => ui,
            };
            if ui.id(id).button(label).clicked {
              answer = Some(then);
            }
          };

        match ask {
          Ask::Record(_) => {
            // The rare answer, quiet, in what the buttons leave, its text under the title's.
            let quiet = Style::new().w(grow()).min_w(0.0).h(px(24.0));
            ui.col(quiet, |ui| {
              let never = t!("Never for This App");
              let at = Float::parent().attach(UnitPoint::LEADING).anchor(UnitPoint::LEADING);
              let ui = ui.float(at.offset(-NEVER_PAD, 0.0));
              button(ui, "never", never.as_str(), Answer::Never, Some(&Quiet));
            });
            button(ui, "not-now", t!("Not Now").as_str(), Answer::NotNow, None);
            let record = t!("Record");
            let prominent = Some(&BorderedProminentButtonStyle as &dyn ButtonStyle);
            button(ui, "record", record.as_str(), Answer::Record, prominent);
          }
          Ask::Stop => {
            ui.spacer();
            button(ui, "keep", t!("Keep Recording").as_str(), Answer::Keep, None);
            let stop = t!("Stop Now");
            let prominent = Some(&BorderedProminentButtonStyle as &dyn ButtonStyle);
            button(ui, "stop", stop.as_str(), Answer::Stop, prominent);
          }
        }
      });

      // The close button over the card's top-right corner, where a Mac puts the ones of cards.
      let at = UnitPoint::TOP_TRAILING;
      let corner = Float::parent().attach(at).anchor(UnitPoint::CENTER).offset(-CLOSE_IN, CLOSE_IN);
      let style: &'static dyn ButtonStyle = if shown { &Corner } else { &Hidden };
      let close = Button::new("").icon(CLOSE);
      if close.show(ui.float(corner).button_style(style).id("close")).clicked {
        answer = Some(Answer::Close);
      }
    });
  });

  answer
}

/// A thin ×: closes the card, deciding nothing.
const CLOSE: Icon = Icon::new("M7 7l10 10M17 7 7 17").label(t!("Close"));

/// The secondary label's colour at full strength, AppKit's: the ×'s.
const fn cross(dark: bool) -> Color {
  if dark { rgb(0xaeaeb2) } else { rgb(0x6e6e73) }
}

/// The close button's look, a notification banner's: a disc of the card's material, its edge and
/// a soft shadow, darker held, a thin round-capped × in it.
struct Corner;

impl ButtonStyle for Corner {
  fn make_body(&self, ui: &mut Ui<'_>, c: ButtonConfiguration<'_>) {
    let t = ui.theme();
    let bg = if c.is_pressed() { mix(t.menu(), [0.0, 0.0, 0.0, 1.0], 0.08) } else { t.menu() };
    let disc = Style::new()
      .w(px(CLOSE_D))
      .h(px(CLOSE_D))
      .radius(CLOSE_D / 2.0)
      .bg(bg)
      .border(1.0, t.menu_line())
      .shadow(Shadow::new(1.0, 3.0, t.shadow()));
    let ink = cross(t.scheme().is_dark());
    // The path's 10 units of the view box's 24 at the ×'s size.
    let side = CROSS * 24.0 / 10.0;
    let icon = CLOSE.stroke(CROSS_W * 24.0 / side);
    ui.canvas(disc, move |f, r| {
      let at = Rect::new(r.x + (r.w - side) / 2.0, r.y + (r.h - side) / 2.0, side, side);
      icon.draw(f, at, ink);
    });
  }
}

/// The close button while the pointer is off the card: there for assistive technology and its
/// place, drawing nothing.
struct Hidden;

impl ButtonStyle for Hidden {
  fn make_body(&self, ui: &mut Ui<'_>, _: ButtonConfiguration<'_>) {
    ui.el(Style::new().w(px(CLOSE_D)).h(px(CLOSE_D)));
  }
}

/// Never for This App's look: a borderless button in the secondary text, a little smaller, a
/// faint rounded fill under the pointer.
struct Quiet;

impl ButtonStyle for Quiet {
  fn make_body(&self, ui: &mut Ui<'_>, mut c: ButtonConfiguration<'_>) {
    let t = ui.theme();
    let shade = if t.scheme().is_dark() { alpha(rgb(0xffffff), 0.10) } else { alpha(rgb(0), 0.06) };
    let bg = if c.is_hovered() || c.is_pressed() { shade } else { alpha(shade, 0.0) };
    let s = TextStyle::new(t.font().size(12.0), t.secondary()).line_limit(1);
    let frame = Style::new().h(px(24.0)).pad_xy(NEVER_PAD, 0.0).radius(6.0).bg(bg);
    ui.row(frame.align(Align::Start, Align::Center), |ui| c.label(ui, s));
  }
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
    at_icon(ask, appearance, None)
  }

  /// The notice placed under a 24-point menu bar's tray icon `icon` points from the window's left
  /// edge, as macOS places it (right under the bar); `None`, at a screen edge.
  fn at_icon(
    ask: Ask,
    appearance: Appearance,
    icon: Option<f32>,
  ) -> (Harness<Notice>, Rc<RefCell<Vec<Answer>>>) {
    let answers = Rc::new(RefCell::new(Vec::new()));
    let chosen = answers.clone();
    let n = Notice::new(ask, icon.is_some(), move |a| chosen.borrow_mut().push(a));
    let frame = icon.map(|x| Rect::new(x, -24.0, 22.0, 24.0));
    let mut h = Harness::new(n, config(frame, HudPosition::Bottom).size(), 2.0);
    crate::testing::shots_locale(&mut h);
    h.set_transparent(true);
    h.set_tray_icon(frame);
    h.event(Event::Appearance(appearance));
    h.render();
    h.render();
    (h, answers)
  }

  #[test]
  fn a_call_asks_with_its_apps_name() {
    let answers = [
      ("never", Answer::Never),
      ("not-now", Answer::NotNow),
      ("record", Answer::Record),
      ("close", Answer::Close),
    ];
    for (id, answer) in answers {
      let (mut h, answers) = notice(Ask::Record(ZOOM.into()), Appearance::LIGHT);
      let tree = h.a11y();
      let named = ["\"Call in zoom.us\"", "\"Record it as a meeting?\"", "\"Never for This App\""];
      for shown in named.into_iter().chain(["\"Close\""]) {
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

    for (id, answer) in [("keep", Answer::Keep), ("stop", Answer::Stop), ("close", Answer::Close)] {
      let (mut h, answers) = notice(Ask::Stop, Appearance::LIGHT);
      assert!(h.click_id(Id::of(id)), "{id}");
      assert_eq!(*answers.borrow(), [answer], "{id}");
    }
  }

  /// Both cards' buttons fit inside them in every language, on one line, the close button on the
  /// card's corner.
  #[test]
  fn the_buttons_fit_in_every_language() {
    let long = "/Applications/Microsoft Teams (work or school).app";
    for ask in [Ask::Record(long.into()), Ask::Stop] {
      let (mut h, _) = at_icon(ask.clone(), Appearance::LIGHT, Some(200.0));
      for (tag, _) in crate::LANGUAGES {
        h.set_locale(nimbo::Locale::Tag(tag), crate::LOCALES);
        h.frame();
        let card = h.rect(Id::of(CARD)).unwrap();
        assert!(card.x + card.w <= WIDTH + MARGIN + 0.5, "{tag} {ask:?}: {card:?} wider");
        let close = h.rect(Id::of("close")).unwrap();
        let mid = (card.x + card.w - close.x - close.w / 2.0, close.y + close.h / 2.0 - card.y);
        let off = (mid.0 - CLOSE_IN).abs().max((mid.1 - CLOSE_IN).abs());
        // On a whole pixel at 2x.
        assert!(off <= 0.25, "{tag} {ask:?}: {close:?} at {card:?}'s corner");
        let ids: &[&str] = match ask {
          Ask::Record(_) => &["never", "not-now", "record"],
          Ask::Stop => &["keep", "stop"],
        };
        let rects: Vec<_> = ids.iter().map(|id| h.rect(Id::of(*id)).unwrap()).collect();
        let (first, last) = (rects[0], rects[rects.len() - 1]);
        // Never for This App on one line, its text under the title's, its fill out past it.
        let left = match ask {
          Ask::Record(_) => {
            assert_eq!(first.h, 24.0, "{tag}: Never for This App on one line");
            first.x + NEVER_PAD == card.x + BOX_PAD
          }
          Ask::Stop => first.x >= card.x + BOX_PAD,
        };
        let inside = left && last.x + last.w <= card.x + card.w - BOX_PAD;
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

  /// At the tray icon the card's arrow comes out of its top under the icon's middle, the window
  /// as tall as the card and the arrow; at a screen edge, no arrow.
  #[test]
  fn the_card_points_at_the_tray_icon() {
    for x in [60.0, 300.0] {
      let (mut h, _) = at_icon(Ask::Record(ZOOM.into()), Appearance::DARK, Some(x));
      let card = h.rect(Id::of(CARD)).unwrap();
      assert!(h.rect(Id::of(CARD).key("arrow")).is_some(), "{x}: no arrow");
      assert_eq!(card.y, TIP + ARROW, "{x}: {card:?}");
      assert!(card.y + card.h + MARGIN <= h.size().h, "{x}: {card:?}");
      let img = h.render();
      let fill = img.pixel(card.x + 40.0, card.y + card.h - 4.0);
      for v in [1.5, 4.0, 6.5] {
        assert_eq!(img.pixel(x + 11.0, card.y - v), fill, "{x}: the arrow at {v}");
      }
    }

    // Dragged off the icon (the window no longer at it): no arrow, the card where it was.
    let (mut h, _) = at_icon(Ask::Stop, Appearance::DARK, Some(200.0));
    h.set_tray_icon(None);
    h.frame();
    assert!(h.rect(Id::of(CARD).key("arrow")).is_none(), "dragged away");
    assert_eq!(h.rect(Id::of(CARD)).unwrap().y, TIP + ARROW, "the card stays");

    let (h, _) = notice(Ask::Stop, Appearance::DARK);
    assert!(h.rect(Id::of(CARD).key("arrow")).is_none());
    assert_eq!(h.rect(Id::of(CARD)).unwrap().y, MARGIN);
  }

  /// The card drags its window, its buttons and the close button are clicked; the close button
  /// shows while the pointer is over the card, as a notification banner's.
  #[test]
  fn the_card_drags_and_shows_its_close_button_under_the_pointer() {
    let (mut h, _) = at_icon(Ask::Record(ZOOM.into()), Appearance::LIGHT, Some(200.0));
    let (card, record) = (h.rect(Id::of(CARD)).unwrap(), h.rect(Id::of("record")).unwrap());
    let close = h.rect(Id::of("close")).unwrap();
    let (cx, cy) = (close.x + close.w / 2.0, close.y + close.h / 2.0);
    let away = h.render().pixel(cx, cy);
    h.move_to(card.x + card.w / 2.0, card.y + 20.0);
    h.frame();
    assert!(h.drags_window(card.x + card.w / 2.0, card.y + 20.0), "the card drags");
    assert!(!h.drags_window(record.x + 5.0, record.y + 5.0), "Record is clicked");
    assert!(!h.drags_window(cx, cy), "the close button is clicked");
    assert_ne!(h.render().pixel(cx, cy), away, "the close button shows");
    h.leave();
    h.frame();
    assert_eq!(h.render().pixel(cx, cy), away, "and goes");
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
        let (mut h, _) = at_icon(ask.clone(), appearance, Some(250.0));
        let size = h.size();
        let shot = h.render();
        assert_eq!(shot.pixel(2.0, 2.0)[3], 0, "{name} {look}: the margin is clear");
        // The shadow fades out before the window's sides and bottom: no hard edge where it ends.
        let bottom = (0..size.w as u32).map(|x| (x as f32 + 0.5, size.h - 0.5));
        let sides =
          (0..size.h as u32).flat_map(|y| [(0.5, y as f32 + 0.5), (size.w - 0.5, y as f32 + 0.5)]);
        for (x, y) in bottom.chain(sides) {
          assert!(shot.pixel(x, y)[3] <= 2, "{name} {look}: the shadow cut at {x}, {y}");
        }
        if let Some(dir) = &dir {
          std::fs::create_dir_all(dir).unwrap();
          h.shot(&dir.join(format!("call-{name}-{look}.png"))).unwrap();
        }

        // The pointer over the card: its close button at the corner.
        let card = h.rect(Id::of(CARD)).unwrap();
        h.move_to(card.x + card.w / 2.0, card.y + 20.0);
        h.frame();
        if let Some(dir) = &dir {
          h.shot(&dir.join(format!("call-{name}-{look}-hover.png"))).unwrap();
        }
      }
    }
  }
}
