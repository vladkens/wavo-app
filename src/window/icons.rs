// Copyright (c) vladkens | MIT License | https://github.com/vladkens/wavo-app

//! The window's icon buttons, one size everywhere: the bars' (the gear, Play, Copy, ⋯), the ⋯
//! under each list, the Models rows' (download, its ring, Use, In Use, ⋯). Their glyphs are
//! [ICON] across and stroked [STROKE]: nimbo's circles drawn as rings on the device's pixels,
//! its other icons at the same scale, so a gear reads as heavy as the ⋯ beside it.

use nimbo::{
  Button, ButtonConfiguration, ButtonStyle, Color, ControlSize, Frame, Icon, Id, Point, Quad, Rect,
  Response, Style, TextStyle, Ui, alpha, mix, px, t,
};

/// A glyph's box, and its circles' ink across. The reference is the pop-up button's ⇕ disc
/// beside the Models search, 20 across (nimbo's control height, 24, less 4); a ring in the text's
/// ink reads larger than that pale disc, and the Models rows' 20-point rings read too big
/// beside it, so a ring is 18.
pub(super) const ICON: f32 = 18.0;
/// Every glyph's stroke: 3 pixels at 2×.
pub(super) const STROKE: f32 = 1.5;
/// nimbo's circles' ink across in its 24-point view box: its icons are drawn at [ICON] over
/// this.
const NIMBO_CIRCLE: f32 = 20.0;
/// The keyboard focus's ring round a glyph: nimbo's.
const RING: f32 = 3.0;

/// Draws `icon` in `r`, centred, its circle [ICON] across: [Icon::MORE] and [Icon::CIRCLE] as a
/// ring with its edges on the device's pixels (and the ⋯'s dots on them), any other nimbo icon
/// at their scale, a stroked one [STROKE] wide.
pub(super) fn draw(f: &mut Frame, r: Rect, icon: Icon, ink: Color) {
  let c = centre(f, r);
  if icon == Icon::MORE || icon == Icon::CIRCLE {
    circle(f, c, ink);
  }

  if icon == Icon::MORE {
    let gap = (ICON / 4.0 * 2.0).round() / 2.0;
    for k in [-1.0, 0.0, 1.0] {
      f.rect(Rect::new(c.x + k * gap - 1.0, c.y - 1.0, 2.0, 2.0), ink, 1.0);
    }
  }

  if icon == Icon::MORE || icon == Icon::CIRCLE {
    return;
  }

  let side = 24.0 * ICON / NIMBO_CIRCLE;
  let icon = icon.stroke(STROKE * 24.0 / side);
  icon.draw(f, Rect::new(c.x - side / 2.0, c.y - side / 2.0, side, side), ink);
}

/// The middle of `r` on the device's pixel grid: a ring an even number of pixels across has its
/// edges on whole pixels round it.
pub(super) fn centre(f: &Frame, r: Rect) -> Point {
  let k = f.scale();
  let snap = |v: f32| (v * k).round() / k;
  Point::new(snap(r.x + r.w / 2.0), snap(r.y + r.h / 2.0))
}

/// A ring [ICON] across round `c`, [STROKE] wide inside it.
pub(super) fn circle(f: &mut Frame, c: Point, ink: Color) {
  let r = Rect::new(c.x - ICON / 2.0, c.y - ICON / 2.0, ICON, ICON);
  f.quad(Quad::new(r, [0.0; 4]).radius(ICON / 2.0).border(STROKE, ink));
}

/// A glyph's box, [ICON] square, keyed `id.key("glyph")` as an icon button's (what the tests
/// measure), `draw`n in it; the pointer goes through it to the button.
pub(super) fn glyph(ui: &mut Ui, id: Id, draw: impl Fn(&mut Frame, Rect) + 'static) {
  let ui = ui.with_id(id.key("glyph")).allows_hit_testing(false);
  ui.canvas(Style::new().w(px(ICON)).h(px(ICON)), draw);
}

/// nimbo's borderless icon button ([Ui::icon_button]) with its glyph [ICON] across: a tile of
/// the control size, filled only under the pointer, the glyph muted until then and in the text's
/// ink while held, faded when disabled; ringed round the glyph when the keyboard focuses it. The
/// glyph's box is keyed `id.key("glyph")`.
struct Tile;

impl ButtonStyle for Tile {
  fn make_body(&self, ui: &mut Ui<'_>, mut c: ButtonConfiguration<'_>) {
    let (t, id) = (ui.theme(), c.id());
    let z = t.sizes();
    let h = match ui.environment_value::<ControlSize>() {
      ControlSize::Small => z.small_h(),
      ControlSize::Large => z.control_h() + 8.0,
      _ => z.control_h(),
    };

    let (down, on) = (c.is_pressed(), c.is_enabled());
    let hot = ui.hot(id, c.is_hovered());
    let ghost = t.ghost();
    let bg = if down { t.hover() } else { alpha(ghost, ghost[3] * hot) };
    let ink = mix(t.secondary(), t.text(), if down { 1.0 } else { hot });
    // Faded toward the ground, as nimbo fades a canvas: strokes stay opaque where they meet.
    let ink = if on { ink } else { mix(t.bg(), ink, t.disabled()) };
    let ring = if ui.focus_visible(id) { t.focus() } else { [0.0; 4] };
    let pad = ((h - ICON) / 2.0).clamp(0.0, RING + 1.0);
    let tile = Style::new().w(px(h)).h(px(h)).radius(t.radius()).bg(bg).center();
    let mark = Style::new().pad(pad).radius(t.radius()).border(RING, ring).center();
    let (label, glyph) = (TextStyle::new(t.font(), ink), Style::new().w(px(ICON)).h(px(ICON)));
    ui.row(tile.tab_focusable_quiet(), |ui| {
      ui.row(mark, |ui| {
        let ui = ui.with_id(id.key("glyph")).allows_hit_testing(false);
        ui.row(glyph, |ui| c.label(ui, label))
      })
    });
  }
}

/// An icon button in the window's one size ([Tile]), under the id, name and tip set for it:
/// `icon` drawn by [draw] in the button's ink.
pub(super) fn icon_button(ui: &mut Ui, icon: Icon) -> Response {
  badged_button(ui, icon, false)
}

/// [icon_button], with a red dot at its glyph's top right corner while `badge`: something
/// behind it waits for the person, as an update does behind Chrome's menu.
pub(super) fn badged_button(ui: &mut Ui, icon: Icon, badge: bool) -> Response {
  let label = move |ui: &mut Ui, s: TextStyle| {
    let (ink, t) = (s.get_color(), ui.theme());
    let (red, ground) = (t.danger(), t.panel());
    ui.canvas(Style::new().w(px(ICON)).h(px(ICON)), move |f, r| {
      draw(f, r, icon, ink);
      if badge {
        // Over the glyph's lines, which a layer draws after its quads.
        f.layer();
        dot(f, Point::new(r.x + r.w - DOT / 2.0, r.y + DOT / 2.0), red, ground);
      }
    });
  };
  Button::new(label).show(ui.button_style(&Tile))
}

/// The badge's dot across, and the gap cut round it out of the glyph.
const DOT: f32 = 7.0;
const DOT_GAP: f32 = 1.5;

/// A dot [DOT] across round `c` in `ink`, on a ring of the `ground` [DOT_GAP] wide.
fn dot(f: &mut Frame, c: Point, ink: Color, ground: Color) {
  let disc = |side: f32, fill: Color| {
    let r = Rect::new(c.x - side / 2.0, c.y - side / 2.0, side, side);
    Quad::new(r, fill).radius(side / 2.0)
  };
  f.quad(disc(DOT + 2.0 * DOT_GAP, ground));
  f.quad(disc(DOT, ink));
}

/// A ⋯ that opens a menu, named "More" with no tip: what it is shows. Where its menu opens,
/// under it, when it was clicked.
pub(super) fn more_button(ui: &mut Ui, id: Id) -> Option<Point> {
  let ui = ui.control_size(ControlSize::Large).a11y_label(&t!("More"));
  let r = icon_button(ui.with_id(id), Icon::MORE);
  r.clicked.then(|| ui.rect(r.id)).flatten().map(|b| Point::new(b.x, b.y + b.h + 4.0))
}
