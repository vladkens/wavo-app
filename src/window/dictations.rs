// Copyright (c) vladkens | MIT License | https://github.com/vladkens/wavo-app

//! The dictations: the sidebar's list by day, searched, a line each, with what all of them come
//! to under it; the one selected at the right with its whole text, Play, Copy and its menu, or
//! several selected with what can be done to all of them. A row's menu and the ⋯ menu have the
//! same items; the list's own (Export, Import, Delete All) are under the list.

use std::collections::HashSet;
use std::fs;
use std::ops::Range;
use std::path::{Path, PathBuf};
use std::rc::Rc;
use std::sync::mpsc::{self, Receiver, TryRecvError};
use std::time::Duration;

use nimbo::{
  Align, AttributedString, Attributes, Button, ButtonRole, CMD, Color, ControlSize, FileDialog,
  Icon, Id, IntoText, Item, Key, List, ListConfiguration, ListStyle, Menu, NamedKey, Point, Rect,
  Selection, Style, TextAlignment, TextField, TextStyle, ToolbarItemPlacement, Ui, UnitPoint,
  Weight, alpha, grow, open, px, t, tn,
};
use tracing::warn;
use wavo::hub::ModelInfo;

use super::icons::{icon_button, more_button};
use super::models::{self, Export, Import, Transfer, size_text};
use super::{Ask, Delete, INSET, PAGE_X, ROW_X, Wavo};
use crate::audio::Playback;
use crate::engine;
use crate::history::{DB_FILE, Entry, History, Local, RECORDINGS_DIR, fold, local_time, now_ms};
use crate::session::{DELETE_WAITS, Request, label};
use crate::transfer::Imported;

/// How long a search waits for the typing to stop.
const SEARCH_WAIT: Duration = Duration::from_millis(150);
/// How long a note about the whole list stands under it.
const NOTE_TIME: Duration = Duration::from_secs(6);
/// How long an export's or an import's end stays under the list.
const ENDED_TIME: Duration = Duration::from_secs(12);
/// How long a Copy button shows its check.
pub(super) const COPIED_TIME: Duration = Duration::from_millis(1500);
pub(super) const LIST: &str = "dictations";
pub(super) const SEARCH: &str = "dictation-search";
const TEXT: &str = "dictation-text";
/// Pages over pages: several selected.
pub(super) const STACK: Icon = Icon::new(
  "M7 4.5h10M5.5 7.5h13M5 10.5h14a1 1 0 0 1 1 1v7a1 1 0 0 1-1 1H5a1 1 0 0 1-1-1v-7a1 1 0 0 1 1-1",
)
.symbol("square.stack");

/// A calendar day: year, month, day.
pub(super) type Day = (i32, u32, u32);

/// Which file panel is open.
#[derive(Clone, Copy)]
pub enum Panel {
  Export,
  Import,
}

#[derive(Default)]
pub(super) struct Dictations {
  db: Option<Rc<History>>,
  /// The session's history is the one in memory: this one too, unless it could not open.
  in_memory: bool,
  /// The session's history changes: a move reloads.
  revision: u64,
  pub(super) search: String,
  /// All of them the search finds, newest first: the list builds only the rows it shows.
  entries: Vec<Entry>,
  /// Their days: each one's entries and their length in ms.
  days: Vec<(Day, Range<usize>, i64)>,
  /// The whole history's ([crate::history::Db::get_total]), read with the entries.
  pub(super) total: Option<(usize, i64, Option<i64>)>,
  /// Since when they count toward the star's ask ([Settings::star_since]), and how many have
  /// come since, read with the entries.
  pub(super) star_since: Option<i64>,
  pub(super) since_star: usize,
  /// The recordings' size on disk.
  size: DiskSize,
  /// What the entries were loaded for: the search and the revision.
  loaded: Option<(String, u64)>,
  /// The search as typed last, and when ([Ui::now]).
  typed: Option<(String, Duration)>,
  playing: Option<(i64, Playback)>,
  /// The dictations selected, by id: the one shown at the right, or how many.
  pub(super) selected: Selection<i64>,
  /// When something was copied ([Ui::now]): the Copy button shows a check for [COPIED_TIME].
  copied: Option<Duration>,
  /// What went wrong with a dictation: said at the right under its title while it shows.
  error: Option<(i64, String)>,
  /// What the line under the list says about all of them for [NOTE_TIME], and since when.
  note: Option<(String, Duration)>,
  /// A note from outside a frame (a request that failed on its thread), stamped when it shows.
  pub(super) said: Option<String>,
  /// An export's or an import's end as last shown under the list, and since when; one there
  /// before the window opened, since never: it isn't shown again.
  ended: Option<(String, Option<Duration>)>,
  /// The dictation and the search its page was last scrolled to the first match for.
  revealed: Option<(i64, String)>,
}

impl Dictations {
  pub(super) fn new(db: Option<Rc<History>>, in_memory: bool) -> Self {
    Self { db, in_memory, ..Self::default() }
  }

  /// The session's history moved on, or it took the other one, which is read from now on.
  pub(super) fn revision(&mut self, home: &Path, in_memory: bool, revision: u64) {
    if in_memory != self.in_memory {
      let db = History::open_as(home, in_memory).inspect_err(|e| warn!("history: {e:#}")).ok();
      let search = std::mem::take(&mut self.search);
      *self = Self { db: db.map(Rc::new), in_memory, search, ..Self::default() };
    }

    self.revision = revision;
  }

  /// Reads the history again when it or the search changed; a search being typed keeps the last
  /// result until it stays the same for [SEARCH_WAIT]. Returns how long it still waits. The
  /// selection keeps those still there; none left, the one in the cursor's place, or the first
  /// for another search.
  fn load(&mut self, now: Duration) -> Option<Duration> {
    let search = self.search.trim().to_owned();
    if self.typed.as_ref().is_none_or(|(s, _)| *s != search) {
      self.typed = Some((search.clone(), now));
    }

    // A search cleared shows them all at once.
    let since = self.typed.as_ref().map_or(SEARCH_WAIT, |(_, at)| now.saturating_sub(*at));
    let other = self.loaded.as_ref().is_some_and(|(s, _)| *s != search);
    if other && !search.is_empty() && since < SEARCH_WAIT {
      return Some(SEARCH_WAIT - since);
    }

    let key = (search, self.revision);
    if self.loaded.as_ref() == Some(&key) {
      return None;
    }

    let other = self.loaded.as_ref().is_none_or(|(s, _)| *s != key.0);
    self.loaded = Some(key.clone());
    let Some(history) = &self.db else {
      self.note = Some((t!("Could not open the history: see the log").to_string(), now));
      return None;
    };

    self.total = history.db.get_total().inspect_err(|e| warn!("history: {e:#}")).ok();
    let since = self.star_since.map_or(Ok(0), |ms| history.db.get_count_since(ms));
    self.since_star = since.inspect_err(|e| warn!("history: {e:#}")).unwrap_or(0);
    // All of them: 86k entries read in about 0.1 s.
    match history.db.get_page(&key.0, i64::MAX as usize) {
      Ok(entries) => {
        let key = |i: usize| self.entries[i].id;
        let at = if other { Some(0) } else { self.selected.cursor_index(self.entries.len(), &key) };
        let read: HashSet<i64> = entries.iter().map(|e| e.id).collect();
        self.selected.retain(|k| read.contains(k));
        if let Some(i) = at.filter(|_| self.selected.is_empty() && !entries.is_empty()) {
          let i = i.min(entries.len() - 1);
          self.selected.select(entries[i].id);
        }

        (self.days, self.entries) = (days(&entries), entries);
      }
      Err(e) => {
        self.note = Some((t!("Could not read the history: {e}", e = format!("{e:#}")), now))
      }
    }

    None
  }

  /// The entries are a search's, not all of them.
  fn searched(&self) -> bool {
    self.loaded.as_ref().is_some_and(|(s, _)| !s.is_empty())
  }

  /// The search the entries were read for, folded: what their rows and the page mark.
  fn query(&self) -> String {
    self.loaded.as_ref().map_or_else(String::new, |(s, _)| folded(s))
  }

  /// The selected dictations, newest first.
  fn chosen(&self) -> Vec<&Entry> {
    match self.selected.len() {
      0 => Vec::new(),
      1 => self.shown().into_iter().collect(),
      _ => self.entries.iter().filter(|e| self.selected.contains(&e.id)).collect(),
    }
  }

  /// The dictation shown: the one selected.
  fn shown(&self) -> Option<&Entry> {
    let &id = self.selected.selected()?;
    let at = self.selected.cursor_index(self.entries.len(), &|i| self.entries[i].id);
    let hint = at.map(|i| &self.entries[i]).filter(|e| e.id == id);
    hint.or_else(|| self.entries.iter().find(|e| e.id == id))
  }

  /// The recording playing ended, or could not play: the speakers are let go.
  pub(super) fn played(&mut self) {
    if let Some((id, p)) = self.playing.take_if(|(_, p)| !p.playing())
      && let Some(e) = p.error()
    {
      self.error = Some((id, t!("Could not play the recording: {e}", e)));
    }
  }

  /// A request about dictation `id` failed: said at the right while it shows.
  pub(super) fn failed(&mut self, id: i64, error: String) {
    self.error = Some((id, error));
  }
}

/// The days of `entries`, newest first: each one's entries and their length in ms, each
/// dictation's to the second ([to_second]).
fn days(entries: &[Entry]) -> Vec<(Day, Range<usize>, i64)> {
  let mut days: Vec<(Day, Range<usize>, i64)> = Vec::new();
  for (i, e) in entries.iter().enumerate() {
    let (day, ms) = (date_of(e.created_at), to_second(e.duration_ms));
    match days.last_mut() {
      Some((d, r, sum)) if *d == day => (r.end, *sum) = (i + 1, *sum + ms),
      _ => days.push((day, i..i + 1, ms)),
    }
  }

  days
}

pub(super) fn date_of(ms: i64) -> Day {
  local_time(ms).map(|t| t.date()).unwrap_or_default()
}

/// A day's title: `Today`, `Yesterday`, `October 3`, `March 3, 2025`.
pub(super) fn day_title(day: Day, now: i64) -> String {
  let (year, month, d) = day;
  let local = Local { year, month, day: d, hour: 0, minute: 0, second: 0 };
  if day == date_of(now) {
    return t!("Today").to_string();
  }

  if day == date_of(now - 86_400_000) {
    return t!("Yesterday").to_string();
  }

  match year == date_of(now).0 {
    true => local.day_month(),
    false => local.day_month_year(),
  }
}

/// A length, short, its unit right after the number, rounded to the nearest of what it shows:
/// `2.8s` under 10 s (`3s` for a whole second: a sum), `55s`, `1m 15s`, `12m`, `1h 12m`, `312h`.
pub(super) fn compact(ms: i64) -> String {
  let ms = ms.max(0);
  if ms < 9_950 && ms % 1000 != 0 {
    // Translators: seconds, short, the unit right after the number: "2.8s".
    return t!("{n}s", n = format!("{:.1}", ms as f64 / 1000.0));
  }

  let s = (ms + 500) / 1000;
  let m = (s + 30) / 60;
  let (h, rest) = (m / 60, m % 60);
  match s {
    s if s < 60 => t!("{n}s", n = s),
    // Translators: minutes and seconds, short: "1m 15s".
    s if s < 600 && s % 60 != 0 => t!("{m}m {s}s", m = s / 60, s = s % 60),
    // Translators: minutes, short: "12m".
    _ if m < 60 => t!("{n}m", n = m),
    // Translators: hours, short: "312h".
    _ if h >= 100 => t!("{n}h", n = (m + 30) / 60),
    _ if rest == 0 => t!("{n}h", n = h),
    // Translators: hours and minutes, short: "1h 12m".
    _ => t!("{h}h {m}m", h, m = rest),
  }
}

/// `ms` to the nearest second, as a length is added up: a day's, a selection's and the totals
/// are sums of their items' so, and the days add up to the total.
pub(super) fn to_second(ms: i64) -> i64 {
  (ms.max(0) + 500) / 1000 * 1000
}

/// `86,286`, the language's separator between the thousands.
pub(super) fn thousands(n: usize) -> String {
  // Translators: what goes between the thousands of a number: 86,286 (a narrow space in some).
  let comma = t!(",");
  let digits = n.to_string();
  let mut s = String::new();
  for (i, c) in digits.chars().enumerate() {
    if i > 0 && (digits.len() - i).is_multiple_of(3) {
      s.push_str(&comma);
    }

    s.push(c);
  }

  s
}

/// A model as Models names it: `Parakeet V3`; a file not wavo's, by its name.
pub(super) fn model_name(model: &str) -> String {
  let name = label(model);
  engine::lookup(&name).map_or(name, models::pretty)
}

/// What an entry without text shows: `no text · Whisper Tiny`, the model that tried it last.
pub(super) fn no_text(tried_model: Option<&str>) -> String {
  match tried_model {
    Some(model) => t!("no text · {model}", model = model_name(model)),
    None => t!("no text").to_string(),
  }
}

/// How much of a text a row takes, at most: more than its line shows.
const ROW_CHARS: usize = 300;

/// A row's text on one line: the dictation's, else [no_text]; one being transcribed has none yet.
fn row_text(e: &Entry, working: bool) -> String {
  if working && e.text.is_empty() {
    return t!("Transcribing…").to_string();
  }

  if e.text.is_empty() {
    return no_text(e.tried_model.as_deref());
  }

  e.text.chars().take(ROW_CHARS).map(|c| if c.is_control() { ' ' } else { c }).collect()
}

/// `file`, with `.zip` added unless it ends in it; added, to a name not taken, as the panel asked
/// about replacing `file` only: `backup.zip`, else `backup 2.zip`.
pub(super) fn with_zip(file: &Path) -> PathBuf {
  if file.extension().is_some_and(|e| e.eq_ignore_ascii_case("zip")) {
    return file.to_owned();
  }

  let name = file.file_name().unwrap_or_default().to_string_lossy();
  let numbered = |n| if n == 1 { format!("{name}.zip") } else { format!("{name} {n}.zip") };
  (1..).map(|n| file.with_file_name(numbered(n))).find(|p| !p.exists()).unwrap()
}

/// The archive Export suggests, to the second in ISO 8601's basic form:
/// `wavo-export-20261026T031522.zip`.
pub(super) fn export_name(ms: i64) -> String {
  let Some(t) = local_time(ms) else { return "wavo-export.zip".into() };
  let (y, mo, d, h, mi, s) = (t.year, t.month, t.day, t.hour, t.minute, ms / 1000 % 60);
  format!("wavo-export-{y:04}{mo:02}{d:02}T{h:02}{mi:02}{s:02}.zip")
}

/// `Added 120 dictations`, and the recordings that did not come.
fn imported_text(r: &Imported) -> String {
  let mut s = match r.added {
    0 => t!("Nothing new: all of its dictations are here").to_string(),
    n => tn!("Added {n} dictation", "Added {n} dictations", n),
  };
  if r.failed > 0 {
    s += &tn!(" · {n} recording not copied", " · {n} recordings not copied", r.failed);
  }

  s
}

/// How an export or an import goes under the list: running, with how far; or how it ended, a
/// failure as such, an export with its archive.
enum Shown {
  Running(String, Option<f32>),
  Ended { text: String, failed: bool, archive: Option<PathBuf> },
}

fn transfer_shown(export: Option<Export>, import: Option<Import>) -> Option<Shown> {
  let running = |what: String, done: u64, total: u64| {
    let k = (total > 0).then(|| done as f32 / total as f32);
    let percent = k.map(|k| format!("{:.0}%", k * 100.0)).unwrap_or_default();
    Shown::Running(format!("{what} {percent}").trim_end().to_owned(), k)
  };
  let ended = |text: String, failed: bool, archive| Shown::Ended { text, failed, archive };
  Some(match (export, import) {
    (Some(Transfer::Running { done, total }), _) => {
      running(t!("Exporting…").to_string(), done, total)
    }
    (_, Some(Transfer::Running { done, total })) => {
      running(t!("Importing…").to_string(), done, total)
    }
    (Some(Transfer::Failed(e)), _) => ended(t!("Could not export: {e}", e), true, None),
    (_, Some(Transfer::Failed(e))) => ended(t!("Could not import: {e}", e), true, None),
    (Some(Transfer::Done((file, size))), _) => {
      ended(t!("Exported {size}", size = size_text(size)), false, Some(file))
    }
    (_, Some(Transfer::Done(r))) => ended(imported_text(&r), false, None),
    (None, None) => return None,
  })
}

// MARK: Disk size

/// The size of some files and folders, measured on a thread for a revision of what is in them:
/// the last one measured meanwhile.
#[derive(Default)]
pub(super) struct DiskSize {
  /// The revision measured last, or being measured.
  at: Option<u64>,
  bytes: Option<u64>,
  rx: Option<Receiver<u64>>,
}

impl DiskSize {
  /// The size of `paths` (files, folders) as of `revision`, measured again when it moves on;
  /// asks for frames until the thread is done.
  pub(super) fn get(&mut self, ui: &mut Ui, paths: &[PathBuf], revision: u64) -> Option<u64> {
    match self.rx.as_ref().map(Receiver::try_recv) {
      Some(Ok(bytes)) => (self.bytes, self.rx) = (Some(bytes), None),
      Some(Err(TryRecvError::Empty)) => ui.request_frame_in(Duration::from_millis(100)),
      Some(Err(TryRecvError::Disconnected)) => self.rx = None,
      None => {}
    }

    if self.rx.is_none() && self.at != Some(revision) {
      let (tx, rx) = mpsc::channel();
      let paths = paths.to_owned();
      let spawned = std::thread::Builder::new().name("disk-size".into()).spawn(move || {
        _ = tx.send(paths.iter().map(|p| disk_size(p)).sum());
      });
      match spawned {
        Ok(_) => (self.at, self.rx) = (Some(revision), Some(rx)),
        Err(e) => warn!("disk size: {e}"),
      }

      ui.request_frame_in(Duration::from_millis(100));
    }

    self.bytes
  }

  /// A thread measures still: what it found is taken, to show in the next frame.
  #[cfg(test)]
  pub(super) fn measuring(&mut self) -> bool {
    match self.rx.as_ref().map(Receiver::try_recv) {
      Some(Ok(bytes)) => (self.bytes, self.rx) = (Some(bytes), None),
      Some(Err(TryRecvError::Empty)) => return true,
      Some(Err(TryRecvError::Disconnected)) => self.rx = None,
      None => {}
    }

    false
  }
}

/// The size of the file `path`, or of the files in the folder and the folders in it; 0 when it
/// isn't there.
fn disk_size(path: &Path) -> u64 {
  let Ok(read) = fs::read_dir(path) else { return fs::metadata(path).map_or(0, |m| m.len()) };
  let each = read.flatten().map(|e| match e.file_type() {
    Ok(t) if t.is_dir() => disk_size(&e.path()),
    Ok(t) if t.is_file() => e.metadata().map_or(0, |m| m.len()),
    _ => 0,
  });
  each.sum()
}

// MARK: Lists

/// The sidebar's rows, as Mail's: the selected ones on the accent (`controls_theme().accent()`,
/// their text `on_accent()`) while the focus is on the list's side ([ROWS], [lit]), else on the
/// text at 10% ([GREY_ROWS]); the hovered one on the text at 4%; selected ones one after another
/// as one, rounded 7 at its ends; the row a menu is open on outside the selection outlined 2 in
/// the accent, as Finder's.
pub(super) struct Rows {
  grey: bool,
}

pub(super) const ROWS: Rows = Rows { grey: false };
pub(super) const GREY_ROWS: Rows = Rows { grey: true };

/// Whether a list's selection is in the accent: the window is key and the focus is in one of
/// `side` (the list, its search, their menus), or nowhere when `none` is.
pub(super) fn lit(ui: &Ui, side: &[&str], none: bool) -> bool {
  let inside = |f: Id| side.iter().any(|&s| f == Id::of(s) || f == Id::of(s).key("menu"));
  ui.window_focused() && ui.focus_id().map_or(none, inside)
}

impl ListStyle for Rows {
  fn make_body<'a>(&self, ui: &mut Ui<'a>, mut c: ListConfiguration<'_, 'a>) {
    let (t, accent) = (ui.theme(), ui.controls_theme().accent());
    let fill = alpha(t.text(), 0.1);
    let grey = self.grey;
    ui.scroll_area(c.frame(), |ui| {
      c.rows(ui, |ui, mut r| {
        let hot = ui.hot(r.id(), r.is_hovered() && !r.is_selected());
        let bg = match r.is_selected() {
          true if grey => fill,
          true => accent,
          false => alpha(t.text(), 0.04 * hot),
        };
        // Selected rows one after another make one selection.
        let (top, bottom) = (r.is_after_selected(), r.is_before_selected());
        let radii = [!top, !top, !bottom, !bottom].map(|round| if round { 7.0 } else { 0.0 });
        let frame = r.frame().radii(radii).bg(bg);
        let frame = match r.is_clicked() && !r.is_selected() {
          true => frame.radius(7.0).border(2.0, accent),
          false => frame,
        };
        ui.row(frame, |ui| r.content(ui));
      })
    });
  }
}

/// A row's two inks, its text's and its meta's: white on the accent.
pub(super) fn inks<K>(ui: &Ui, row: nimbo::Row<K>, grey: bool) -> (nimbo::Color, nimbo::Color) {
  let t = ui.theme();
  match row.selected && !grey {
    true => (ui.controls_theme().on_accent(), alpha(ui.controls_theme().on_accent(), 0.8)),
    false => (t.text(), t.secondary()),
  }
}

/// A row's meta: its time, a length.
pub(super) fn meta_style(ui: &Ui) -> TextStyle {
  let t = ui.theme();
  TextStyle::new(t.font().size(11.0), t.secondary()).nowrap()
}

/// The height of a row of one line: its text's, 6 above and under it.
pub(super) fn row_h(ui: &mut Ui) -> f32 {
  let t = ui.theme();
  ui.line_height(t.label()) + 12.0
}

/// A sidebar list's box, its rows' selection at the sidebar's inset, and a row's box, its text
/// [ROW_X] further in, as the day heads' and the line under the list.
pub(super) fn list_frames() -> (Style, Style) {
  let frame = Style::new().w(grow()).h(grow()).pads([0.0, INSET, 8.0, INSET]);
  let row = Style::new().w(grow()).pads([0.0, ROW_X, 0.0, ROW_X]);
  (frame, row.align(Align::Start, Align::Center))
}

/// The text of a dictation and of a meeting's lines: 15 on 23.
pub(super) fn body(ui: &Ui) -> TextStyle {
  let t = ui.theme();
  TextStyle::new(t.font().size(15.0), t.text()).line_h(23.0)
}

/// Between a row's text and its time.
const ROW_GAP: f32 = 8.0;

/// A row's line: `text` cut short, the meta (its time) at the right.
pub(super) fn row_line(
  ui: &mut Ui,
  text: TextStyle,
  line: impl IntoText,
  meta: TextStyle,
  time: &str,
) {
  ui.row(Style::new().w(grow()).gap(ROW_GAP).align(Align::Start, Align::Center), |ui| {
    ui.col(Style::new().w(grow()).min_w(0.0), |ui| ui.text(line, text.line_limit(1)));
    ui.text(time, meta);
  });
}

/// The room for a row's text in the list `list` but for its time: the list's width less the
/// rows' insets and the gap before the time.
pub(super) fn row_room(ui: &Ui, list: &str) -> f32 {
  let w = ui.rect(Id::of(list)).map_or(f32::INFINITY, |r| r.w);
  w - 2.0 * (INSET + ROW_X) - ROW_GAP
}

/// The height of a day's header, the room above it included.
pub(super) const HEAD_H: f32 = 30.0;

/// A day's header in the sidebar: its title, and at the right how many and how long.
pub(super) fn day_head(ui: &mut Ui, title: &str, note: &str) {
  let t = ui.theme();
  let s = TextStyle::new(t.font().size(11.0).weight(Weight::Semibold), t.secondary());
  ui.row(Style::new().w(grow()).gap(8.0).align(Align::Start, Align::End), |ui| {
    ui.col(Style::new().w(grow()).min_w(0.0), |ui| ui.text(title, s.line_limit(1)));
    ui.text(note, TextStyle::new(t.font().size(11.0), t.secondary()).nowrap());
  });
}

/// `3 · 1m 15s`: a day's count and length.
pub(super) fn day_note(n: usize, ms: i64) -> String {
  format!("{} · {}", thousands(n), compact(ms))
}

/// What the line under a list says: two lines of totals, how a transfer goes, a note.
pub(super) enum Foot {
  /// How many and how long over the second line: as said, and with a shorter date for where
  /// that doesn't fit ([size_since]).
  Lines(String, [String; 2]),
  /// A note, red when it failed, with a link that does something about it.
  Note {
    text: String,
    failed: bool,
    link: Option<String>,
  },
  Progress(String, Option<f32>),
}

impl Foot {
  /// Totals of one line, or two that read the same however narrow.
  pub(super) fn lines(top: String, under: String) -> Self {
    Foot::Lines(top, [under.clone(), under])
  }
}

/// `4.9 GB · since November 2, 2025` under a list's totals, and the same with the date short,
/// `since Nov 2, 2025`, for a sidebar the first doesn't fit.
pub(super) fn size_since(size: Option<String>, first: Option<Local>) -> [String; 2] {
  [Local::day_month_year, Local::short_day_month_year].map(|date| {
    let since = first.map(|l| t!("since {since}", since = date(l)));
    size.iter().cloned().chain(since).collect::<Vec<_>>().join(" · ")
  })
}

/// The foot's padding at each end, its ⋯ at the right under the gear, and the gap either side of
/// its text: the ⋯'s tile has room enough around its glyph.
pub(super) const FOOT_X: f32 = 8.0;
pub(super) const FOOT_GAP: f32 = 0.0;
/// The foot's height, whatever it says: two lines of its text.
pub(super) const FOOT_H: f32 = 44.0;

/// The foot's id under the list whose ⋯ is `more`.
pub(super) fn foot_id(more: &str) -> Id {
  Id::of((more, "foot-bar"))
}

/// Under a list, across the sidebar under a hairline, [FOOT_H] high: its `foot` centred in the
/// sidebar, two lines at most, the totals' second one with a shorter date where it doesn't fit,
/// then cut short; the list's own ⋯ (`more`, its id) at the right, as much room at the left.
/// Where the ⋯'s menu opens when it was clicked, and whether the note's link was.
pub(super) fn list_foot(ui: &mut Ui, more: &str, foot: &Foot) -> (Option<Point>, bool) {
  let t = ui.theme();
  let small = TextStyle::new(t.font().size(11.0), t.secondary()).alignment(TextAlignment::Center);
  let (mut at, mut link) = (None, false);

  // The room for the text, as this frame lays the foot out.
  let id = foot_id(more);
  ui.settle(id);
  let button = ui.rect(Id::of(more)).map_or(t.sizes().control_h(), |r| r.w);
  let room = ui.rect(id).map_or(f32::INFINITY, |r| r.w - 2.0 * (FOOT_X + button + FOOT_GAP));

  hairline(ui);
  let s = Style::new().w(grow()).h(px(FOOT_H)).pads([0.0, FOOT_X, 0.0, FOOT_X]).gap(FOOT_GAP);
  ui.with_id(id).row(s.align(Align::Start, Align::Center), |ui| {
    ui.el(Style::new().w(px(button)));
    let lines = Style::new().w(grow()).min_w(0.0).gap(1.0).align(Align::Center, Align::Center);
    ui.id((more, "foot")).col(lines, |ui| match foot {
      Foot::Lines(top, [under, short]) => {
        ui.id((more, "line", 0)).text(top, small.line_limit(1));
        let under = if ui.measure(under, small) <= room { under } else { short };
        if !under.is_empty() {
          ui.id((more, "line", 1)).text(under, small.line_limit(1));
        }
      }
      Foot::Note { text, failed, link: l } => {
        if *failed {
          ui.help(text);
        }

        // Two lines in all, the link's one of them.
        let style = if *failed { small.color(t.danger()) } else { small };
        ui.text(text, style.line_limit(if l.is_some() { 1 } else { 2 }));
        if let Some(l) = l {
          let s = Style::new().pads([1.0, 0.0, 0.0, 0.0]);
          ui.col(s, |ui| {
            link = ui.control_size(ControlSize::Small).id((more, "link")).link(l).clicked
          });
        }
      }
      Foot::Progress(text, k) => {
        ui.text(text, small.line_limit(1));
        ui.col(Style::new().w(grow()).pads([3.0, 0.0, 2.0, 0.0]), |ui| ui.progress(*k));
      }
    });
    at = more_button(ui, Id::of(more));
  });
  (at, link)
}

/// A pull-down button's label: its name `label`, a chevron after it in its colour.
pub(super) fn pull_down(label: &str) -> impl Fn(&mut Ui, TextStyle) + '_ {
  move |ui: &mut Ui, s: TextStyle| {
    let (chevron, color) = (models::CHEVRON_DOWN.default_stroke(2.0), s.get_color());
    let row = Style::new().gap(5.0).align(Align::Start, Align::Center);
    ui.row(row, |ui| {
      ui.text(label, s);
      ui.canvas(Style::new().w(px(10.0)).h(px(10.0)), move |f, r| chevron.draw(f, r, color));
    });
  }
}

/// A Copy button's icon: a check for [COPIED_TIME] after a copy.
pub(super) fn copy_icon(ui: &mut Ui, copied: Option<Duration>) -> (Icon, String) {
  let now = ui.now();
  match copied.filter(|at| now < *at + COPIED_TIME) {
    Some(at) => {
      ui.request_frame_in(at + COPIED_TIME - now);
      (Icon::CHECK, t!("Copied").to_string())
    }
    None => (Icon::COPY, t!("Copy").to_string()),
  }
}

/// Where the bar's leading items start in the page: nimbo's toolbar inset.
const BAR_LEAD: f32 = 10.0;

/// Between a page's title and the line under it in the bar.
const TITLE_GAP: f32 = 3.0;

/// The title in an item's bar, `(BAR_TITLE, 0)`, and the line under it, `1`; the hairline under
/// the bar.
pub(super) const BAR_TITLE: &str = "bar-title";
pub(super) const BAR_RULE: &str = "bar-rule";

/// A hairline across its column: under an item's bar, the bar apart from the item; over a list's
/// foot.
pub(super) fn hairline(ui: &mut Ui) {
  let t = ui.theme();
  ui.el(Style::new().w(grow()).h(px(1.0)).bg(t.line()));
}

/// A page's title in the bar, at the page's inset as its text: bold over a line in secondary
/// text, [TITLE_GAP] apart, the two in the bar's middle.
pub(super) fn title_block(ui: &mut Ui, title: &str, sub: &str) {
  let t = ui.theme();
  let s = Style::new().pads([0.0, 0.0, 0.0, PAGE_X - BAR_LEAD]).gap(TITLE_GAP);
  ui.col(s.align(Align::Start, Align::Center), |ui| {
    ui.id((BAR_TITLE, 0)).text(title, TextStyle::new(t.bold(), t.text()).line_limit(1));
    if !sub.is_empty() {
      let style = TextStyle::new(t.font().size(11.0), t.secondary());
      ui.id((BAR_TITLE, 1)).text(sub, style.line_limit(1));
    }
  });
}

/// What went wrong with the item shown, under its title: a warning sign and why.
pub(super) fn item_error(ui: &mut Ui, id: &str, error: &str) {
  let t = ui.theme();
  let s = Style::new().w(grow()).pads([10.0, PAGE_X, 0.0, PAGE_X]).gap(6.0);
  ui.id(id).row(s.align(Align::Start, Align::Start), |ui| {
    ui.col(Style::new().pads([1.0, 0.0, 0.0, 0.0]), |ui| ui.icon(Icon::WARNING, 14.0, t.warning()));
    ui.col(Style::new().w(grow()).min_w(0.0), |ui| {
      ui.text(error, TextStyle::new(t.font().size(12.0), t.secondary()))
    });
  });
}

/// A page with no item, or several: `icon` in a circle, a title, what it is or what to do, and
/// `more` under it (the buttons, 8 apart, 14 below), all centred in the middle; the one look of
/// every such page, the dictations' and the meetings'.
pub(super) fn empty_state(
  ui: &mut Ui,
  icon: Icon,
  title: &str,
  text: &str,
  more: impl FnOnce(&mut Ui),
) {
  empty(ui, icon, title, text, Some(more));
}

/// [empty_state] with nothing under its text.
pub(super) fn empty_page(ui: &mut Ui, icon: Icon, title: &str, text: &str) {
  empty(ui, icon, title, text, None::<fn(&mut Ui)>);
}

fn empty(ui: &mut Ui, icon: Icon, title: &str, text: &str, more: Option<impl FnOnce(&mut Ui)>) {
  let t = ui.theme();
  let s = Style::new().w(grow()).h(grow()).pad(40.0).gap(8.0).align(Align::Center, Align::Center);
  ui.col(s, |ui| {
    let circle =
      Style::new().w(px(52.0)).h(px(52.0)).radius(26.0).bg(alpha(t.text(), 0.06)).center();
    ui.row(circle, |ui| _ = ui.icon(icon, 24.0, t.secondary()));
    ui.el(Style::new().h(px(4.0)));
    let title_style = TextStyle::new(t.bold().size(15.0), t.text());
    ui.col(Style::new().max_w(360.0), |ui| {
      ui.text(title, title_style.line_limit(2).alignment(TextAlignment::Center))
    });
    if !text.is_empty() {
      let s = t.body().color(t.secondary()).alignment(TextAlignment::Center);
      ui.col(Style::new().max_w(360.0).align(Align::Center, Align::Start), |ui| ui.text(text, s));
    }

    if let Some(more) = more {
      let buttons = Style::new().gap(8.0).pads([6.0, 0.0, 0.0, 0.0]);
      ui.row(buttons.align(Align::Center, Align::Center), more);
    }
  });
}

/// A page with nothing to show but a word: `No dictation selected`, in the middle.
pub(super) fn quiet_page(ui: &mut Ui, text: &str) {
  let t = ui.theme();
  ui.col(Style::new().w(grow()).h(grow()).center(), |ui| {
    ui.text(text, t.body().color(t.secondary()))
  });
}

// MARK: Search

/// Folds `text` for a search, as the history's does.
pub(super) fn folded(text: &str) -> String {
  fold(text)
}

/// The yellow of a search's match in a page, as Preview's and Safari's find.
pub(super) const MARK: Color = [1.0, 0.85, 0.3, 1.0];
/// A page's matches: on the yellow, dark whatever the scheme.
pub(super) const PAGE_MARK: Attributes =
  Attributes::new().background(MARK).color([0.11, 0.11, 0.12, 1.0]);
/// A row's: bold in the row's own ink, which reads on the accent of a selected row as well.
pub(super) const ROW_MARK: Attributes = Attributes::new().weight(Weight::Bold);

/// Where a search's `query` (folded) is in `text`, as the search finds it: the byte ranges of its
/// matches, inside words too; none where folding changes the text's length in chars.
pub(super) fn matches(text: &str, query: &str) -> Vec<Range<usize>> {
  let low: Vec<char> = folded(text).chars().collect();
  let q: Vec<char> = query.chars().collect();
  let at: Vec<usize> = text.char_indices().map(|(i, _)| i).chain([text.len()]).collect();
  let mut found = Vec::new();
  if q.is_empty() || low.len() + 1 != at.len() {
    return found;
  }

  let mut i = 0;
  while i + q.len() <= low.len() {
    match low[i..i + q.len()] == q[..] {
      true => {
        found.push(at[i]..at[i + q.len()]);
        i += q.len();
      }
      false => i += 1,
    }
  }

  found
}

/// `text` with every match of `query` (folded) in `mark`.
pub(super) fn marked(text: &str, query: &str, mark: Attributes) -> AttributedString {
  let mut s = AttributedString::new();
  let mut from = 0;
  for m in matches(text, query) {
    s.push(&text[from..m.start], Attributes::new());
    s.push(&text[m.clone()], mark);
    from = m.end;
  }

  s.push(&text[from..], Attributes::new());
  s
}

/// A row's line while searching for `query` (folded): `text` with its matches in bold, on one
/// line as [row_text]'s; where the row would cut its first match off, `room` points of `style`
/// wide, or where `text` isn't the row's title (`title` false), an excerpt after "…" from a few
/// words before it: `…ты мне начал отвечать`. `None` when `text` has no match.
pub(super) fn found_line(
  ui: &mut Ui,
  text: &str,
  query: &str,
  title: bool,
  style: TextStyle,
  room: f32,
) -> Option<AttributedString> {
  let first = matches(text, query).into_iter().next()?;
  let line = |s: &str| -> String {
    s.chars().take(ROW_CHARS).map(|c| if c.is_control() { ' ' } else { c }).collect()
  };
  let dots = ui.measure("…", style);
  let head = &text[..first.end];
  let shows = head.chars().count() <= ROW_CHARS && ui.measure(&line(head), style) + dots <= room;
  if title && (shows || ui.measure(&line(text), style) <= room) {
    return Some(marked(&line(text), query, ROW_MARK));
  }

  // The match's own word, then those before it while they take at most 60% of the row.
  let near = text[..first.start].char_indices().rev().nth(80).map_or(0, |(i, _)| i);
  let before = &text[near..first.start];
  let starts = before.char_indices().filter(|&(i, c)| {
    !c.is_whitespace() && before[..i].chars().next_back().is_none_or(char::is_whitespace)
  });
  let mut starts: Vec<usize> = starts.map(|(i, _)| near + i).collect();
  let inside = before.chars().next_back().is_some_and(|c| !c.is_whitespace());
  let mut from = if inside { starts.pop().unwrap_or(first.start) } else { first.start };
  if dots + ui.measure(&line(&text[from..first.end]), style) > room {
    from = first.start;
  }

  while let Some(&prev) = starts.last() {
    if dots + ui.measure(&line(&text[prev..first.end]), style) > room * 0.6 {
      break;
    }

    (from, _) = (prev, starts.pop());
  }

  let excerpt = format!("{}{}", if from == 0 && title { "" } else { "…" }, line(&text[from..]));
  Some(marked(&excerpt, query, ROW_MARK))
}

// MARK: Acts

/// What the buttons, the menus and the keys do.
enum Act {
  /// Copies these dictations' text, the oldest first, a blank line between.
  Copy(Vec<i64>),
  Play(i64),
  Stop,
  CopyPath(i64),
  Reveal(i64),
  /// Transcribes these again, each one, with this model (wavo's name).
  Retranscribe(Vec<i64>, &'static str),
  Request(Request),
  /// Deleting these, asked first.
  Delete(Vec<i64>),
  DeleteAll,
  Export,
  Import,
  /// The text at the right takes the focus: Return or a double click on a row.
  Read(i64),
}

/// The items of a row's menu and of the ⋯ menu: what they do to the dictation, or to all those
/// selected.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum RowItem {
  Copy,
  Play,
  Stop,
  CopyPath,
  Reveal,
  /// Transcribe Again with this model (wavo's name).
  Retranscribe(&'static str),
  Restore,
  Delete,
}

/// The list's own ⋯ menu, under it.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum ListItem {
  Export,
  Import,
  Reveal,
  DeleteAll,
}

/// Play's and Transcribe Again's tip on a dictation without a recording: in memory, imported
/// without one.
fn no_recording() -> String {
  t!("Its recording isn’t kept").to_string()
}

/// A dictation as its menu and its page show it: playing; the `models` it can be transcribed
/// again with ([Wavo::again_models]); `busy`, being transcribed again, when it can't change; its
/// previous text `restorable`; its recording `on_disk`.
struct RowState {
  playing: bool,
  models: Vec<&'static ModelInfo>,
  busy: bool,
  restorable: bool,
  on_disk: bool,
}

impl RowState {
  /// Transcribe Again is on: a model is on disk, the recording is there, and it isn't busy.
  fn retranscribes(&self, e: &Entry) -> bool {
    !self.models.is_empty() && !self.busy && e.audio_path.is_some()
  }
}

/// The downloaded `models` to transcribe an item again with, by their names, in the order of
/// [Wavo::again_models]: a ✓ by the one that transcribed it where `check` names it (wavo's name;
/// `Some` for one item, `None` for several, none checked); each runs `pick` of its wavo name. In a
/// submenu, "Transcribe Again"; alone, its pull-down's.
pub(super) fn models_menu<A>(
  models: &[&'static ModelInfo],
  check: Option<&str>,
  pick: impl Fn(&'static str) -> A,
) -> Menu<A> {
  let item = |m: &&'static ModelInfo| match check {
    // A dictation keeps its model's file's name, which a custom model's label is.
    Some(used) => {
      let on = m.name == used || label(m.name) == used;
      Item::toggle(pick(m.name), &models::pretty(m), on)
    }
    None => Item::button(pick(m.name), &models::pretty(m)),
  };
  Menu::new(models.iter().map(item).collect())
}

/// Transcribe Again's submenu of [models_menu].
fn again_submenu<A>(menu: Menu<A>) -> Item<A> {
  Item::submenu(t!("Transcribe Again").as_str(), menu)
}

/// Transcribe Again's ✓: the model that transcribed `e`, by wavo's name; none without text.
fn used_model(e: &Entry) -> String {
  e.model.as_deref().map(label).unwrap_or_default()
}

/// A dictation's menu: what its page's buttons do (in its row's, not beside them in the bar's:
/// `bar`), its recording's path and place, Transcribe Again and Restore, Delete.
fn entry_menu(e: &Entry, st: &RowState, bar: bool) -> Menu<RowItem> {
  let (play, label) = match st.playing {
    true => (RowItem::Stop, t!("Stop")),
    false => (RowItem::Play, t!("Play the Recording")),
  };
  let show = t!("Show in {app}", app = open::file_manager());
  let mut items = Vec::new();
  if !bar {
    items.extend([
      Item::button(RowItem::Copy, t!("Copy Text").as_str()).enabled(!e.text.is_empty()),
      Item::button(play, &label).enabled(st.playing || e.audio_path.is_some()),
    ]);
  }

  items.extend([
    Item::button(RowItem::CopyPath, t!("Copy Recording Path").as_str()).enabled(st.on_disk),
    Item::button(RowItem::Reveal, &show).enabled(st.on_disk),
    Item::Divider,
    again_submenu(models_menu(&st.models, Some(&used_model(e)), RowItem::Retranscribe))
      .enabled(st.retranscribes(e)),
  ]);
  if st.restorable {
    let restore = Item::button(RowItem::Restore, t!("Restore the Previous Text").as_str());
    items.push(restore.enabled(!st.busy));
  }

  let delete = Item::button(RowItem::Delete, t!("Delete…").as_str()).role(ButtonRole::Destructive);
  items.extend([Item::Divider, delete.enabled(!st.busy)]);
  Menu::new(items)
}

/// The menu of a row among several selected: what is done to all of them; none while one of them
/// is transcribed again but Copy.
fn several_menu(chosen: &[&Entry], models: &[&'static ModelInfo], busy: bool) -> Menu<RowItem> {
  let text = chosen.iter().any(|e| !e.text.is_empty());
  let again = !models.is_empty() && !busy && chosen.iter().any(|e| e.audio_path.is_some());
  let delete = Item::button(RowItem::Delete, t!("Delete…").as_str()).role(ButtonRole::Destructive);
  Menu::new(vec![
    Item::button(RowItem::Copy, t!("Copy Text").as_str()).enabled(text),
    Item::Divider,
    again_submenu(models_menu(models, None, RowItem::Retranscribe)).enabled(again),
    Item::Divider,
    delete.enabled(!busy),
  ])
}

/// The list's own: Export and Import, off while the history is kept until Wavo quits; the
/// recordings' folder in the file manager, off while there is none; and Delete All, off with
/// none saved; while they are kept, it deletes the saved ones the list doesn't show, and says
/// how many.
fn list_menu(
  in_memory: bool,
  transfers: (bool, bool),
  folder: bool,
  saved: usize,
) -> Menu<ListItem> {
  let mut items = Vec::new();
  if in_memory {
    let why = t!("Not available while dictations are kept until Wavo quits");
    items.push(Item::Section(why.to_string()));
  }

  let export = Item::button(ListItem::Export, t!("Export All Dictations…").as_str());
  let import = Item::button(ListItem::Import, t!("Import Dictations…").as_str());
  let all = match in_memory && saved > 0 {
    true => tn!(
      "Delete {count} Saved Dictation…",
      "Delete {count} Saved Dictations…",
      saved,
      count = thousands(saved)
    ),
    false => t!("Delete All Dictations…").to_string(),
  };
  let all = Item::button(ListItem::DeleteAll, &all);
  items.extend([
    export.enabled(!in_memory && !transfers.0),
    import.enabled(!in_memory && !transfers.1),
    Item::button(ListItem::Reveal, &show_in()).enabled(folder),
    Item::Divider,
    all.role(ButtonRole::Destructive).enabled(saved > 0),
  ]);
  Menu::new(items)
}

/// The act of a row menu's item on `chosen`, whatever the row is when the answer comes: Stop,
/// chosen as the playback ended, doesn't play it again.
fn row_act(item: RowItem, chosen: &[&Entry]) -> Option<Act> {
  let one = chosen.first()?.id;
  let ids = || chosen.iter().map(|e| e.id).collect();
  Some(match item {
    RowItem::Copy => Act::Copy(ids()),
    RowItem::Play => Act::Play(one),
    RowItem::Stop => Act::Stop,
    RowItem::CopyPath => Act::CopyPath(one),
    RowItem::Reveal => Act::Reveal(one),
    RowItem::Retranscribe(model) => Act::Retranscribe(ids(), model),
    RowItem::Restore => Act::Request(Request::Restore(one)),
    RowItem::Delete => Act::Delete(ids()),
  })
}

// MARK: Pages

impl Wavo {
  /// A list's size is being measured on its thread ([DiskSize]).
  #[cfg(test)]
  pub(super) fn measuring(&mut self) -> bool {
    self.dictations.size.measuring() | self.meetings.measuring()
  }

  /// An export or an import that ended before the window opened isn't news under its list.
  pub(super) fn transfers_seen(&mut self) {
    let (export, import) = (self.shell.export_state(), self.shell.import_state());
    if let Some(Shown::Ended { text, .. }) = transfer_shown(export, import) {
      self.dictations.ended = Some((text, None));
    }
  }

  fn row_state(&self, e: &Entry) -> RowState {
    let (d, status) = (&self.dictations, &self.status);
    RowState {
      playing: d.playing.as_ref().is_some_and(|(id, _)| *id == e.id),
      models: self.again_models(),
      busy: status.retranscribing.contains(&e.id),
      restorable: status.restorable.contains(&e.id),
      on_disk: d.db.as_deref().and_then(|db| db.audio_file(e)).is_some(),
    }
  }

  /// The downloaded models to transcribe a dictation again with, in the order Models lists them
  /// in its language ([models::rank]).
  pub(super) fn again_models(&self) -> Vec<&'static ModelInfo> {
    let lang = self.model_lang();
    let best = models::best_for(lang).map(|b| b.0);
    let mut found: Vec<&'static ModelInfo> = self.found.iter().map(|f| f.0).collect();
    found.sort_by_key(|m| models::rank(lang, best, m));
    found
  }

  /// One of `ids` is being transcribed again: it can't be deleted.
  fn busy_among(&self, ids: &[i64]) -> bool {
    self.status.retranscribing.iter().any(|id| ids.contains(id))
  }

  /// The selected dictations' ids, newest first.
  fn chosen_ids(&self) -> Vec<i64> {
    self.dictations.chosen().iter().map(|e| e.id).collect()
  }

  /// The search, the dictations by day, what they come to under them. A click selects one, Cmd
  /// and Shift several; a right-click opens the menu of those selected, or of the row alone
  /// outside them; Space plays the one selected, Cmd-C copies, Return goes to its text, Delete
  /// asks to delete them, Escape goes back from the settings.
  pub(super) fn dictation_list(&mut self, ui: &mut Ui) {
    // How many the search found, once it is read: none said while it waits.
    let d = &self.dictations;
    let found = d.loaded.as_ref().filter(|(s, _)| s == d.search.trim()).map(|_| d.entries.len());
    search_field(ui, SEARCH, &mut self.dictations.search, &t!("Search dictations"), found);
    let before = self.dictations.loaded.clone();
    if let Some(wait) = self.dictations.load(ui.now()) {
      ui.request_frame_in(wait);
    }

    // Read now: the field says how many in the next frame.
    if self.dictations.loaded != before {
      ui.request_frame();
    }

    let d = &self.dictations;
    if d.entries.is_empty() {
      nothing_found(ui, d.searched());
      self.dictation_foot(ui);
      return;
    }

    // The list has the keys when nothing else does; those it leaves: Space plays or stops,
    // Cmd-C copies.
    let list = Id::of(LIST);
    let mut act = None;
    if ui.focus_id().is_none() && self.tab.is_none() {
      ui.focus(Some(list));
    }

    if let Some(k) = ui.key_down(list) {
      let shown = d.shown().map(|e| (e.id, e.audio_path.is_some()));
      let playing = d.playing.as_ref().map(|p| p.0);
      act = match (k.key, k.mods) {
        (Key::Char(' '), m) if m.is_empty() => match shown {
          Some((id, _)) if playing == Some(id) => Some(Act::Stop),
          Some((id, true)) => Some(Act::Play(id)),
          _ => None,
        },
        (Key::Char('c'), m) if m == CMD => Some(Act::Copy(self.chosen_ids())),
        (Key::Named(NamedKey::Escape), m) if m.is_empty() && self.tab.is_some() => {
          self.tab = None;
          None
        }
        _ => {
          ui.pass(list);
          None
        }
      };
    }

    let now = now_ms();
    let (grey, status) = (!self.sidebar_lit(ui), &self.status);
    let query = self.dictations.query();
    let room = row_room(ui, LIST);
    let Dictations { entries, days, selected, .. } = &mut self.dictations;
    let starts: Vec<usize> = days.iter().map(|(_, r, _)| r.start).collect();
    let head = |ui: &mut Ui, g: usize| {
      let (day, r, ms) = &days[g];
      day_head(ui, &day_title(*day, now), &day_note(r.len(), *ms));
    };
    let key = |i: usize| entries[i].id;
    let (h, (frame, row_style)) = (row_h(ui), list_frames());
    let rows = List::new(entries.len(), h).key(&key).multi().clicked_row().selection(selected);
    let rows = rows.sections(&starts, HEAD_H, &head).style(frame);
    let style = if grey { &GREY_ROWS } else { &ROWS };
    let meta = meta_style(ui);
    let ui_list = ui.list_style(style).a11y_label(&t!("Dictations")).id(LIST);
    let r = rows.row_style(row_style).show(ui_list, |ui, row| {
      let e = &entries[row.index];
      let working = status.retranscribing.contains(&e.id) || status.current == Some(e.id);
      let (ink, dim) = inks(ui, row, grey);
      let t = ui.theme();
      let ink = if e.text.is_empty() && !working { dim } else { ink };
      let time = local_time(e.created_at).map(Local::hm).unwrap_or_default();
      let (style, meta) = (t.label().color(ink), meta.color(dim));
      let room = room - ui.measure(&time, meta);
      match found_line(ui, &e.text, &query, true, style, room) {
        Some(line) => row_line(ui, style, &line, meta, &time),
        None => row_line(ui, style, row_text(e, working), meta, &time),
      }
    });
    if r.pressed.is_some() {
      self.tab = None;
    }

    if r.delete {
      act = Some(Act::Delete(self.chosen_ids()));
    }

    if let Some(i) = r.activated {
      act = Some(Act::Read(self.dictations.entries[i].id));
    }

    // A right-click outside the selection is that row's alone.
    let target = match r.clicked {
      Some(i) => self.dictations.entries.get(i).into_iter().collect(),
      None => self.dictations.chosen(),
    };
    if let [e, ..] = target[..] {
      let ids: Vec<i64> = target.iter().map(|e| e.id).collect();
      let (st, busy) = (self.row_state(e), self.busy_among(&ids));
      let menu = || match target.len() {
        1 => entry_menu(e, &st, false),
        _ => several_menu(&target, &st.models, busy),
      };
      if let Some(item) = ui.context_menu(r.id, menu) {
        act = row_act(item, &target);
      }
    }

    self.dictation_act(ui, act);
    self.dictation_foot(ui);
  }

  /// The one selected, its page; several, what can be done to all of them; none, how to make one.
  pub(super) fn dictation_page(&mut self, ui: &mut Ui) {
    match self.dictations.selected.len() {
      _ if self.dictations.entries.is_empty() => self.no_dictations(ui),
      0 => {
        ui.toolbar(|_| {});
        quiet_page(ui, &t!("No dictation selected"));
      }
      1 => self.one_dictation(ui),
      _ => self.several_dictations(ui),
    }
  }

  /// The dictation selected: its time, length and model in the bar with Play, Copy and its menu;
  /// what went wrong with it; its whole text, selectable from anywhere in the page.
  fn one_dictation(&mut self, ui: &mut Ui) {
    let Some(e) = self.dictations.shown().cloned() else { return };
    let t = ui.theme();
    let st = self.row_state(&e);
    let mut act = None;
    let (copy, copied) = copy_icon(ui, self.dictations.copied);
    ui.toolbar(|ui| {
      ui.toolbar_item(ToolbarItemPlacement::Navigation, |ui| {
        let when = local_time(e.created_at).map(Local::hm).unwrap_or_default();
        let title = format!("{}, {when}", day_title(date_of(e.created_at), now_ms()));
        // The steady part first, the length last: the line keeps its width from one to the next.
        let mut sub: Vec<String> = e.model.as_deref().map(model_name).into_iter().collect();
        sub.push(compact(e.duration_ms));
        title_block(ui, &title, &sub.join(" · "));
      });
      ui.toolbar_item(ToolbarItemPlacement::PrimaryAction, |ui| {
        let off = !st.playing && e.audio_path.is_none();
        let (tip, label, icon) = match st.playing {
          true => (t!("Stop").to_string(), t!("Stop"), Icon::STOP),
          false if off => (no_recording(), t!("Play the Recording"), Icon::PLAY),
          false => (t!("Play the Recording").to_string(), t!("Play the Recording"), Icon::PLAY),
        };
        let ui2 = ui.help(&tip).a11y_label(&label).disabled(off);
        if icon_button(ui2.id("play"), icon).clicked {
          act = Some(if st.playing { Act::Stop } else { Act::Play(e.id) });
        }

        let ui2 = ui.help(&copied).a11y_label(&copied).disabled(e.text.is_empty());
        if icon_button(ui2.id("copy"), copy).clicked {
          act = Some(Act::Copy(vec![e.id]));
        }

        let at = more_button(ui, Id::of("more"));
        if let Some(item) = ui.context_menu_at(Id::of("more"), at, || entry_menu(&e, &st, true)) {
          act = row_act(item, &[&e]);
        }
      });
    });
    hairline(ui.id(BAR_RULE));

    if let Some((_, error)) = self.dictations.error.as_ref().filter(|(id, _)| *id == e.id) {
      item_error(ui, "dictation-error", error);
    }

    let text = match e.text.is_empty() {
      true if st.busy || self.status.current == Some(e.id) => t!("Transcribing…").to_string(),
      true => no_text(e.tried_model.as_deref()),
      false => e.text.clone(),
    };
    // A search's matches marked.
    let query = if e.text.is_empty() { String::new() } else { self.dictations.query() };
    let found = matches(&text, &query).into_iter().next();
    let body = body(ui);
    let body = if e.text.is_empty() { body.color(t.secondary()) } else { body };
    // The page at least as high as the pane: a press under the text selects from its end.
    let pane = ui.rect(Id::of(TEXT)).map_or(0.0, |r| r.h);
    let id = Id::of(("text", e.id));
    ui.id(TEXT).scroll_area(Style::new().w(grow()).h(grow()), |ui| {
      let s = Style::new().w(grow()).min_h(pane).pads([14.0, PAGE_X, 24.0, PAGE_X]);
      ui.id("dictation-page").selection_area(s, |ui| {
        ui.col(Style::new().w(grow()).max_w(500.0), |ui| match found {
          Some(_) => ui.with_id(id).selectable_text(&marked(&text, &query, PAGE_MARK), body),
          None => ui.with_id(id).selectable_text(&text, body),
        });
      });
    });

    // Its first match in the page's middle, once for the dictation and the search.
    let seen = (e.id, query);
    let d = &mut self.dictations;
    match (found, ui.rect(id), ui.scroll(Id::of(TEXT))) {
      _ if seen.1.is_empty() => d.revealed = None,
      _ if d.revealed.as_ref() == Some(&seen) => {}
      (None, ..) => d.revealed = Some(seen),
      (Some(m), Some(r), Some(sc)) => {
        let line = ui.line_height(body);
        let above = ui.measure_wrapped(&text[..m.end], body, r.w).h - line;
        let y = r.y - sc.viewport.y + sc.offset.y + above;
        ui.reveal(Id::of(TEXT), Rect::new(0.0, y, r.w, line), Some(UnitPoint::CENTER));
        d.revealed = Some(seen);
      }
      _ => ui.request_frame(),
    }

    self.dictation_act(ui, act);
  }

  /// Several selected: how many, how long, and Copy, Transcribe Again and Delete for all of them.
  fn several_dictations(&mut self, ui: &mut Ui) {
    ui.toolbar(|_| {});
    let chosen = self.dictations.chosen();
    let n = chosen.len();
    let ms: i64 = chosen.iter().map(|e| to_second(e.duration_ms)).sum();
    let text = chosen.iter().any(|e| !e.text.is_empty());
    let ids: Vec<i64> = chosen.iter().map(|e| e.id).collect();
    let busy = self.busy_among(&ids);
    let recorded = chosen.iter().any(|e| e.audio_path.is_some());
    let models = self.again_models();
    let again = !models.is_empty() && !busy && recorded;
    let title = tn!("{count} dictation", "{count} dictations", n, count = thousands(n));
    let (copy, copied) = copy_icon(ui, self.dictations.copied);
    let mut act = None;
    empty_state(ui, STACK, &title, &compact(ms), |ui| {
      let ui2 = ui.a11y_label(&copied).disabled(!text);
      if Button::new(t!("Copy Text").as_str()).icon(copy).show(ui2.id("copy-several")).clicked {
        act = Some(Act::Copy(ids.clone()));
      }

      let ui2 = match recorded {
        true => ui.disabled(!again),
        false => ui.help(&no_recording()).disabled(true),
      };
      let label = t!("Transcribe Again");
      let r =
        Button::new(pull_down(&label)).show(ui2.a11y_label(&label).id("retranscribe-several"));
      let at = r.clicked.then(|| ui.rect(r.id)).flatten().map(|b| Point::new(b.x, b.y + b.h + 4.0));
      let menu = || models_menu(&models, None, |m| m);
      if let Some(model) = ui.context_menu_at(r.id, at, menu) {
        act = Some(Act::Retranscribe(ids.clone(), model));
      }

      let delete = Button::new(t!("Delete…").as_str()).role(ButtonRole::Destructive);
      if delete.show(ui.disabled(busy).id("delete-several")).clicked {
        act = Some(Act::Delete(ids.clone()));
      }
    });
    self.dictation_act(ui, act);
  }

  /// No dictation yet: how to make one, by the shortcut.
  fn no_dictations(&mut self, ui: &mut Ui) {
    ui.toolbar(|_| {});
    // A search that found none says so in the list.
    if self.dictations.searched() {
      return;
    }

    let key = nimbo::Hotkey::parse(&self.settings.hotkey)
      .map_or_else(|_| self.settings.hotkey.clone(), |h| h.label());
    let (title, text) = match self.dictations.in_memory {
      true => (
        t!("No dictations since Wavo started"),
        t!(
          "Hold {key} anywhere, speak, and let go. What you say lands where you type; it’s kept here until Wavo quits.",
          key
        ),
      ),
      false => (
        t!("No dictations yet"),
        t!(
          "Hold {key} anywhere, speak, and let go. What you say lands where you type and stays here.",
          key
        ),
      ),
    };
    let mut import = false;
    match self.dictations.in_memory {
      true => empty_page(ui, Icon::MIC, &title, &text),
      false => empty_state(ui, Icon::MIC, &title, &text, |ui| {
        import = ui.id("import").button(t!("Import Dictations…").as_str()).clicked;
      }),
    }
    if import {
      self.dictation_act(ui, Some(Act::Import));
    }
  }

  /// Asks to delete dictations `ids`; not while one of them is transcribed again.
  fn ask_delete(&mut self, ids: Vec<i64>) {
    let d = &self.dictations;
    let doomed: Vec<&Entry> = d.entries.iter().filter(|e| ids.contains(&e.id)).collect();
    if doomed.is_empty() || self.busy_among(&ids) {
      return;
    }

    let audio = doomed.iter().any(|e| e.audio_path.is_some());
    let (title, message) = match doomed[..] {
      [e] => {
        let start = crate::history::shorten(&row_text(e, false), 60);
        let message = match audio {
          true => t!("“{start}” and its recording are removed from the history.", start),
          false => t!("“{start}” is removed from the history.", start),
        };
        (t!("Delete this dictation?").to_string(), message)
      }
      _ => {
        let n = doomed.len();
        let message = match audio {
          true => tn!(
            "{n} dictation and its recording are removed from the history.",
            "{n} dictations and their recordings are removed from the history.",
            n
          ),
          false => tn!(
            "{n} dictation is removed from the history.",
            "{n} dictations are removed from the history.",
            n
          ),
        };
        (tn!("Delete {n} dictation?", "Delete {n} dictations?", n), message)
      }
    };
    self.ask = Some(Ask { title, message, delete: Delete::Entries(ids) });
  }

  /// How many dictations the history saved on disk has: the one read here, or the one left there
  /// while the history is kept in memory; 0 when it can't be read.
  fn count_saved(&self) -> usize {
    let total = match self.dictations.db.as_ref().filter(|h| !h.in_memory()) {
      Some(h) => h.db.get_total().map(|t| t.0),
      None => History::count_saved(&self.home),
    };
    total.inspect_err(|e| warn!("the saved history: {e:#}")).unwrap_or(0)
  }

  /// Deleting every saved dictation, asked first.
  fn ask_delete_all(&mut self) {
    let title = match self.count_saved() {
      0 => return,
      1 => t!("Delete 1 dictation and its recording?").to_string(),
      n => tn!(
        "Delete all {count} dictations and their recordings?",
        "Delete all {count} dictations and their recordings?",
        n,
        count = thousands(n)
      ),
    };
    let message = t!("This can’t be undone. Meetings stay.").to_string();
    self.ask = Some(Ask { title, message, delete: Delete::Saved });
  }

  fn dictation_act(&mut self, ui: &mut Ui, act: Option<Act>) {
    let Some(act) = act else { return };
    let d = &mut self.dictations;
    match act {
      Act::Copy(ids) => {
        let chosen = d.entries.iter().filter(|e| ids.contains(&e.id));
        let texts = chosen.rev().filter(|e| !e.text.is_empty()).map(|e| e.text.as_str());
        let text = texts.collect::<Vec<_>>().join("\n\n");
        if !text.is_empty() {
          ui.clipboard().write(text.as_str().into());
          d.copied = Some(ui.now());
        }
      }
      Act::Play(id) | Act::CopyPath(id) | Act::Reveal(id) => {
        let Some(e) = d.entries.iter().find(|e| e.id == id) else { return };
        let Some(path) = d.db.as_ref().and_then(|db| db.audio_file(e)) else {
          d.error = Some((id, t!("The recording is gone").to_string()));
          return;
        };

        match act {
          Act::CopyPath(_) => {
            let path = std::path::absolute(&path).unwrap_or(path);
            ui.clipboard().write(path.to_string_lossy().as_ref().into());
          }
          Act::Reveal(_) => self.shell.reveal(&path),
          _ => match self.shell.play(&path) {
            Ok(p) => d.playing = Some((id, p)),
            Err(e) => {
              let why = t!("Could not play the recording: {e}", e = format!("{e:#}"));
              d.error = Some((id, why));
            }
          },
        }
      }
      Act::Stop => d.playing = None,
      Act::Retranscribe(ids, model) => {
        let busy = &self.status.retranscribing;
        let recorded = |id: &i64| d.entries.iter().any(|e| e.id == *id && e.audio_path.is_some());
        let ids: Vec<i64> =
          ids.into_iter().filter(|id| !busy.contains(id) && recorded(id)).collect();
        d.error = d.error.take().filter(|(id, _)| !ids.contains(id));
        for id in ids {
          self.shell.history(Request::Retranscribe(id, Some(model.to_owned())));
        }
      }
      Act::Request(req) => {
        d.error = None;
        self.shell.history(req);
      }
      Act::Delete(ids) => self.ask_delete(ids),
      Act::DeleteAll => self.ask_delete_all(),
      Act::Export => {
        self.panel = Some(Panel::Export);
        let dialog = FileDialog::save(t!("Export All Dictations").as_str());
        let dialog = dialog.name(&export_name(now_ms())).types(&["zip"]);
        ui.file_dialog(dialog.dir(nimbo::paths::downloads()));
      }
      Act::Import => {
        self.panel = Some(Panel::Import);
        let dialog = FileDialog::open(t!("Import Dictations").as_str()).types(&["zip"]);
        ui.file_dialog(dialog.dir(nimbo::paths::downloads()));
      }
      Act::Read(id) => ui.focus(Some(Id::of(("text", id)))),
    }
  }

  /// Under the list: a note about all of them for a while, how an export or an import goes or
  /// ended, a delete that waits, else what they come to; the list's own ⋯ at the right.
  fn dictation_foot(&mut self, ui: &mut Ui) {
    let now = ui.now();
    let d = &mut self.dictations;
    if let Some(said) = d.said.take() {
      d.note = Some((said, now));
    }

    let (export, import) = (self.shell.export_state(), self.shell.import_state());
    let transfers = (
      matches!(export, Some(Transfer::Running { .. })),
      matches!(import, Some(Transfer::Running { .. })),
    );
    let mut archive = None;
    let note = d.note.as_ref().filter(|(_, at)| now < *at + NOTE_TIME);
    let foot = match (note, transfer_shown(export, import)) {
      (Some((note, at)), _) => {
        ui.request_frame_in(*at + NOTE_TIME - now);
        Foot::Note { text: note.clone(), failed: true, link: None }
      }
      (_, Some(Shown::Running(text, k))) => Foot::Progress(text, k),
      (_, Some(Shown::Ended { text, failed, archive: file }))
        if d
          .ended
          .as_ref()
          .is_none_or(|(s, at)| *s != text || at.is_some_and(|at| now < at + ENDED_TIME)) =>
      {
        let at = match &d.ended {
          Some((s, at)) if *s == text => *at,
          _ => Some(now),
        };
        d.ended = Some((text.clone(), at));
        ui.request_frame_in((at.unwrap_or(now) + ENDED_TIME).saturating_sub(now));
        let link = file.as_ref().filter(|f| f.is_file()).map(|_| show_in());
        archive = file;
        Foot::Note { text, failed, link }
      }
      _ if self.status.warnings.iter().any(|w| w == DELETE_WAITS.as_str()) => {
        Foot::Note { text: DELETE_WAITS.to_string(), failed: false, link: None }
      }
      _ => self.dictation_totals(ui),
    };

    let (at, link) = list_foot(ui, "dictations-more", &foot);
    if link && let Some(file) = &archive {
      self.shell.reveal(file);
    }

    let (in_memory, folder) = (self.dictations.in_memory, self.home.join(RECORDINGS_DIR));
    let menu = || list_menu(in_memory, transfers, folder.is_dir(), self.count_saved());
    let act = match ui.context_menu_at(Id::of("dictations-more"), at, menu) {
      Some(ListItem::Export) => Some(Act::Export),
      Some(ListItem::Import) => Some(Act::Import),
      Some(ListItem::Reveal) => {
        self.shell.reveal(&folder);
        None
      }
      Some(ListItem::DeleteAll) => Some(Act::DeleteAll),
      None => None,
    };
    self.dictation_act(ui, act);
  }

  /// `18,062 dictations · 312h` over `4.9 GB · since November 2, 2025`; kept in memory, `kept
  /// until Wavo quits` under it.
  fn dictation_totals(&mut self, ui: &mut Ui) -> Foot {
    let d = &mut self.dictations;
    let Some((n, ms, first)) = d.total else { return Foot::lines(String::new(), String::new()) };
    if n == 0 {
      return Foot::lines(t!("No dictations").to_string(), String::new());
    }

    let (count, spoken) = (thousands(n), compact(ms));
    let total =
      tn!("{count} dictation · {spoken}", "{count} dictations · {spoken}", n, count, spoken);
    if d.in_memory {
      return Foot::lines(total, t!("Kept until Wavo quits").to_string());
    }

    let db = self.home.join(DB_FILE);
    let paths = [self.home.join(RECORDINGS_DIR), db.clone(), db.with_extension("db-wal")];
    let size = d.size.get(ui, &paths, d.revision).map(size_text);
    Foot::Lines(total, size_since(size, first.and_then(local_time)))
  }

  /// The totals of a history this big: `n` dictations `ms` long since `first`, `bytes` on disk.
  #[cfg(test)]
  pub(super) fn set_totals(&mut self, n: usize, ms: i64, first: i64, bytes: u64) {
    let d = &mut self.dictations;
    (d.total, d.size.bytes) = (Some((n, ms, Some(first))), Some(bytes));
  }
}

/// `Show in Finder`: what shows a file in the file manager.
pub(super) fn show_in() -> String {
  t!("Show in {app}", app = open::file_manager())
}

/// A sidebar list's search field, `id`, at the sidebar's inset.
pub(super) fn search_field(
  ui: &mut Ui,
  id: &str,
  search: &mut String,
  prompt: &str,
  found: Option<usize>,
) {
  let pads = Style::new().w(grow()).pads([0.0, INSET, 6.0, INSET]);
  ui.col(pads, |ui| search_box(ui, id, search, prompt, found));
}

/// A search field `id` that says after its text, while it has some, how many it `found` (once
/// known): `12 found`, `None found`, as Mail's. Typed in, it draws again to say it.
pub(super) fn search_box(
  ui: &mut Ui,
  id: &str,
  search: &mut String,
  prompt: &str,
  found: Option<usize>,
) {
  let count = match found {
    _ if search.trim().is_empty() => None,
    None => None,
    Some(0) => Some(t!("None found").to_string()),
    Some(n) => Some(tn!("{count} found", "{count} found", n, count = thousands(n))),
  };
  let field = TextField::search(search, prompt);
  let field = match &count {
    Some(c) => field.trailing(c.as_str()),
    None => field,
  };
  if field.show(ui.id(id)).changed {
    ui.request_frame();
  }
}

/// In a sidebar list with no rows: `Nothing found` under a search that found none, else nothing
/// (the page says how to make one).
pub(super) fn nothing_found(ui: &mut Ui, searched: bool) {
  let t = ui.theme();
  let s = Style::new().w(grow()).h(grow()).pads([16.0, INSET + ROW_X, 16.0, INSET + ROW_X]);
  ui.col(s.align(Align::Center, Align::Start), |ui| {
    if searched {
      ui.text(t!("Nothing found"), t.label().color(t.secondary()));
    }
  });
}
