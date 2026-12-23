// Copyright (c) vladkens | MIT License | https://github.com/vladkens/wavo-app

//! The meetings: the sidebar's list by day, searched through their transcripts, a line each, with
//! what they come to and Record Meeting under it, and the one selected at the right: its voices,
//! each named in a popover, over its text by speaker's turns; the one recording with its time,
//! Pause My Microphone and Stop Recording; one being transcribed, waiting for a download, failed
//! or unfinished with what can be done. Each page's bar has Copy and the meeting's menu, as its
//! row's right-click; several selected can be copied and deleted at once.

use std::collections::HashSet;
use std::fs;
use std::hash::{DefaultHasher, Hash, Hasher};
use std::path::{Path, PathBuf};
use std::sync::Arc;
use std::time::Duration;

use nimbo::a11y::Role;
use nimbo::{
  Align, BorderedProminentButtonStyle, Button, ButtonRole, CMD, ControlSize, Cursor, Font, Icon,
  Id, Item, Key, List, Menu, NamedKey, Point, Rect, Selection, Style, TextStyle,
  ToolbarItemPlacement, Ui, UnitPoint, Weight, alpha, grow, px, t, tn,
};
use tracing::warn;
use wavo::hub::ModelInfo;

use super::dictations::{
  BAR_RULE, DiskSize, Foot, GREY_ROWS, HEAD_H, MARK, PAGE_MARK, ROWS, STACK, body, compact,
  copy_icon, date_of, day_head, day_note, day_title, empty_page, empty_state, folded, found_line,
  hairline, inks, item_error, list_foot, list_frames, marked, meta_style, models_menu,
  nothing_found, pull_down, quiet_page, row_h, row_line, row_room, search_field, show_in,
  size_since, thousands, title_block, to_second,
};
use super::icons::{icon_button, more_button};
use super::models::{Download, shown, size_text};
use super::{Ask, Delete, PAGE_X, Page, Wavo};
use crate::history::{Local, local_time, now_ms};
use crate::meeting::{self, Manifest, Side, State};
use crate::meeting_text::{self, Part, Person};
use crate::menu;
use crate::session::{MeetingStatus, Request};

pub(super) const LIST: &str = "meetings";
pub(super) const SEARCH: &str = "meeting-search";
const TRANSCRIPT: &str = "transcript";
pub(super) const LIVE: &str = "live-transcript";
pub(super) const NAME: &str = "voice-name";
pub(super) const AGAIN_SEVERAL: &str = "again-several";
pub(super) const VOICES: &str = "voices";
pub(super) const MORE_VOICES: &str = "more-voices";
pub(super) const PREVIOUS_LINE: &str = "previous-line";
pub(super) const NEXT_LINE: &str = "next-line";
/// How long a note about the whole list stands under it.
const NOTE_TIME: Duration = Duration::from_secs(6);
/// How far a voice's ground and a line's (a match's, a dictation's) reach past its text, which
/// stays at the page's inset.
const CHIP_X: f32 = 7.0;
const BOX_X: f32 = 10.0;
/// The strip's lines of voices at most: those past them are under "+N more".
const LINES: usize = 2;
/// Above a turn, and between lines of one.
const TURN_GAP: f32 = 18.0;
const LINE_GAP: f32 = 0.0;

/// A meeting on disk as the list shows it.
struct Listed {
  dir: PathBuf,
  key: u64,
  manifest: Manifest,
  /// What was said, line by line ([said]), and the transcript folded for a search.
  said: Vec<String>,
  text: String,
  /// Its transcript is on disk.
  transcript: bool,
}

impl Listed {
  /// Its first line said: its row's title.
  fn first(&self) -> &str {
    self.said.first().map_or("", String::as_str)
  }
}

/// The meeting shown, read whole; or the one recording, as far as it is transcribed.
struct Open {
  dir: PathBuf,
  key: u64,
  manifest: Manifest,
  parts: Arc<Vec<Part>>,
  /// Who speaks, the one speaking longest first, and who says each part.
  people: Vec<Person>,
  by: Vec<Option<usize>>,
  rows: Vec<Row>,
  /// It records: its text grows at the end, which stays in view.
  live: bool,
}

impl Open {
  /// The meeting in `dir` saying `parts`, by turn.
  fn new(dir: PathBuf, key: u64, manifest: Manifest, parts: Arc<Vec<Part>>, live: bool) -> Self {
    let (people, by) = meeting_text::people(&manifest, &parts);
    let mut rows = Vec::with_capacity(parts.len() * 2);
    let mut last = None;
    for (part, &who) in by.iter().enumerate() {
      if let Some(person) = who
        && last != who
      {
        rows.push(Row::Head { person, part });
      }

      rows.push(Row::Part(part));
      last = who;
    }

    Self { dir, key, manifest, parts, people, by, rows, live }
  }
}

/// A row of the transcript: a turn's head over the lines one person says in a row, or a part.
#[derive(Clone, Copy, Debug, PartialEq)]
enum Row {
  /// `person` (in [Open::people]) speaks from part `part` on.
  Head { person: usize, part: usize },
  /// An utterance, a dictation, or a line no one says (a pause, a sleep, no microphone).
  Part(usize),
}

/// The naming popover's: the voices named (one name, one person: all of its voices), what it
/// points at, and the line of theirs it quotes, marked in the transcript. "Me", and "Them" not
/// told apart, have no voices: their popover only steps through their lines.
struct Naming {
  side: Side,
  voices: Vec<u32>,
  /// A chip in the strip (or "+N more"), a turn's name or a line in the transcript.
  anchor: Id,
  /// The part quoted.
  line: usize,
  /// It points into the transcript: at the turn of each line it moves to.
  inline: bool,
  /// The line is being scrolled to the transcript's middle.
  reveal: bool,
  /// It moves to the line's turn, the line in view.
  follow: bool,
}

#[derive(Default)]
pub(super) struct Meetings {
  home: PathBuf,
  list: Vec<Listed>,
  /// The disk changed: read again before the next build.
  stale: bool,
  /// How many times the list was read: what the folder's size is measured for.
  reads: u64,
  pub(super) search: String,
  /// The meetings the search finds, as indices into the list, and their keys; what for (the
  /// search, the read).
  found: Vec<usize>,
  keys: Vec<u64>,
  /// Each one's first line said where the search is found, if in one: what its row shows.
  lines: Vec<Option<usize>>,
  found_for: Option<(String, u64)>,
  pub(super) selected: Selection<u64>,
  open: Option<Open>,
  /// The voices being named and the line of theirs the popover quotes, and the name typed.
  naming: Option<Naming>,
  name: String,
  /// The popover of the voices past the strip's lines.
  more: bool,
  /// The search that opened the meeting: its lines that match are marked, the first scrolled to
  /// once laid out.
  hit: Option<String>,
  reveal: bool,
  /// The meetings folder's size on disk.
  size: DiskSize,
  /// When something was copied ([Ui::now]): the Copy button shows a check.
  copied: Option<Duration>,
  /// What went wrong with a meeting: said at the right under its title while it shows.
  error: Option<(PathBuf, String)>,
  /// What the line under the list says about the meetings for [NOTE_TIME], and since when.
  note: Option<(String, Duration)>,
  /// A note from outside a frame, stamped when it shows.
  pub(super) said: Option<String>,
  /// That first line, in the meeting of that key.
  hit_line: Option<(u64, Option<usize>)>,
  /// Why the name typed in the naming popover could not be given.
  name_error: Option<String>,
  /// Record Meeting was pressed here: the meeting it starts is selected once it shows.
  pub(super) starting: bool,
  /// The window's size and the sidebar's share the strip was last packed at: another frame packs
  /// it at the width they make.
  packed: Option<(f32, f32, f32)>,
}

impl Meetings {
  pub(super) fn new(home: &Path) -> Self {
    Self { home: home.to_owned(), stale: true, ..Self::default() }
  }

  /// A meeting started from `since` (Unix ms) on has its transcript on disk.
  pub(super) fn transcribed(&mut self, since: i64) -> bool {
    self.load();
    self.list.iter().any(|m| m.transcript && m.manifest.started_at >= since)
  }

  /// A meeting started, stopped, was transcribed or deleted: the list is read again.
  pub(super) fn changed(&mut self) {
    self.stale = true;
  }

  /// A request about the meeting in `dir` failed: said at the right while it shows, else under
  /// the list too.
  pub(super) fn failed(&mut self, dir: PathBuf, error: String) {
    if self.shown().is_none_or(|l| l.dir != dir) {
      self.said = Some(error.clone());
    }

    self.error = Some((dir, error));
  }

  /// Reads the folders again when they changed, and finds the search's again when it or they
  /// did: the selection keeps those still found; none left, the one in the cursor's place, or the
  /// first for another search.
  fn load(&mut self) {
    if std::mem::take(&mut self.stale) {
      let mut list: Vec<Listed> = meeting::folders(&self.home)
        .into_iter()
        .rev()
        .map(|(dir, manifest)| {
          let text = fs::read_to_string(dir.join(meeting::TRANSCRIPT));
          let transcript = text.is_ok();
          let text = text.unwrap_or_default();
          let said = text.lines().filter_map(said).collect();
          Listed { key: key(&dir), dir, manifest, said, text: folded(&text), transcript }
        })
        .collect();
      list.sort_by_key(|l| std::cmp::Reverse(l.manifest.started_at));
      self.list = list;
      self.reads += 1;
      // The one shown read again too: it may have been transcribed, or its names changed.
      self.open = None;
    }

    let key = (self.search.trim().to_owned(), self.reads);
    if self.found_for.as_ref() == Some(&key) {
      return;
    }

    let other = self.found_for.as_ref().is_none_or(|(s, _)| *s != key.0);
    let at = self.selected.cursor_index(self.keys.len(), &|i| self.keys[i]);
    let q = folded(&key.0);
    let all = self.list.iter().enumerate();
    self.found = all.filter(|(_, l)| q.is_empty() || l.text.contains(&q)).map(|(i, _)| i).collect();
    self.keys = self.found.iter().map(|&i| self.list[i].key).collect();
    let line = |l: &Listed| l.said.iter().position(|s| !q.is_empty() && folded(s).contains(&q));
    self.lines = self.found.iter().map(|&i| line(&self.list[i])).collect();
    // Another search marks its own in the meeting shown.
    if other {
      (self.hit, self.reveal) = ((!q.is_empty()).then(|| q.clone()), true);
    }

    let keys: HashSet<u64> = self.keys.iter().copied().collect();
    self.selected.retain(|k| keys.contains(k));
    let at = if other { Some(0) } else { at };
    if let Some(i) = at.filter(|_| self.selected.is_empty() && !self.keys.is_empty()) {
      let i = i.min(self.keys.len() - 1);
      self.selected.select(self.keys[i]);
    }

    self.found_for = Some(key);
  }

  /// The meeting shown: the one selected.
  fn shown(&self) -> Option<&Listed> {
    let &k = self.selected.selected()?;
    self.list.iter().find(|l| l.key == k)
  }

  /// The selected meetings, newest first.
  fn chosen(&self) -> Vec<&Listed> {
    self.list.iter().filter(|l| self.selected.contains(&l.key)).collect()
  }

  /// The selected meetings' folders, newest first.
  fn chosen_dirs(&self) -> Vec<PathBuf> {
    self.chosen().iter().map(|l| l.dir.clone()).collect()
  }

  /// The meeting recording in `dir` selected alone, as Record Meeting here asked, once the list
  /// has it; a search that hides it keeps the selection.
  pub(super) fn select_started(&mut self, dir: &Path) {
    self.load();
    if !self.list.iter().any(|l| l.dir == dir) {
      return;
    }

    self.starting = false;
    let Some(i) = self.found.iter().position(|&i| self.list[i].dir == dir) else { return };
    self.selected.clear();
    self.selected.select(self.keys[i]);
  }

  /// The folders' size is being measured on its thread.
  #[cfg(test)]
  pub(super) fn measuring(&mut self) -> bool {
    self.size.measuring()
  }

  /// The selected meeting read whole, unless it is already.
  fn open(&mut self) {
    let Some(l) = self.shown() else { return };
    let read = self.open.as_ref().is_some_and(|o| o.dir == l.dir && !o.live);
    if read || l.manifest.state != State::Done {
      return;
    }

    let (dir, key, manifest) = (l.dir.clone(), l.key, l.manifest.clone());
    let parts = match meeting::parts(&dir, &manifest) {
      Ok(parts) => parts,
      Err(e) => {
        self.open = None;
        return warn!("meeting {}: {e:#}", dir.display());
      }
    };

    self.open = Some(Open::new(dir, key, manifest, Arc::new(parts), false));
  }

  /// The selected meeting, recording, as `parts` say so far, unless it is already.
  fn open_live(&mut self, parts: &Arc<Vec<Part>>) {
    let Some(l) = self.shown() else { return };
    if self.open.as_ref().is_some_and(|o| o.live && Arc::ptr_eq(&o.parts, parts)) {
      return;
    }

    let (dir, key, manifest) = (l.dir.clone(), l.key, l.manifest.clone());
    self.open = Some(Open::new(dir, key, manifest, parts.clone(), true));
  }
}

/// A list key for the meeting in `dir`.
pub(super) fn key(dir: &Path) -> u64 {
  let mut h = DefaultHasher::new();
  dir.hash(&mut h);
  h.finish()
}

/// The text of a line of `transcript.md` that someone said: `**Anna** [00:00:04] Right, so…`,
/// without a dictation's mark.
fn said(line: &str) -> Option<String> {
  let rest = line.strip_prefix("**")?;
  let (_, rest) = rest.split_once("** [")?;
  let (_, text) = rest.split_once("] ")?;
  let text = match text.strip_prefix('[') {
    Some(marked) => marked.split_once("] ").map_or(text, |(_, t)| t),
    None => text,
  };
  Some(text.to_owned())
}

/// `0:04`, `1:02:13`: on the meeting's clock.
fn at(ms: u64) -> String {
  menu::clock(Duration::from_millis(ms))
}

/// Under what is said while it records: a spinner and "Transcribing…" while speech waits for
/// its words, else as high and empty, so nothing moves when it goes.
fn hearing(ui: &mut Ui, on: bool, x: Align) {
  let t = ui.theme();
  let s = Style::new().w(grow()).h(px(16.0)).gap(6.0).align(x, Align::Center);
  ui.id("hearing").row(s, |ui| {
    if on {
      ui.control_size(ControlSize::Small).spinner();
      ui.text(t!("Transcribing…"), TextStyle::new(t.font().size(12.0), t.secondary()).nowrap());
    }
  });
}

/// `32m`, `1h 2m`, `40s`.
fn length(ms: u64) -> String {
  compact(ms as i64)
}

/// Meetings' length added up, each to the second, as the days and the totals say it.
fn total(list: &[&Listed], live: Option<&MeetingStatus>) -> u64 {
  list.iter().map(|l| lasted(l, live)).sum()
}

/// A meeting's length to the second; the one recording ([MeetingStatus]), its clock's.
fn lasted(l: &Listed, live: Option<&MeetingStatus>) -> u64 {
  match live.filter(|m| m.dir == l.dir) {
    Some(m) => m.began.elapsed().as_secs() * 1000,
    None => to_second(l.manifest.duration_ms as i64) as u64,
  }
}

/// The strip's lines: how many chips of `widths` each holds, the lines `room` wide, the chips
/// `gap` apart, [LINES] at most; when not all fit, the last line keeps `more` for "+N more". A
/// chip wider than a line has one of its own.
fn pack(widths: &[f32], room: f32, gap: f32, more: f32) -> Vec<usize> {
  let fits = |from: usize, room: f32, least: usize| {
    let mut used = -gap;
    let n = widths[from..].iter().take_while(|&&w| {
      used += gap + w;
      used <= room
    });
    n.count().max(least).min(widths.len() - from)
  };

  let mut lines = Vec::new();
  let mut at = 0;
  while at < widths.len() && lines.len() < LINES {
    let n = fits(at, room, 1);
    lines.push(n);
    at += n;
  }

  if at < widths.len()
    && let Some(last) = lines.last_mut()
  {
    let from = at - *last;
    *last = fits(from, room - gap - more, 0);
  }

  lines
}

/// The ids of a voice's chip in the strip, and of a part's line in a meeting.
pub(super) fn chip_id(p: &Person) -> Id {
  match (p.voices.first(), p.side) {
    (Some(v), _) => Id::of(("voice", *v)),
    (None, Side::Me) => Id::of(("voice", "me")),
    (None, Side::Them) => Id::of(("voice", "them")),
  }
}

pub(super) fn part_id(key: u64, part: usize) -> Id {
  Id::of(("part", key, part))
}

/// The id of the name over a turn that starts at part `part`.
pub(super) fn who_id(key: u64, part: usize) -> Id {
  Id::of(("who", key, part))
}

// MARK: Acts

/// What the buttons, the menus and the keys do to meetings.
enum Act {
  /// Copies these meetings' transcripts, the oldest first.
  Copy(Vec<PathBuf>),
  Open(PathBuf),
  Reveal(PathBuf),
  Request(Request),
  /// Deleting these, asked first.
  Delete(Vec<PathBuf>),
  /// Transcribing these again by the model of that name, those that can be.
  Again(Vec<PathBuf>, &'static str),
}

/// The items of a meeting's menu, its row's and its bar's ⋯.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum MeetingItem {
  Copy,
  Open,
  Reveal,
  Finish,
  Retry,
  /// Transcribe Again by the model of that name.
  Again(&'static str),
  Delete,
}

/// A meeting can be transcribed again: its text is done, or failed.
fn transcribable(l: &Listed) -> bool {
  matches!(l.manifest.state, State::Done | State::Failed)
}

/// Transcribe Again's models, each transcribing again by it: the one `used` checked
/// ([models_menu]).
fn again_menu(models: &[&'static ModelInfo], used: Option<&str>) -> Menu<MeetingItem> {
  models_menu(models, used, MeetingItem::Again)
}

/// Transcribe Again, a submenu of [again_menu].
fn again_item(models: &[&'static ModelInfo], used: Option<&str>, on: bool) -> Item<MeetingItem> {
  let menu = again_menu(models, used);
  Item::submenu(t!("Transcribe Again").as_str(), menu).enabled(on && !models.is_empty())
}

/// A meeting can go: it isn't recording, nor waiting to be transcribed or being transcribed.
fn deletable(l: &Listed, live: bool) -> bool {
  !live && !matches!(l.manifest.state, State::Stopped | State::Transcribing)
}

/// A meeting's menu: Copy Text (in its row's, not beside the button in the bar's: `bar`), its
/// transcript in the system's app, its folder; Finish an unfinished one, Try Again a failed one,
/// Transcribe Again by one of `models`; Delete.
fn meeting_menu(
  l: &Listed,
  live: bool,
  bar: bool,
  models: &[&'static ModelInfo],
) -> Menu<MeetingItem> {
  let done = l.manifest.state == State::Done && l.transcript;
  let mut items = Vec::new();
  if !bar {
    items.push(Item::button(MeetingItem::Copy, t!("Copy Text").as_str()).enabled(done));
  }

  items.extend([
    Item::button(MeetingItem::Open, t!("Open Transcript").as_str()).enabled(l.transcript),
    Item::button(MeetingItem::Reveal, &show_in()).enabled(l.dir.is_dir()),
  ]);
  items.push(Item::Divider);
  match l.manifest.state {
    State::Interrupted | State::Recording if !live => {
      items.push(Item::button(MeetingItem::Finish, t!("Finish").as_str()))
    }
    State::Failed => items.push(Item::button(MeetingItem::Retry, t!("Try Again").as_str())),
    _ => {}
  }

  items.push(again_item(models, l.manifest.model.as_deref(), transcribable(l) && !live));
  let delete = Item::button(MeetingItem::Delete, t!("Delete…").as_str());
  items.extend([Item::Divider, delete.role(ButtonRole::Destructive).enabled(deletable(l, live))]);
  Menu::new(items)
}

/// The menu of a row among several selected: Copy Text, Transcribe Again and Delete, for all of
/// them.
fn several_menu(
  chosen: &[&Listed],
  deletes: bool,
  models: &[&'static ModelInfo],
) -> Menu<MeetingItem> {
  let text = chosen.iter().any(|l| l.transcript && l.manifest.state == State::Done);
  let again = chosen.iter().any(|l| transcribable(l));
  let delete = Item::button(MeetingItem::Delete, t!("Delete…").as_str());
  Menu::new(vec![
    Item::button(MeetingItem::Copy, t!("Copy Text").as_str()).enabled(text),
    Item::Divider,
    again_item(models, None, again),
    Item::Divider,
    delete.role(ButtonRole::Destructive).enabled(deletes),
  ])
}

/// The act of a menu's item on the meetings in `dirs`, the first for what is about one.
fn item_act(item: MeetingItem, dirs: Vec<PathBuf>) -> Option<Act> {
  let dir = dirs.first()?.clone();
  Some(match item {
    MeetingItem::Copy => Act::Copy(dirs),
    MeetingItem::Open => Act::Open(dir.join(meeting::TRANSCRIPT)),
    MeetingItem::Reveal => Act::Reveal(dir),
    MeetingItem::Finish => Act::Request(Request::FinishMeeting(dir)),
    MeetingItem::Retry => Act::Request(Request::RetryMeeting(dir, None)),
    MeetingItem::Again(model) => Act::Again(dirs, model),
    MeetingItem::Delete => Act::Delete(dirs),
  })
}

/// The list's own ⋯ menu, under it.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum ListItem {
  Record,
  Reveal,
}

impl Wavo {
  /// The meeting in `dir` records now.
  fn live(&self, dir: &Path) -> bool {
    self.status.meeting.as_ref().is_some_and(|m| m.dir == dir)
  }

  /// All the meetings in `dirs` can go.
  fn all_deletable(&self, dirs: &[PathBuf]) -> bool {
    let m = &self.meetings;
    let all = dirs.iter().map(|d| m.list.iter().find(|l| l.dir == *d));
    !dirs.is_empty() && all.into_iter().all(|l| l.is_some_and(|l| deletable(l, self.live(&l.dir))))
  }

  /// Record Meeting: one starts, selected once it shows; not while one records.
  fn record_meeting(&mut self) {
    if self.status.meeting.is_none() {
      self.meetings.starting = true;
      self.shell.history(Request::StartMeeting);
    }
  }

  /// The search, then the meetings by day, a line each: the one recording first, those being
  /// transcribed; what they come to under them. A click selects one, Cmd and Shift several; a
  /// right-click opens the menu of those selected, or of the row alone outside them; Cmd-C
  /// copies, Delete asks to delete them, Escape goes back from the settings.
  pub(super) fn meeting_list(&mut self, ui: &mut Ui) {
    self.meetings.load();
    let found = Some(self.meetings.found.len());
    search_field(ui, SEARCH, &mut self.meetings.search, &t!("Search meetings"), found);
    self.meetings.load();
    let m = &mut self.meetings;
    if m.found.is_empty() {
      nothing_found(ui, !m.search.trim().is_empty());
      self.meeting_foot(ui);
      return;
    }

    let list_id = Id::of(LIST);
    let mut act = None;
    if ui.focus_id().is_none() && self.tab.is_none() {
      ui.focus(Some(list_id));
    }

    if let Some(k) = ui.key_down(list_id) {
      match (k.key, k.mods) {
        (Key::Char('c'), m) if m == CMD => act = Some(Act::Copy(self.meetings.chosen_dirs())),
        (Key::Named(NamedKey::Escape), m) if m.is_empty() && self.tab.is_some() => self.tab = None,
        _ => ui.pass(list_id),
      }
    }

    // The days: where each starts among those found, its title, how many and how long.
    let lit = self.sidebar_lit(ui);
    let (m, now) = (&mut self.meetings, now_ms());
    let mut days: Vec<(usize, String, usize, u64)> = Vec::new();
    for (i, &at) in m.found.iter().enumerate() {
      let l = &m.list[at];
      let title = day_title(date_of(l.manifest.started_at), now);
      let ms = lasted(l, self.status.meeting.as_ref());
      match days.last_mut() {
        Some(d) if d.1 == title => (d.2, d.3) = (d.2 + 1, d.3 + ms),
        _ => days.push((i, title, 1, ms)),
      }
    }

    let starts: Vec<usize> = days.iter().map(|d| d.0).collect();
    let (grey, status) = (!lit, &self.status);
    let (query, room) = (folded(m.search.trim()), row_room(ui, LIST));
    let Meetings { list, selected, search, found, keys, lines, .. } = m;
    let head = |ui: &mut Ui, g: usize| {
      let (_, title, n, ms) = &days[g];
      day_head(ui, title, &day_note(*n, *ms as i64));
    };
    let key = |i: usize| keys[i];
    let (h, (frame, row_style)) = (row_h(ui), list_frames());
    let rows = List::new(found.len(), h).key(&key).multi().clicked_row().selection(selected);
    let rows = rows.sections(&starts, HEAD_H, &head).style(frame);
    let style = if grey { &GREY_ROWS } else { &ROWS };
    let meta = meta_style(ui);
    let ui_list = ui.list_style(style).a11y_label(&t!("Meetings")).id(LIST);
    let mut recording = false;
    let r = rows.row_style(row_style).show(ui_list, |ui, row| {
      let l = &list[found[row.index]];
      let (ink, dim) = inks(ui, row, grey);
      let t = ui.theme();
      let live = status.meeting.as_ref().filter(|m| m.dir == l.dir);
      let when = match live {
        Some(m) => menu::clock(m.began.elapsed()),
        None => local_time(l.manifest.started_at).map(Local::hm).unwrap_or_default(),
      };
      let title = match (live, l.manifest.state) {
        (Some(_), _) => t!("Recording").to_string(),
        (None, State::Stopped | State::Transcribing) => {
          match status.meetings.transcribing.as_ref().filter(|(d, _)| *d == l.dir) {
            Some((_, p)) => t!("Transcribing… {percent}%", percent = p),
            None => t!("Waiting to transcribe").to_string(),
          }
        }
        (None, State::Failed) => t!("The transcript failed").to_string(),
        (None, State::Interrupted | State::Recording) => t!("Unfinished recording").to_string(),
        (None, State::Done) if l.first().is_empty() => t!("Nothing was said").to_string(),
        (None, State::Done) => l.first().to_owned(),
      };
      let quiet = live.is_none() && l.manifest.state == State::Done && l.first().is_empty();
      let ink = if quiet { dim } else { ink };
      recording |= live.is_some();
      ui.row(Style::new().w(grow()).gap(6.0).align(Align::Start, Align::Center), |ui| {
        if live.is_some() {
          let dot = if row.selected && row.focused && !grey { ink } else { t.danger() };
          ui.el(Style::new().w(px(7.0)).h(px(7.0)).radius(3.5).bg(dot));
        }

        // A search's line: the title while it shows the match, else where it is said.
        let (style, meta) = (t.label().color(ink), meta.color(dim));
        let room = room - ui.measure(&when, meta);
        let said = lines[row.index].filter(|_| live.is_none() && l.manifest.state == State::Done);
        let line = said.and_then(|k| found_line(ui, &l.said[k], &query, k == 0, style, room));
        match line {
          Some(line) => row_line(ui, style, &line, meta, &when),
          None => row_line(ui, style, &title, meta, &when),
        }
      });
    });
    if recording {
      ui.request_frame_in(Duration::from_secs(1));
    }

    if r.pressed.is_some() {
      self.tab = None;
      let q = search.trim();
      self.meetings.hit = (!q.is_empty()).then(|| folded(q));
      self.meetings.reveal = true;
    }

    if r.delete {
      act = Some(Act::Delete(self.meetings.chosen_dirs()));
    }

    // A right-click outside the selection is that row's alone.
    let m = &self.meetings;
    let target: Vec<&Listed> = match r.clicked {
      Some(i) => m.found.get(i).map(|&i| &m.list[i]).into_iter().collect(),
      None => m.chosen(),
    };
    let dirs: Vec<PathBuf> = target.iter().map(|l| l.dir.clone()).collect();
    let deletes = self.all_deletable(&dirs);
    let models = self.again_models();
    let menu = || match target[..] {
      [l] => meeting_menu(l, self.live(&l.dir), false, &models),
      _ => several_menu(&target, deletes, &models),
    };
    if !target.is_empty()
      && let Some(item) = ui.context_menu(r.id, menu)
    {
      act = item_act(item, dirs);
    }

    self.meeting_act(ui, act);
    self.meeting_foot(ui);
  }

  /// The meeting selected: by its state, its text by speaker, the recording, or what can be done;
  /// several: what can be done to all of them.
  pub(super) fn meeting_page(&mut self, ui: &mut Ui) {
    self.meetings.load();
    if self.meetings.selected.len() > 1 {
      return self.several_meetings(ui);
    }

    let Some(l) = self.meetings.shown() else {
      ui.toolbar(|_| {});
      if !self.meetings.list.is_empty() {
        let none = match self.meetings.found.is_empty() {
          true => t!("Nothing found"),
          false => t!("No meeting selected"),
        };
        quiet_page(ui, &none);
        return;
      }

      let place = match () {
        _ if cfg!(target_os = "macos") => t!("Wavo’s menu in the menu bar"),
        _ => t!("Wavo’s icon in the system tray"),
      };
      let text = t!(
        "Your microphone and the other side, written down by speaker. Start one here or from \
        {place}.",
        place
      );
      let mut record = false;
      empty_state(ui, PEOPLE, &t!("No meetings yet"), &text, |ui| {
        let ui = ui.button_style(&BorderedProminentButtonStyle);
        record = ui.id("record-meeting").button(t!("Record Meeting").as_str()).clicked;
      });
      if record {
        self.record_meeting();
      }

      return;
    };

    let (dir, state) = (l.dir.clone(), l.manifest.state);
    if self.live(&dir) {
      return self.recording_page(ui, &dir);
    }

    match state {
      State::Done => self.transcript_page(ui),
      State::Stopped | State::Transcribing => self.waiting_page(ui, &dir),
      State::Failed | State::Interrupted | State::Recording => self.broken_page(ui, &dir, state),
    }
  }

  /// The bar of the meeting in `dir`: its title, then Copy and its menu; what went wrong with
  /// it under the bar.
  fn meeting_bar(&mut self, ui: &mut Ui, dir: &Path, title: impl Fn(&Self, &mut Ui)) {
    let live = self.live(dir);
    let models = self.again_models();
    let (copy, copied) = copy_icon(ui, self.meetings.copied);
    let mut act = None;
    ui.toolbar(|ui| {
      ui.toolbar_item(ToolbarItemPlacement::Navigation, |ui| title(self, ui));
      ui.toolbar_item(ToolbarItemPlacement::PrimaryAction, |ui| {
        let Some(l) = self.meetings.shown() else { return };
        let text = l.manifest.state == State::Done && l.transcript;
        let ui2 = ui.help(&copied).a11y_label(&copied).disabled(!text);
        if icon_button(ui2.id("copy"), copy).clicked {
          act = Some(Act::Copy(vec![l.dir.clone()]));
        }

        let at = more_button(ui, Id::of("more"));
        let menu = || meeting_menu(l, live, true, &models);
        if let Some(item) = ui.context_menu_at(Id::of("more"), at, menu) {
          act = item_act(item, vec![l.dir.clone()]);
        }
      });
    });
    hairline(ui.id(BAR_RULE));
    if let Some((_, error)) = self.meetings.error.as_ref().filter(|(d, _)| d == dir) {
      item_error(ui, "meeting-error", error);
    }

    self.meeting_act(ui, act);
  }

  /// The time since the start, big, the devices it records under it, Pause My Microphone and
  /// Stop Recording; the bar says since when. Under them what is said, as it is transcribed, by
  /// turn; until a line, all of it in the page's middle.
  fn recording_page(&mut self, ui: &mut Ui, dir: &Path) {
    let Some(m) = self.status.meeting.clone() else { return };
    let t = ui.theme();
    let since = local_time(now_ms() - m.began.elapsed().as_millis() as i64).map(Local::hm);
    let sub = t!("since {time}", time = since.unwrap_or_default());
    self.meeting_bar(ui, dir, |_, ui| title_block(ui, &t!("Recording"), &sub));
    ui.request_frame_in(Duration::from_secs(1));
    if let Some(parts) = &m.live {
      self.meetings.open_live(parts);
    }

    let said = m.live.is_some() && self.meetings.open.as_ref().is_some_and(|o| !o.rows.is_empty());
    let (mut stop, mut pause) = (false, false);
    let (s, y) = match said {
      true => (Style::new().w(grow()).pads([20.0, PAGE_X, 20.0, PAGE_X]), Align::Start),
      false => (Style::new().w(grow()).h(grow()).pads([0.0, PAGE_X, 40.0, PAGE_X]), Align::Center),
    };
    ui.col(s.gap(20.0).align(Align::Center, y), |ui| {
      ui.row(Style::new().gap(14.0).align(Align::Center, Align::Center), |ui| {
        ui.el(Style::new().w(px(12.0)).h(px(12.0)).radius(6.0).bg(t.danger()));
        let big = TextStyle::new(Font::ui(40.0).weight(Weight::Medium), t.text());
        clock(ui, "meeting-time", &menu::clock(m.began.elapsed()), big);
      });

      // Two columns: what, at the right of its column, and which device, at the left of its.
      let none = || t!("none").to_string();
      let mic = match (m.mic.is_empty(), m.mic_paused) {
        (true, _) => none(),
        (false, true) => t!("{device} (paused)", device = m.mic),
        (false, false) => m.mic.clone(),
      };
      let system = if m.system.is_empty() { none() } else { m.system.clone() };
      let lines = [(t!("Your microphone"), mic), (t!("The other side"), system)];
      ui.row(Style::new().gap(10.0).max_w(420.0), |ui| {
        ui.col(Style::new().gap(6.0).align(Align::End, Align::Start), |ui| {
          for (what, _) in &lines {
            ui.text(what, t.label().color(t.secondary()).nowrap());
          }
        });
        ui.col(Style::new().gap(6.0).min_w(0.0).align(Align::Start, Align::Start), |ui| {
          for (_, device) in &lines {
            ui.text(device, t.label().line_limit(1));
          }
        });
      });

      ui.row(Style::new().gap(10.0).pads([6.0, 0.0, 0.0, 0.0]), |ui| {
        let (label, icon) = match m.mic_paused {
          true => (t!("Resume My Microphone"), Icon::MIC),
          false => (t!("Pause My Microphone"), MIC_OFF),
        };
        pause = Button::new(label.as_str()).icon(icon).show(ui.id("pause-mic")).clicked;
        let b = Button::new(t!("Stop Recording").as_str()).icon(STOP_FILLED);
        stop = b.role(ButtonRole::Destructive).show(ui.id("stop-recording")).clicked;
      });

      let mut note = Vec::new();
      if self.settings.meetings_stop_with_call && cfg!(target_os = "macos") {
        note.push(t!("Stops by itself when the call ends."));
      }

      let later = t!("The text by speaker appears here once the meeting is transcribed.");
      match (&m.live, said) {
        (None, _) => note.push(later),
        (Some(_), false) => note.push(t!("What is said appears here as it is transcribed.")),
        (Some(_), true) => {}
      }

      if m.live.is_some() && self.settings.meetings_speakers {
        note.push(t!("Voices on the other side are told apart once the recording stops."));
      }

      if !note.is_empty() {
        let small = TextStyle::new(t.font().size(12.0), t.secondary());
        let note = note.iter().map(|n| n.as_str()).collect::<Vec<_>>().join("\n");
        ui.text(note, small.alignment(nimbo::TextAlignment::Center));
      }

      if m.live.is_some() && !said {
        hearing(ui, m.hearing, Align::Center);
      }
    });
    if said {
      hairline(ui);
      self.transcript(ui);
      ui.row(Style::new().w(grow()).pads([0.0, PAGE_X, 12.0, PAGE_X]), |ui| {
        hearing(ui, m.hearing, Align::Start);
      });
    }

    if pause {
      self.meetings.error = None;
      self.shell.history(Request::PauseMic(!m.mic_paused));
    }

    if stop {
      self.meetings.error = None;
      self.shell.history(Request::StopMeeting);
    }
  }

  /// A stopped meeting before its text: how far the transcription is, or the download it waits
  /// for: its progress, or why it failed and Retry.
  fn waiting_page(&mut self, ui: &mut Ui, dir: &Path) {
    let t = ui.theme();
    let transcribing = self.status.meetings.transcribing.as_ref();
    let percent = transcribing.filter(|(d, _)| d == dir).map(|&(_, p)| p);
    self.meeting_bar(ui, dir, Self::meeting_title);
    let waits = self.status.meetings.waits_for.filter(|_| percent.is_none());
    let state = waits.and_then(|m| self.shell.download_state(m.name));
    let small = TextStyle::new(t.font().size(12.0), t.secondary());
    let mut retry = false;
    let title = match (percent, waits) {
      (Some(p), _) => t!("Transcribing… {percent}%", percent = p),
      (None, Some(m)) if m.vad() => t!("Waiting for the speech detector to download").to_string(),
      (None, Some(_)) => t!("Waiting for the speaker model to download").to_string(),
      (None, None) => t!("Waiting to transcribe").to_string(),
    };
    let text = t!("The text by speaker appears here when it’s done.");
    empty_state(ui, HOURGLASS, &title, &text, |ui| {
      let bar = |ui: &mut Ui, k: Option<f32>| ui.frame(px(220.0), None).progress(k);
      let s = Style::new().gap(6.0).align(Align::Center, Align::Start);
      ui.col(s, |ui| match (percent, &state) {
        (Some(p), _) => _ = bar(ui, Some(f32::from(p) / 100.0)),
        (None, Some(Download::Running { done, total, .. })) => {
          bar(ui, Some(*done as f32 / (*total).max(1) as f32));
          ui.text(format!("{} / {}", size_text(*done), size_text(*total)), small);
        }
        (None, Some(Download::Preparing)) => {
          bar(ui, None);
          ui.text(t!("Preparing for the Neural Engine…"), small);
        }
        (None, Some(Download::Failed(e))) => {
          let s = small.color(t.danger()).alignment(nimbo::TextAlignment::Center);
          ui.col(Style::new().max_w(360.0), |ui| ui.text(t!("Could not download: {e}", e), s));
          retry = ui.id("meeting-retry-download").button(t!("Retry").as_str()).clicked;
        }
        (None, None) => {}
      });
    });
    if let (true, Some(m)) = (retry, waits) {
      self.shell.download(m);
    }
  }

  /// A failed or unfinished meeting: why, and what can be done.
  fn broken_page(&mut self, ui: &mut Ui, dir: &Path, state: State) {
    self.meeting_bar(ui, dir, Self::meeting_title);
    let failed = self.status.meetings.failed.iter().find(|f| f.dir == dir);
    let error = failed.map(|f| f.error.clone()).filter(|e| !e.is_empty());
    let shown = self.meetings.shown().and_then(|l| l.manifest.error.clone());
    let mut act = None;
    let (title, text) = match state {
      State::Failed => (
        t!("The transcript failed").to_string(),
        error.or(shown.filter(|e| !e.is_empty())).unwrap_or_else(|| {
          t!("The transcript failed. Try Again to transcribe it once more.").to_string()
        }),
      ),
      _ => (
        t!("Unfinished recording").to_string(),
        t!("Wavo quit while recording it. Finish transcribes what was recorded.").to_string(),
      ),
    };
    empty_state(ui, Icon::WARNING, &title, &text, |ui| {
      let delete = Button::new(t!("Delete…").as_str()).role(ButtonRole::Destructive);
      if delete.show(ui.id("meeting-delete")).clicked {
        act = Some(Act::Delete(vec![dir.to_owned()]));
      }

      let again = match state {
        State::Failed => (t!("Try Again"), Request::RetryMeeting(dir.to_owned(), None)),
        _ => (t!("Finish"), Request::FinishMeeting(dir.to_owned())),
      };
      let ui = ui.button_style(&BorderedProminentButtonStyle);
      if ui.id("meeting-again").button(again.0.as_str()).clicked {
        act = Some(Act::Request(again.1));
      }
    });
    self.meeting_act(ui, act);
  }

  /// The meeting's day and time over the other side's app, the model that transcribed it (as
  /// the Models tab names it) and its length, the length last, as a dictation's: "Zoom ·
  /// Parakeet v3 · 55s".
  fn meeting_title(&self, ui: &mut Ui) {
    let Some(l) = self.meetings.shown() else { return };
    let m = &l.manifest;
    let when = local_time(m.started_at).map(Local::hm).unwrap_or_default();
    let title = format!("{}, {when}", day_title(date_of(m.started_at), now_ms()));
    let model = m.model.as_deref().map(shown);
    let app = Some(m.tracks.them.device.clone()).filter(|a| !a.is_empty());
    let sub: Vec<String> = app.into_iter().chain(model).chain([length(m.duration_ms)]).collect();
    title_block(ui, &title, &sub.join(" · "));
  }

  /// Several selected: how many, how long, and Copy and Delete for all of them.
  fn several_meetings(&mut self, ui: &mut Ui) {
    ui.toolbar(|_| {});
    let chosen = self.meetings.chosen();
    let n = chosen.len();
    let ms = total(&chosen, self.status.meeting.as_ref());
    let text = chosen.iter().any(|l| l.transcript && l.manifest.state == State::Done);
    let dirs = self.meetings.chosen_dirs();
    let deletes = self.all_deletable(&dirs);
    let again = chosen.iter().any(|l| transcribable(l));
    let models = self.again_models();
    let title = tn!("{count} meeting", "{count} meetings", n, count = thousands(n));
    let (copy, copied) = copy_icon(ui, self.meetings.copied);
    let mut act = None;
    empty_state(ui, STACK, &title, &length(ms), |ui| {
      let ui2 = ui.a11y_label(&copied).disabled(!text);
      if Button::new(t!("Copy Text").as_str()).icon(copy).show(ui2.id("copy-several")).clicked {
        act = Some(Act::Copy(dirs.clone()));
      }

      // A pull-down of the models, as the menus' submenu.
      let ui2 = ui.disabled(!again || models.is_empty());
      let label = t!("Transcribe Again");
      let r = Button::new(pull_down(&label)).show(ui2.a11y_label(&label).id(AGAIN_SEVERAL));
      let at = r.clicked.then(|| ui.rect(r.id)).flatten().map(|b| Point::new(b.x, b.y + b.h + 4.0));
      if let Some(item) = ui.context_menu_at(r.id, at, || again_menu(&models, None)) {
        act = item_act(item, dirs.clone());
      }

      let delete = Button::new(t!("Delete…").as_str()).role(ButtonRole::Destructive);
      if delete.show(ui.disabled(!deletes).id("delete-several")).clicked {
        act = Some(Act::Delete(dirs.clone()));
      }
    });
    self.meeting_act(ui, act);
  }

  /// Asks to delete the meetings in `dirs`, when all of them can go.
  fn ask_delete_meetings(&mut self, dirs: Vec<PathBuf>) {
    if !self.all_deletable(&dirs) {
      return;
    }

    let (title, message) = match dirs.len() {
      1 => (
        t!("Delete this meeting?").to_string(),
        t!("Its recordings and its transcript are removed.").to_string(),
      ),
      n => (
        tn!("Delete {count} meeting?", "Delete {count} meetings?", n, count = thousands(n)),
        t!("Their recordings and their transcripts are removed.").to_string(),
      ),
    };
    self.ask = Some(Ask { title, message, delete: Delete::Meetings(dirs) });
  }

  fn meeting_act(&mut self, ui: &mut Ui, act: Option<Act>) {
    let Some(act) = act else { return };
    match act {
      Act::Copy(dirs) => {
        let chosen = self.meetings.list.iter().filter(|l| dirs.contains(&l.dir));
        let done = chosen.rev().filter(|l| l.manifest.state == State::Done);
        let texts = done.filter_map(|l| fs::read_to_string(l.dir.join(meeting::TRANSCRIPT)).ok());
        let text = texts.map(|t| t.trim_end().to_owned()).collect::<Vec<_>>().join("\n\n");
        if !text.is_empty() {
          ui.clipboard().write(text.as_str().into());
          self.meetings.copied = Some(ui.now());
        }
      }
      Act::Open(file) => self.shell.open(&file),
      Act::Reveal(dir) => self.shell.reveal(&dir),
      Act::Request(req) => {
        self.meetings.error = None;
        self.shell.history(req);
      }
      Act::Delete(dirs) => self.ask_delete_meetings(dirs),
      Act::Again(dirs, model) => {
        self.meetings.error = None;
        let list = self.meetings.list.iter();
        let again: Vec<PathBuf> = list
          .filter(|l| dirs.contains(&l.dir) && transcribable(l))
          .map(|l| l.dir.clone())
          .collect();
        for dir in again {
          self.shell.history(Request::RetryMeeting(dir, Some(model.to_owned())));
        }
      }
    }
  }

  /// Under the list: a note about the meetings for a while, else what they come to; the list's ⋯
  /// with Record Meeting and the meetings' folder.
  fn meeting_foot(&mut self, ui: &mut Ui) {
    let now = ui.now();
    let m = &mut self.meetings;
    if let Some(said) = m.said.take() {
      m.note = Some((said, now));
    }

    let foot = match m.note.as_ref().filter(|(_, at)| now < *at + NOTE_TIME) {
      Some((note, at)) => {
        ui.request_frame_in(*at + NOTE_TIME - now);
        Foot::Note { text: note.clone(), failed: true, link: None }
      }
      None if m.list.is_empty() => Foot::lines(t!("No meetings").to_string(), String::new()),
      None => {
        let n = m.list.len();
        let ms = total(&m.list.iter().collect::<Vec<_>>(), self.status.meeting.as_ref());
        let (count, total) = (thousands(n), length(ms));
        let line = tn!("{count} meeting · {total}", "{count} meetings · {total}", n, count, total);
        let dirs: Vec<PathBuf> = m.list.iter().map(|l| l.dir.clone()).collect();
        let size = m.size.get(ui, &dirs, m.reads).map(size_text);
        let first = m.list.iter().map(|l| l.manifest.started_at).filter(|&t| t > 0).min();
        Foot::Lines(line, size_since(size, first.and_then(local_time)))
      }
    };
    let (at, _) = list_foot(ui, "meetings-more", &foot);
    let dir = self.meetings.home.join(meeting::FOLDER);
    let recording = self.status.meeting.is_some();
    let menu = || {
      Menu::new(vec![
        Item::button(ListItem::Record, t!("Record Meeting").as_str()).enabled(!recording),
        Item::Divider,
        Item::button(ListItem::Reveal, &show_in()).enabled(dir.is_dir()),
      ])
    };
    match ui.context_menu_at(Id::of("meetings-more"), at, menu) {
      Some(ListItem::Record) => self.record_meeting(),
      Some(ListItem::Reveal) => self.shell.reveal(&dir),
      None => {}
    }
  }

  /// A transcribed meeting: Copy and its menu in the bar; its voices, each a button that names
  /// it; the text by speaker, a search's matches marked.
  fn transcript_page(&mut self, ui: &mut Ui) {
    self.meetings.open();
    let t = ui.theme();
    let Some(dir) = self.meetings.shown().map(|l| l.dir.clone()) else { return };
    self.meeting_bar(ui, &dir, Self::meeting_title);
    if self.meetings.open.is_none() {
      empty_page(ui, PEOPLE, &t!("Could not read the meeting"), &t!("See the log."));
      return;
    }

    self.voices_bar(ui);
    ui.el(Style::new().w(grow()).h(px(1.0)).bg(t.line()));
    self.transcript(ui);
  }

  /// Who speaks, the one speaking longest first, each with how long: on as many lines as
  /// [LINES], the rest under "+N more". A click on one steps through their lines and names a voice.
  fn voices_bar(&mut self, ui: &mut Ui) {
    let t = ui.theme();
    let size = ui.size();
    let packed = Some((size.w, size.h, self.side));
    let m = &mut self.meetings;
    let Some(o) = &m.open else { return };
    if o.people.is_empty() {
      return;
    }

    // The width is the last layout's: once more after it changes, at the new one.
    if m.packed != packed {
      m.packed = packed;
      ui.request_frame();
    }

    let name = TextStyle::new(t.bold().size(12.0), t.text()).nowrap();
    let time = TextStyle::new(t.font().size(12.0), t.secondary()).nowrap();
    let (strip, gap) = (Id::of(VOICES), 4.0);
    let side = PAGE_X - CHIP_X;
    let room = ui.rect(strip).map_or(ui.size().w / 2.0, |r| r.w) - 2.0 * side;
    let widths: Vec<f32> = (o.people.iter())
      .map(|p| {
        ui.measure(&p.name, name) + 5.0 + ui.measure(&compact(p.ms as i64), time) + 2.0 * CHIP_X
      })
      .collect();
    let all = o.people.len();
    let more_text = t!("+{count} more", count = all);
    let more_w = ui.measure(&more_text, time) + 2.0 * CHIP_X;
    let lines = pack(&widths, room, gap, more_w);
    let shown: usize = lines.iter().sum();
    let fill = alpha(t.text(), 0.08);
    let (mut clicked, mut more) = (None, false);
    // Clipped, so its width is the pane's and not the chips' packed at a wider one.
    let bar = Style::new().w(grow()).pads([7.0, side, 7.0, side]).gap(2.0).clip();
    ui.with_id(strip).col(bar, |ui| {
      let mut at = 0;
      for (l, &n) in lines.iter().enumerate() {
        ui.row(Style::new().gap(gap).align(Align::Start, Align::Center), |ui| {
          for (p, &w) in o.people[at..at + n].iter().zip(&widths[at..]) {
            let id = chip_id(p);
            let on = ui.hovered(id) || m.naming.as_ref().is_some_and(|n| n.anchor == id);
            let s = Style::new().pads([3.0, CHIP_X, 3.0, CHIP_X]).gap(5.0).radius(6.0);
            let s = if on { s.bg(fill) } else { s };
            let s = s.hit().cursor(Cursor::Pointer);
            // Only a voice wider than the whole line is cut, at its end.
            let cut = (w > room).then(|| room - (w - ui.measure(&p.name, name)));
            ui.with_id(id).row(s.align(Align::Start, Align::Center), |ui| {
              let ink = if p.side == Side::Me { t.accent() } else { t.text() };
              match cut {
                Some(max) => {
                  _ = ui.col(Style::new().max_w(max.max(40.0)), |ui| {
                    ui.text(&p.name, name.color(ink).line_limit(1))
                  })
                }
                None => ui.text(&p.name, name.color(ink)),
              }

              ui.text(compact(p.ms as i64), time);
            });

            ui.a11y_label(&p.name).a11y(id, Role::Button);
            if ui.clicked(id) {
              clicked = Some((p.side, p.voices.clone(), id));
            }
          }

          if l + 1 == lines.len() && shown < all {
            let id = Id::of(MORE_VOICES);
            let s = Style::new().pads([3.0, CHIP_X, 3.0, CHIP_X]).radius(6.0).hit();
            let s = if ui.hovered(id) || m.more { s.bg(fill) } else { s };
            // The naming of a voice under it points at its frame: a popover of its own.
            ui.with_id(id.key("frame")).row(Style::new(), |ui| {
              ui.with_id(id).row(s.cursor(Cursor::Pointer), |ui| {
                ui.text(t!("+{count} more", count = all - shown), time);
              });
            });
            ui.a11y_label(&t!("+{count} more", count = all - shown)).a11y(id, Role::Button);
            more = ui.clicked(id);
          }
        });
        at += n;
      }
    });

    if more {
      m.more = !m.more;
      m.naming = None;
    }

    let mut picked = None;
    let mut open = m.more && shown < all;
    let rest = &o.people[shown.min(all)..];
    ui.popover(Id::of(MORE_VOICES), &mut open, |ui| {
      ui.col(Style::new().min_w(200.0).max_w(320.0), |ui| {
        for p in rest {
          let id = chip_id(p).key("more");
          let s = Style::new().w(grow()).pads([4.0, 8.0, 4.0, 8.0]).gap(12.0).radius(5.0);
          let s = if ui.hovered(id) { s.bg(fill) } else { s };
          let s = s.hit().cursor(Cursor::Pointer);
          ui.with_id(id).row(s.align(Align::Start, Align::Center), |ui| {
            let ink = if p.side == Side::Me { t.accent() } else { t.text() };
            ui.col(Style::new().w(grow()), |ui| ui.text(&p.name, name.color(ink).line_limit(1)));
            ui.text(compact(p.ms as i64), time);
          });
          ui.a11y_label(&p.name).a11y(id, Role::Button);
          if ui.clicked(id) {
            picked = Some((p.side, p.voices.clone()));
          }
        }
      });
    });
    m.more = open;
    if let Some((side, voices)) = picked {
      m.more = false;
      clicked = Some((side, voices, Id::of(MORE_VOICES).key("frame")));
    }

    if let Some((side, voices, anchor)) = clicked {
      self.name_voices(side, voices, anchor, None);
    }
  }

  /// Opens the popover that names `voices` of `side` at `anchor`, or closes it when it is open
  /// there: at `line`, one of theirs, where it points into the transcript; from the strip at their
  /// first, scrolled to.
  fn name_voices(&mut self, side: Side, voices: Vec<u32>, anchor: Id, line: Option<usize>) {
    let m = &mut self.meetings;
    let same = |n: &Naming| n.side == side && n.voices == voices && n.anchor == anchor;
    if m.naming.as_ref().is_some_and(same) {
      m.naming = None;
      return;
    }

    let Some(o) = &m.open else { return };
    let given = o.manifest.names.iter().find(|(v, _)| voices.contains(v)).map(|(_, n)| n);
    m.name = given.cloned().unwrap_or_default();
    let person = o.people.iter().position(|p| p.side == side && p.voices == voices);
    let first = || o.by.iter().position(|&b| b.is_some() && b == person).unwrap_or(0);
    let inline = line.is_some();
    let line = line.unwrap_or_else(first);
    let naming = Naming { side, voices, anchor, line, inline, reveal: !inline, follow: false };
    (m.naming, m.more, m.name_error) = (Some(naming), false, None);
  }

  /// The popover that names the voices being named: the line of theirs it is at, with ‹ and ›
  /// to the one before and after where they have more, the name, Return. Of "Me" (or "Them" not
  /// told apart), only their lines.
  fn name_popover(&mut self, ui: &mut Ui) {
    let m = &mut self.meetings;
    let (Some(n), Some(o)) = (&mut m.naming, &m.open) else { return };
    let Some(person) = o.people.iter().position(|p| p.side == n.side && p.voices == n.voices)
    else {
      m.naming = None;
      return;
    };

    let t = ui.theme();
    // Their lines, across all of their voices, and the one quoted.
    let lines: Vec<usize> = (0..o.by.len()).filter(|&i| o.by[i] == Some(person)).collect();
    let at = lines.partition_point(|&l| l < n.line).min(lines.len().saturating_sub(1));
    n.line = lines.get(at).copied().unwrap_or(n.line);
    let quote = match o.parts.get(n.line) {
      Some(Part::Said { text, .. }) => Some(crate::history::shorten(text, 120)),
      _ => None,
    };
    let (voices, anchor, name) = (n.voices.clone(), n.anchor, o.people[person].name.clone());
    let (mut shown, mut done, mut cancelled, mut step) = (true, false, false, None);
    let (field, error) = (&mut m.name, m.name_error.clone());
    ui.popover(anchor, &mut shown, |ui| {
      ui.col(Style::new().w(px(282.0)).gap(6.0), |ui| {
        let title = if voices.is_empty() { name.clone() } else { t!("Who is {name}?", name) };
        ui.text(title, TextStyle::new(t.bold(), t.text()));
        if let Some(q) = &quote {
          let s = TextStyle::new(t.font().size(12.0), t.secondary()).line_limit(3);
          if lines.len() < 2 {
            ui.text(format!("“{q}”"), s);
          } else {
            let row = Style::new().w(grow()).gap(8.0).align(Align::Start, Align::Start);
            ui.row(row, |ui| {
              ui.col(Style::new().w(grow()).min_w(0.0), |ui| ui.text(format!("“{q}”"), s));
              step = line_steps(ui, at, lines.len());
            });
          }
        }

        if voices.is_empty() {
          return;
        }

        ui.el(Style::new().h(px(4.0)));
        let r = ui.autofocus().id(NAME).text_field(field, t!("Name").as_str());
        let note =
          t!("Press Return to use this name on all of its lines. Voices with the same name are one person.");
        ui.text(note, TextStyle::new(t.font().size(11.5), t.secondary()));
        if let Some(e) = error {
          let s = TextStyle::new(t.font().size(11.5), t.danger());
          ui.id("name-error").text(t!("Could not rename: {e}", e), s);
        }

        (done, cancelled) = (r.submitted, r.cancelled);
      });
    });
    // Escape in the field: the popover leaves it to the field.
    shown &= !cancelled;
    // ‹ or ›: the line before or after, scrolled to; the popover in the transcript goes along.
    let to = step.and_then(|s| at.checked_add_signed(s)).and_then(|i| lines.get(i));
    if let (Some(&line), Some(n)) = (to, &mut m.naming) {
      (n.line, n.reveal, n.follow) = (line, true, n.inline);
      ui.request_frame();
    }

    if done {
      let name = m.name.trim().to_owned();
      let failed = m.open.as_ref().and_then(|o| {
        let named = voices.iter().map(|&v| meeting::name_voice(&o.dir, v, &name));
        named.filter_map(Result::err).next()
      });
      match failed {
        Some(e) => {
          warn!("meeting: {e:#}");
          m.name_error = Some(format!("{e:#}"));
        }
        None => shown = false,
      }

      m.changed();
    }

    if !shown {
      (m.naming, m.name_error) = (None, None);
    }
  }

  /// The text by turns: when and who speaks, a name to click for their lines and to name a voice,
  /// over the lines they say in a row, each with its menu; a dictation in a box saying where it
  /// went; a pause, a sleep or no microphone as a line of its own. Only the rows in view are
  /// built. A search's matches marked, its first line on a yellow ground, scrolled to; the line
  /// the naming popover quotes on a soft one.
  fn transcript(&mut self, ui: &mut Ui) {
    let t = ui.theme();
    let m = &mut self.meetings;
    let Some(o) = &m.open else { return };
    if o.rows.is_empty() {
      let s = Style::new().w(grow()).h(grow()).pad(40.0).align(Align::Center, Align::Center);
      ui.col(s, |ui| ui.text(t!("Nothing was said"), t.label().color(t.secondary())));
      return;
    }

    let query = m.hit.clone().unwrap_or_default();
    if m.reveal {
      let found = o.parts.iter().position(|p| match p {
        Part::Said { text, .. } => !query.is_empty() && folded(text).contains(&query),
        _ => false,
      });
      m.hit_line = Some((o.key, found));
    }

    let found = m.hit_line.filter(|f| f.0 == o.key).and_then(|f| f.1);
    let area = Id::of((if o.live { LIVE } else { TRANSCRIPT }, o.key));
    let rows = Id::of(("rows", o.key, o.live));
    let fill = alpha(t.text(), 0.08);
    let naming = m.naming.as_ref().map(|n| n.anchor);
    let quoted = m.naming.as_ref().map(|n| n.line);
    let head = TextStyle::new(t.bold().size(13.0), t.text()).line_limit(1);
    let when = TextStyle::new(t.font().size(13.0), t.secondary()).nowrap();
    let body = body(ui);
    let note = TextStyle::new(t.font().size(12.0), t.secondary());
    let (mut clicked, mut act) = (None, None);
    // One recording follows its end as lines come, unless scrolled up; as high as its lines
    // until they fill the page.
    let s = match o.live {
      true => Style::new().w(grow()),
      false => Style::new().w(grow()).h(grow()),
    };
    if o.live {
      ui.default_scroll_anchor(UnitPoint::BOTTOM);
    }

    ui.with_id(area).scroll_area(s, |ui| {
      let page = Style::new().w(grow()).pads([14.0, PAGE_X - BOX_X, 28.0, PAGE_X - BOX_X]);
      ui.with_id(rows).lazy_col(
        page,
        o.rows.len(),
        |i| i,
        |ui, i| {
          let before = i.checked_sub(1).map(|j| o.rows[j]);
          let dictated = |r: Option<Row>| match r {
            Some(Row::Part(p)) => matches!(o.parts[p], Part::Said { dictation: Some(_), .. }),
            _ => false,
          };
          match o.rows[i] {
            Row::Head { person, part } => {
              let p = &o.people[person];
              let id = who_id(o.key, part);
              // While recording the lines come and go: the names wait for the end.
              let steps = !o.live;
              let top = if i == 0 { 0.0 } else { TURN_GAP };
              let line = Style::new().pads([top, BOX_X, 0.0, BOX_X]);
              ui.row(line.align(Align::Start, Align::Center), |ui| {
                ui.text(format!("{} ·", at(o.parts[part].start_ms())), when);
                let on = steps && (ui.hovered(id) || naming == Some(id));
                let s = Style::new().pads([1.0, 4.0, 1.0, 4.0]).radius(4.0);
                let s = if on { s.bg(fill) } else { s };
                let s = if steps { s.hit().cursor(Cursor::Pointer) } else { s };
                let ink = if p.side == Side::Me { t.accent() } else { t.text() };
                ui.with_id(id).row(s, |ui| ui.text(&p.name, head.color(ink)));
              });
              if steps {
                ui.a11y_label(&p.name).a11y(id, Role::Button);
                // The popover at the turn's first line, under it: the name and the line show.
                if ui.clicked(id) {
                  clicked = Some((p.side, p.voices.clone(), part_id(o.key, part), part));
                }
              }
            }
            Row::Part(part) => match &o.parts[part] {
              Part::Said { text, dictation, .. } => {
                let id = part_id(o.key, part);
                // A dictation's box a little apart from the lines around it.
                let top = match before {
                  _ if dictation.is_some() || dictated(before) => 4.0,
                  Some(Row::Head { .. }) => 0.0,
                  _ => LINE_GAP,
                };
                let pad = if dictation.is_some() { 7.0 } else { 2.0 };
                let s = Style::new().w(grow()).pads([pad, BOX_X, pad, BOX_X]).gap(2.0);
                let s = match (found == Some(part), quoted == Some(part), dictation) {
                  (true, ..) => s.bg(alpha(MARK, 0.22)).radius(6.0),
                  (false, true, _) => s.bg(fill).radius(6.0),
                  (false, false, Some(_)) => s.bg(alpha(t.text(), 0.05)).radius(8.0),
                  (false, false, None) => s,
                };
                // The line's whole box selects its text, from the nearest character.
                ui.col(Style::new().w(grow()).pads([top, 0.0, 0.0, 0.0]), |ui| {
                  ui.with_id(id).selection_area(s, |ui| {
                    if let Some(d) = dictation {
                      let into = match &d.app {
                        Some(app) => t!("Dictated into {app}", app),
                        None => t!("Dictated").to_string(),
                      };
                      ui.text(into, TextStyle::new(t.font().size(11.5), t.secondary()));
                    }

                    match !query.is_empty() && folded(text).contains(&query) {
                      true => ui.selectable_text(&marked(text, &query, PAGE_MARK), body),
                      false => ui.selectable_text(text.as_str(), body),
                    };
                  });
                });
                let rename = o.by[part].map(|p| &o.people[p]).filter(|p| !p.voices.is_empty());
                let picked = ui.context_menu(id, || {
                  let mut items = vec![Item::button(LineAct::Copy, t!("Copy Text").as_str())];
                  if let Some(p) = rename {
                    items.push(Item::Divider);
                    items.push(Item::button(LineAct::Name, &t!("Rename {name}…", name = p.name)));
                  }

                  Menu::new(items)
                });
                if let Some(a) = picked {
                  act = Some((a, part, rename.map(|p| (p.side, p.voices.clone()))));
                }
              }
              Part::Paused { from_ms, to_ms } => {
                let what = t!("Your microphone was paused");
                let text = format!("{what} · {}–{}", at(*from_ms), at(*to_ms));
                line_note(ui, i, &text, note);
              }
              Part::NoMic { from_ms, to_ms } => {
                let text = format!("{} · {}–{}", t!("No microphone"), at(*from_ms), at(*to_ms));
                line_note(ui, i, &text, note);
              }
              Part::Slept { at_ms, .. } => {
                let text = format!("{} · {}", t!("The computer slept"), at(*at_ms));
                line_note(ui, i, &text, note);
              }
            },
          }
        },
      );
    });

    // The first match in view.
    if m.reveal {
      m.reveal = found.is_some_and(|f| !reveal_line(ui, o, area, rows, f));
    }

    // The line the naming popover quotes, in view; then the popover in the transcript points at
    // its turn.
    if let Some(n) = &mut m.naming {
      if n.follow {
        follow(ui, o, n);
      }

      if n.reveal && reveal_line(ui, o, area, rows, n.line) {
        n.reveal = false;
      }
    }

    match act {
      Some((LineAct::Copy, part, _)) => {
        if let Some(Part::Said { text, .. }) = o.parts.get(part) {
          ui.clipboard().write(text.as_str().into());
        }
      }
      Some((LineAct::Name, part, Some((side, voices)))) => {
        clicked = Some((side, voices, part_id(o.key, part), part))
      }
      _ => {}
    }

    if let Some((side, voices, anchor, line)) = clicked {
      self.name_voices(side, voices, anchor, Some(line));
    }

    self.name_popover(ui);
  }

  /// The meeting waiting for a download, the oldest stopped one, selected: the tray's "Transcript
  /// waits for a download…".
  pub fn show_waiting(&mut self) {
    self.show(Page::Meetings);
    let m = &mut self.meetings;
    m.load();
    let waiting = |l: &Listed| matches!(l.manifest.state, State::Stopped | State::Transcribing);
    if let Some(i) = m.list.iter().rposition(waiting) {
      m.search.clear();
      m.selected.select(m.list[i].key);
    }
  }
}

/// What a line's menu does.
#[derive(Clone, Copy, Debug, PartialEq)]
enum LineAct {
  Copy,
  Name,
}

/// Brings part `part`'s line to the middle of the transcript `area`, its rows `rows`: its row
/// built first, then the line centred. Whether it is done.
fn reveal_line(ui: &mut Ui, o: &Open, area: Id, rows: Id, part: usize) -> bool {
  let Some(row) = o.rows.iter().position(|r| *r == Row::Part(part)) else { return true };
  match (ui.rect(part_id(o.key, part)), ui.scroll(area)) {
    (Some(r), Some(sc)) => {
      let y = r.y - sc.viewport.y + sc.offset.y;
      ui.reveal(area, Rect::new(0.0, y, r.w, r.h), Some(UnitPoint::CENTER));
      true
    }
    _ => {
      ui.reveal_item(rows, row, Some(UnitPoint::CENTER));
      ui.request_frame();
      false
    }
  }
}

/// The naming popover `n` in the transcript moves to its line, under it, once the line is
/// scrolled to: the line and its turn's name show over it. Sooner where what it points at is
/// gone, scrolled away, and the line is built.
fn follow(ui: &Ui, o: &Open, n: &mut Naming) {
  let line = part_id(o.key, n.line);
  match (n.reveal, ui.rect(n.anchor)) {
    (false, _) => (n.anchor, n.follow) = (line, false),
    (true, None) if ui.rect(line).is_some() => n.anchor = line,
    _ => {}
  }
}

/// "‹ 2 of 5 ›" in the naming popover: which of a person's `count` lines it quotes, `at` from
/// 0, between the buttons to the one before and after, disabled at the ends. -1 or 1 when one
/// is clicked.
fn line_steps(ui: &mut Ui, at: usize, count: usize) -> Option<isize> {
  let t = ui.theme();
  let s = TextStyle::new(t.font().size(12.0), t.secondary()).nowrap();
  let of = |line: usize| {
    // Translators: which of a person's lines the popover that names them quotes: "2 of 5".
    t!("{line} of {count}", line = thousands(line), count = thousands(count))
  };
  // As wide as the widest, so the buttons stay where they are; as high as the quote's first
  // line, the buttons centred on it.
  let (w, h) = (ui.measure(&of(count), s), ui.line_height(s));
  let mut step = None;
  ui.row(Style::new().h(px(h)).align(Align::Start, Align::Center), |ui| {
    let ui2 = ui.control_size(ControlSize::Small).disabled(at == 0);
    let back = ui2.a11y_label(&t!("Previous Line")).id(PREVIOUS_LINE);
    if icon_button(back, Icon::CHEVRON_LEFT).clicked {
      step = Some(-1);
    }

    ui.row(Style::new().w(px(w)).align(Align::Center, Align::Center), |ui| ui.text(of(at + 1), s));
    let ui2 = ui.control_size(ControlSize::Small).disabled(at + 1 == count);
    let on = ui2.a11y_label(&t!("Next Line")).id(NEXT_LINE);
    if icon_button(on, Icon::CHEVRON_RIGHT).clicked {
      step = Some(1);
    }
  });
  step
}

/// Row `i`'s line no one says, in `style`: a turn's space above.
fn line_note(ui: &mut Ui, i: usize, text: &str, style: TextStyle) {
  let top = if i == 0 { 0.0 } else { TURN_GAP };
  ui.col(Style::new().w(grow()).pads([top, BOX_X, 0.0, BOX_X]), |ui| ui.text(text, style));
}

/// An hourglass: a meeting waiting to be transcribed.
const HOURGLASS: Icon = Icon::new(concat!(
  "M7 3.5h10M7 20.5h10M8 3.5v3a4 4 0 0 0 1.6 3.2L12 12l2.4-2.3A4 4 0 0 0 16 6.5v-3",
  "M8 20.5v-3a4 4 0 0 1 1.6-3.2L12 12l2.4 2.3a4 4 0 0 1 1.6 3.2v3"
))
.symbol("hourglass");

/// A microphone struck through: Pause My Microphone.
const MIC_OFF: Icon = Icon::new(concat!(
  "M12 3.5a3 3 0 0 1 3 3V11a3 3 0 0 1-6 0V6.5a3 3 0 0 1 3-3zM6 11a6 6 0 0 0 12 0M12 17v3.5",
  "M4.5 4.5l15 15"
))
.symbol("mic.slash");

/// A square filled red: Stop Recording, apart from a checkbox.
const STOP_FILLED: Icon =
  Icon::filled("M7 5h10a2 2 0 0 1 2 2v10a2 2 0 0 1-2 2H7a2 2 0 0 1-2-2V7a2 2 0 0 1 2-2z")
    .symbol("stop.fill");

/// A clock's text `12:34` as `id`, its digits each as wide as the widest, so it doesn't jitter
/// as it counts: tabular, its colons as they are.
fn clock(ui: &mut Ui, id: &str, text: &str, style: TextStyle) {
  let digit = (0..10).map(|d| ui.measure(&d.to_string(), style)).fold(0.0, f32::max);
  // One text to assistive technology, its digits in it.
  ui.a11y_label(text).a11y(Id::of(id), Role::StaticText);
  ui.id(id).row(Style::new().align(Align::Start, Align::Center), |ui| {
    for c in text.chars() {
      let s = match c.is_ascii_digit() {
        true => Style::new().w(px(digit)).align(Align::Center, Align::Center),
        false => Style::new(),
      };
      ui.row(s, |ui| ui.text(c.to_string(), style.nowrap()));
    }
  });
}

/// Two people, one a step behind: the meetings' icon.
const PEOPLE: Icon = Icon::new(concat!(
  "M5.5 8.5a3.5 3.5 0 1 0 7 0a3.5 3.5 0 1 0-7 0M3 20a6 6 0 0 1 12 0",
  "M13 7.5a3 3 0 1 0 6 0a3 3 0 1 0-6 0M17 13.6a5.5 5.5 0 0 1 4 5.4"
))
.symbol("person.2");

#[cfg(test)]
mod tests {
  use super::*;

  /// Voices go on two lines at most; when not all fit, the last keeps room for "+N more", and
  /// one wider than a line has one of its own.
  #[test]
  fn the_strip_packs_two_lines_and_more() {
    let cases: [(&[f32], &[usize]); 5] = [
      (&[50.0], &[1]),
      (&[50.0, 50.0, 50.0], &[2, 1]),
      (&[50.0; 4], &[2, 2]),
      (&[50.0; 5], &[2, 1]),
      (&[200.0, 50.0, 100.0], &[1, 1]),
    ];
    for (widths, want) in cases {
      assert_eq!(pack(widths, 120.0, 4.0, 30.0), want, "{widths:?}");
    }
  }
}
