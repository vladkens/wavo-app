// Copyright (c) vladkens | MIT License | https://github.com/vladkens/wavo-app

//! The meetings: the sidebar's list by day, searched through their transcripts, with what they
//! come to under it, and the one selected at the right: its voices, each named in a popover, over
//! its text by speaker's turns; the one recording with its time and Stop Recording; one being
//! transcribed, waiting for a download, failed or unfinished with what can be done. Each page's
//! bar has Copy and the meeting's menu, as its row's right-click; several selected can be copied
//! and deleted at once.

use std::collections::HashSet;
use std::fs;
use std::hash::{DefaultHasher, Hash, Hasher};
use std::path::{Path, PathBuf};
use std::time::Duration;

use nimbo::a11y::Role;
use nimbo::{
  Align, AttributedString, Attributes, BorderedProminentButtonStyle, BorderlessButtonStyle, Button,
  ButtonRole, CMD, Cursor, Font, Icon, Id, Item, Key, List, Menu, Point, Rect, Selection, Style,
  TextStyle, ToolbarItemPlacement, Ui, UnitPoint, Weight, alpha, grow, px, t, tn,
};
use tracing::warn;

use super::dictations::{
  DiskSize, Foot, GREY_ROWS, HEAD_H, MORE, ROWS, STACK, compact, copy_icon, date_of, day_head,
  day_note, day_title, empty_state, folded, inks, item_error, list_foot, meta_style, show_in,
  thousands, title_block,
};
use super::models::{Download, size_text};
use super::{Ask, Delete, INSET, PAGE_X, Page, Wavo};
use crate::history::{Local, local_time, now_ms};
use crate::meeting::{self, Manifest, Side, State};
use crate::meeting_text::{self, Part, Person};
use crate::menu;
use crate::session::Request;

pub(super) const LIST: &str = "meetings";
const SEARCH: &str = "meeting-search";
const TRANSCRIPT: &str = "transcript";
const NAME: &str = "voice-name";
pub(super) const VOICES: &str = "voices";
pub(super) const MORE_VOICES: &str = "more-voices";
/// The yellow of a search's match, as Preview's and Safari's find.
const MARK: [f32; 4] = [1.0, 0.85, 0.3, 1.0];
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
  /// Its first line said, and the transcript folded for a search.
  first: String,
  text: String,
  /// Its transcript is on disk.
  transcript: bool,
}

/// The meeting shown, read whole.
struct Open {
  dir: PathBuf,
  key: u64,
  manifest: Manifest,
  parts: Vec<Part>,
  /// Who speaks, the one speaking longest first, and who says each part.
  people: Vec<Person>,
  by: Vec<Option<usize>>,
  rows: Vec<Row>,
}

/// A row of the transcript: a turn's head over the lines one person says in a row, or a part.
#[derive(Clone, Copy, Debug, PartialEq)]
enum Row {
  /// `person` (in [Open::people]) speaks from part `part` on.
  Head { person: usize, part: usize },
  /// An utterance, a dictation, or a line no one says (a pause, a sleep, no microphone).
  Part(usize),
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
  found_for: Option<(String, u64)>,
  pub(super) selected: Selection,
  open: Option<Open>,
  /// The voices being named (one name, one person: all of its voices) with what the popover
  /// points at, and the name typed.
  naming: Option<(Vec<u32>, Id)>,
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
  /// The window's size and the sidebar's share the strip was last packed at: another frame packs
  /// it at the width they make.
  packed: Option<(f32, f32, f32)>,
}

impl Meetings {
  pub(super) fn new(home: &Path) -> Self {
    Self { home: home.to_owned(), stale: true, ..Self::default() }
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
          let first = text.lines().find_map(said).unwrap_or_default();
          Listed { key: key(&dir), dir, manifest, first, text: folded(&text), transcript }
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
    let keys: HashSet<u64> = self.keys.iter().copied().collect();
    self.selected.retain(|k| keys.contains(&k));
    let at = if other { Some(0) } else { at };
    if let Some(i) = at.filter(|_| self.selected.is_empty() && !self.keys.is_empty()) {
      let i = i.min(self.keys.len() - 1);
      self.selected.select(self.keys[i], i);
    }

    self.found_for = Some(key);
  }

  /// The meeting shown: the one selected.
  fn shown(&self) -> Option<&Listed> {
    let [k] = self.selected.keys().collect::<Vec<_>>()[..] else { return None };
    self.list.iter().find(|l| l.key == k)
  }

  /// The selected meetings, newest first.
  fn chosen(&self) -> Vec<&Listed> {
    self.list.iter().filter(|l| self.selected.contains(l.key)).collect()
  }

  /// The selected meeting read whole, unless it is already.
  fn open(&mut self) {
    let Some(l) = self.shown() else { return };
    if self.open.as_ref().is_some_and(|o| o.dir == l.dir) || l.manifest.state != State::Done {
      return;
    }

    let (dir, key, manifest) = (l.dir.clone(), l.key, l.manifest.clone());
    let parts = match meeting::parts(&dir, &manifest) {
      Ok(parts) => parts,
      Err(e) => return warn!("meeting {}: {e:#}", dir.display()),
    };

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

    self.open = Some(Open { dir, key, manifest, parts, people, by, rows });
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

/// `32m`, `1h 2m`, `40s`.
fn length(ms: u64) -> String {
  compact(ms as i64)
}

/// The names the person gave the voices, each once.
fn people(m: &Manifest) -> Vec<String> {
  let mut names: Vec<String> = Vec::new();
  for n in m.names.values() {
    if !names.contains(n) {
      names.push(n.clone());
    }
  }

  names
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

/// `text` with every match of `query` (folded, as the search) on the search's yellow.
fn marked(text: &str, query: &str) -> AttributedString {
  let mut s = AttributedString::new();
  let lower = folded(text);
  // Folding keeps the length in chars, not always in bytes: matches by chars.
  let (chars, q): (Vec<char>, Vec<char>) = (text.chars().collect(), query.chars().collect());
  let low: Vec<char> = lower.chars().collect();
  let (mut i, mut from) = (0, 0);
  while !q.is_empty() && low.len() == chars.len() && i + q.len() <= low.len() {
    if low[i..i + q.len()] != q[..] {
      i += 1;
      continue;
    }

    let plain: String = chars[from..i].iter().collect();
    let hit: String = chars[i..i + q.len()].iter().collect();
    s.push(&plain, Attributes::new());
    s.push(&hit, Attributes::new().background(MARK).color([0.11, 0.11, 0.12, 1.0]));
    (i, from) = (i + q.len(), i + q.len());
  }

  let rest: String = chars[from..].iter().collect();
  s.push(&rest, Attributes::new());
  s
}

// MARK: Acts

/// What the buttons, the menus and the keys do to meetings.
enum Act {
  /// Copies the selected meetings' transcripts, the oldest first.
  Copy,
  Open(PathBuf),
  Reveal(PathBuf),
  Request(Request),
  /// Deleting the selection, asked first.
  Delete,
}

/// The items of a meeting's menu, its row's and its bar's ⋯.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum MeetingItem {
  Copy,
  Open,
  Reveal,
  Finish,
  Retry,
  Delete,
}

/// A meeting can go: it isn't recording, nor waiting to be transcribed or being transcribed.
fn deletable(l: &Listed, live: bool) -> bool {
  !live && !matches!(l.manifest.state, State::Stopped | State::Transcribing)
}

/// A meeting's menu: Copy Text, its transcript in the system's app, its folder; Finish an
/// unfinished one, Try Again a failed one; Delete.
fn meeting_menu(l: &Listed, live: bool) -> Menu<MeetingItem> {
  let done = l.manifest.state == State::Done && l.transcript;
  let mut items = vec![
    Item::button(MeetingItem::Copy, t!("Copy Text").as_str()).enabled(done),
    Item::button(MeetingItem::Open, t!("Open Transcript").as_str()).enabled(l.transcript),
    Item::button(MeetingItem::Reveal, &show_in()).enabled(l.dir.is_dir()),
  ];
  match l.manifest.state {
    State::Interrupted | State::Recording if !live => {
      items.extend([Item::Divider, Item::button(MeetingItem::Finish, t!("Finish").as_str())])
    }
    State::Failed => {
      items.extend([Item::Divider, Item::button(MeetingItem::Retry, t!("Try Again").as_str())])
    }
    _ => {}
  }

  let delete = Item::button(MeetingItem::Delete, t!("Delete…").as_str());
  items.extend([Item::Divider, delete.role(ButtonRole::Destructive).enabled(deletable(l, live))]);
  Menu::new(items)
}

/// The menu of a row among several selected: Copy Text and Delete, for all of them.
fn several_menu(chosen: &[&Listed], deletes: bool) -> Menu<MeetingItem> {
  let text = chosen.iter().any(|l| l.transcript && l.manifest.state == State::Done);
  let delete = Item::button(MeetingItem::Delete, t!("Delete…").as_str());
  Menu::new(vec![
    Item::button(MeetingItem::Copy, t!("Copy Text").as_str()).enabled(text),
    Item::Divider,
    delete.role(ButtonRole::Destructive).enabled(deletes),
  ])
}

/// The act of a menu's item on the meeting in `dir`.
fn item_act(item: MeetingItem, dir: &Path) -> Act {
  match item {
    MeetingItem::Copy => Act::Copy,
    MeetingItem::Open => Act::Open(dir.join(meeting::TRANSCRIPT)),
    MeetingItem::Reveal => Act::Reveal(dir.to_owned()),
    MeetingItem::Finish => Act::Request(Request::FinishMeeting(dir.to_owned())),
    MeetingItem::Retry => Act::Request(Request::RetryMeeting(dir.to_owned())),
    MeetingItem::Delete => Act::Delete,
  }
}

/// A meeting row's height: its two lines, 7 above and under them.
fn row_h(ui: &mut Ui) -> f32 {
  let t = ui.theme();
  let meta = meta_style(ui);
  ui.line_height(t.label()) + ui.line_height(meta) + 2.0 + 14.0
}

impl Wavo {
  /// The meeting in `dir` records now.
  fn live(&self, dir: &Path) -> bool {
    self.status.meeting.as_ref().is_some_and(|m| m.dir == dir)
  }

  /// All the selected meetings can go.
  fn selection_deletable(&self) -> bool {
    let chosen = self.meetings.chosen();
    !chosen.is_empty() && chosen.iter().all(|l| deletable(l, self.live(&l.dir)))
  }

  /// The search, then the meetings by day: the one recording first, those being transcribed;
  /// what they come to under them. A click selects one, Cmd and Shift several; a right-click
  /// opens the menu of the row, or of those selected; Cmd-C copies, Delete asks to delete them.
  pub(super) fn meeting_list(&mut self, ui: &mut Ui) {
    let pads = Style::new().w(grow()).pads([0.0, INSET, 6.0, INSET]);
    ui.col(pads, |ui| {
      let prompt = t!("Search meetings");
      ui.id(SEARCH).search_field(&mut self.meetings.search, prompt.as_str());
    });
    self.meetings.load();
    let m = &mut self.meetings;
    if m.found.is_empty() {
      let t = ui.theme();
      let empty = if m.search.trim().is_empty() { "" } else { t!("Nothing found").as_str() };
      let s = Style::new().grow().pad(16.0).align(Align::Center, Align::Start);
      ui.col(s, |ui| ui.text(empty, t.label().color(t.secondary())));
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
        (Key::Char('c'), m) if m == CMD => act = Some(Act::Copy),
        _ => ui.pass(list_id),
      }
    }

    // The days: where each starts among those found, its title, how many and how long.
    let now = now_ms();
    let mut days: Vec<(usize, String, usize, u64)> = Vec::new();
    for (i, &at) in m.found.iter().enumerate() {
      let started = &m.list[at].manifest;
      let title = day_title(date_of(started.started_at), now);
      match days.last_mut() {
        Some(d) if d.1 == title => (d.2, d.3) = (d.2 + 1, d.3 + started.duration_ms),
        _ => days.push((i, title, 1, started.duration_ms)),
      }
    }

    let starts: Vec<usize> = days.iter().map(|d| d.0).collect();
    let (grey, status) = (self.tab.is_some(), &self.status);
    let Meetings { list, selected, search, found, keys, .. } = m;
    let head = |ui: &mut Ui, g: usize| {
      let (_, title, n, ms) = &days[g];
      day_head(ui, title, &day_note(*n, *ms as i64));
    };
    let key = |i: usize| keys[i];
    let h = row_h(ui);
    let rows = List::new(found.len(), h).key(&key).multi().selection(selected);
    let frame = Style::new().grow().pads([0.0, 8.0, 8.0, 8.0]);
    let rows = rows.sections(&starts, HEAD_H, &head).style(frame);
    let row_style = Style::new().w(grow()).pads([7.0, 10.0, 7.0, 10.0]);
    let style = if grey { &GREY_ROWS } else { &ROWS };
    let meta = meta_style(ui);
    let ui_list = ui.list_style(style).a11y_label(&t!("Meetings")).id(LIST);
    let mut recording = false;
    let r =
      rows.row_style(row_style.align(Align::Start, Align::Center)).show(ui_list, |ui, row| {
        let l = &list[found[row.index]];
        let (ink, dim) = inks(ui, row, grey);
        let t = ui.theme();
        let when = local_time(l.manifest.started_at).map(Local::hm).unwrap_or_default();
        let live = status.meeting.as_ref().filter(|m| m.dir == l.dir);
        let length = length(l.manifest.duration_ms);
        let (title, sub) = match (live, l.manifest.state) {
          (Some(m), _) => {
            recording = true;
            let so_far = menu::clock(m.began.elapsed());
            (t!("Recording").to_string(), t!("{time} so far", time = so_far))
          }
          (None, State::Stopped | State::Transcribing) => {
            let percent = status.meetings.transcribing.filter(|_| oldest_stopped(list, &l.dir));
            let text = match percent {
              Some(p) => t!("Transcribing… {percent}%", percent = p),
              None => t!("Waits to be transcribed").to_string(),
            };
            (text, length)
          }
          (None, state) => {
            let text = match state {
              State::Failed => t!("The transcript failed").to_string(),
              State::Interrupted | State::Recording => t!("Unfinished").to_string(),
              _ if l.first.is_empty() => t!("Nothing was said").to_string(),
              _ => l.first.clone(),
            };
            let mut sub = vec![length];
            let people = people(&l.manifest);
            if !people.is_empty() {
              sub.push(people.join(", "));
            }

            (text, sub.join(" · "))
          }
        };
        ui.col(Style::new().w(grow()).gap(2.0), |ui| {
          ui.row(Style::new().w(grow()).gap(6.0).align(Align::Start, Align::Center), |ui| {
            if live.is_some() {
              let dot = if row.selected && row.focused && !grey { ink } else { t.danger() };
              ui.el(Style::new().w(px(7.0)).h(px(7.0)).radius(3.5).bg(dot));
            }

            let title_style = match live {
              Some(_) => TextStyle::new(t.bold(), ink),
              None => t.label().color(ink),
            };
            ui.col(Style::new().w(grow()).min_w(0.0), |ui| {
              ui.text(title, title_style.line_limit(1))
            });
            ui.text(&when, meta.color(dim));
          });
          ui.text(sub, meta.color(dim).line_limit(1));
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
      act = Some(Act::Delete);
    }

    if !self.meetings.selected.is_empty() {
      let deletes = self.selection_deletable();
      let menu = || {
        let chosen = self.meetings.chosen();
        match chosen[..] {
          [l] => meeting_menu(l, self.live(&l.dir)),
          _ => several_menu(&chosen, deletes),
        }
      };
      if let Some(item) = ui.context_menu(r.id, menu) {
        let dir = self.meetings.chosen().first().map(|l| l.dir.clone()).unwrap_or_default();
        act = Some(item_act(item, &dir));
      }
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
        let t = ui.theme();
        let s = Style::new().grow().center();
        let none = match self.meetings.found.is_empty() {
          true => t!("Nothing found"),
          false => t!("No meeting selected"),
        };
        ui.col(s, |ui| ui.text(none, t.body().color(t.secondary())));
        return;
      }

      let place = match () {
        _ if cfg!(target_os = "macos") => t!("Wavo’s menu in the menu bar"),
        _ => t!("Wavo’s icon in the system tray"),
      };
      let text = t!(
        "Choose Record Meeting in {place}, or turn on Record calls automatically: your microphone \
        and the other side are written down by speaker.",
        place
      );
      empty_state(ui, PEOPLE, &t!("No meetings yet"), &text, |_| {});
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

  /// The bar of the meeting in `dir`: its title, then Stop Recording while it records, Copy and
  /// its menu; what went wrong with it under the bar.
  fn meeting_bar(&mut self, ui: &mut Ui, dir: &Path, title: impl Fn(&Self, &mut Ui)) {
    let live = self.live(dir);
    let (copy, copied) = copy_icon(ui, self.meetings.copied);
    let (mut act, mut stop) = (None, false);
    ui.toolbar(|ui| {
      ui.toolbar_item(ToolbarItemPlacement::Navigation, |ui| title(self, ui));
      ui.toolbar_item(ToolbarItemPlacement::PrimaryAction, |ui| {
        let Some(l) = self.meetings.shown() else { return };
        if live {
          let label = t!("Stop Recording");
          let b = Button::new(label.as_str()).icon(Icon::STOP);
          stop = b.show(ui.button_style(&BorderlessButtonStyle).id("stop-recording")).clicked;
        }

        let text = l.manifest.state == State::Done && l.transcript;
        let ui2 = ui.help(&copied).a11y_label(&copied).disabled(!text);
        if ui2.id("copy").icon_button(copy).clicked {
          act = Some(Act::Copy);
        }

        let r = ui.help(t!("More").as_str()).id("more").icon_button(MORE);
        let at =
          r.clicked.then(|| ui.rect(r.id)).flatten().map(|b| Point::new(b.x, b.y + b.h + 4.0));
        if let Some(item) = ui.context_menu_at(r.id, at, || meeting_menu(l, live)) {
          act = Some(item_act(item, &l.dir));
        }
      });
    });
    if stop {
      self.meetings.error = None;
      self.shell.history(Request::StopMeeting);
    }

    if let Some((_, error)) = self.meetings.error.as_ref().filter(|(d, _)| d == dir) {
      item_error(ui, "meeting-error", error);
    }

    self.meeting_act(ui, act);
  }

  /// The time since the start, big, and the devices; Stop Recording in the bar.
  fn recording_page(&mut self, ui: &mut Ui, dir: &Path) {
    let Some(m) = self.status.meeting.clone() else { return };
    let t = ui.theme();
    let since = local_time(now_ms() - m.began.elapsed().as_millis() as i64).map(Local::hm);
    let sub = t!("since {time}", time = since.unwrap_or_default());
    self.meeting_bar(ui, dir, |_, ui| title_block(ui, &t!("Recording"), &sub));
    ui.request_frame_in(Duration::from_secs(1));
    let s = Style::new()
      .grow()
      .pads([0.0, PAGE_X, 60.0, PAGE_X])
      .gap(22.0)
      .align(Align::Center, Align::Center);
    ui.col(s, |ui| {
      ui.row(Style::new().gap(14.0).align(Align::Center, Align::Center), |ui| {
        ui.el(Style::new().w(px(12.0)).h(px(12.0)).radius(6.0).bg(t.danger()));
        let big = TextStyle::new(Font::mono(40.0).weight(Weight::Medium), t.text()).nowrap();
        ui.id("meeting-time").text(menu::clock(m.began.elapsed()), big);
      });
      ui.col(Style::new().gap(6.0).align(Align::Start, Align::Start), |ui| {
        let line = |ui: &mut Ui, what: &str, device: &str| {
          ui.row(Style::new().gap(8.0), |ui| {
            ui.text(what, t.label().color(t.secondary()));
            let device = if device.is_empty() { t!("none").to_string() } else { device.to_owned() };
            ui.text(device, t.label().line_limit(1));
          });
        };
        line(ui, &t!("Your microphone"), &m.mic);
        line(ui, &t!("The other side"), &m.system);
      });
      let note = t!("The text by speaker appears here once the meeting is transcribed.");
      let note = match self.settings.meetings_record_calls && cfg!(target_os = "macos") {
        true => format!("{}\n{note}", t!("Stops by itself when the call ends.")),
        false => note.to_string(),
      };
      ui.text(note, TextStyle::new(t.font().size(12.0), t.secondary()));
    });
  }

  /// A stopped meeting before its text: how far the transcription is, or the download it waits
  /// for: its progress, or why it failed and Retry.
  fn waiting_page(&mut self, ui: &mut Ui, dir: &Path) {
    let t = ui.theme();
    let percent =
      self.status.meetings.transcribing.filter(|_| oldest_stopped(&self.meetings.list, dir));
    self.meeting_bar(ui, dir, Self::meeting_title);
    let waits = self.status.meetings.waits_for.filter(|_| percent.is_none());
    let state = waits.and_then(|m| self.shell.download_state(m.name));
    let small = TextStyle::new(t.font().size(12.0), t.secondary());
    let mut retry = false;
    let s = Style::new().grow().pad(40.0).gap(10.0).align(Align::Center, Align::Center);
    ui.col(s, |ui| {
      let text = match (percent, waits) {
        (Some(p), _) => t!("Transcribing… {percent}%", percent = p),
        (None, Some(m)) if m.vad() => t!("Waits for the speech detector to download").to_string(),
        (None, Some(_)) => t!("Waits for the speaker model to download").to_string(),
        (None, None) => t!("Waits to be transcribed").to_string(),
      };
      ui.text(text, TextStyle::new(t.bold(), t.text()));
      let bar =
        |ui: &mut Ui, k: Option<f32>| ui.col(Style::new().w(px(220.0)), |ui| ui.progress(k));
      match (percent, &state) {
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
          let s = small.color(t.danger());
          ui.col(Style::new().max_w(380.0), |ui| ui.text(t!("Could not download: {e}", e), s));
          retry = ui.id("meeting-retry-download").button(t!("Retry").as_str()).clicked;
        }
        (None, None) => {}
      }

      ui.text(
        t!("The text by speaker appears here when it’s done."),
        t.label().color(t.secondary()),
      );
    });
    if let (true, Some(m)) = (retry, waits) {
      self.shell.download(m);
    }
  }

  /// A failed or unfinished meeting: why, and what can be done.
  fn broken_page(&mut self, ui: &mut Ui, dir: &Path, state: State) {
    let t = ui.theme();
    self.meeting_bar(ui, dir, Self::meeting_title);
    let failed = self.status.meetings.failed.iter().find(|f| f.dir == dir).cloned();
    let mut act = None;
    let s = Style::new().grow().pad(40.0).gap(10.0).align(Align::Center, Align::Center);
    ui.col(s, |ui| {
      let (title, text) = match (state, &failed) {
        (State::Failed, Some(f)) => (t!("The transcript failed"), f.error.clone()),
        (State::Failed, None) => (t!("The transcript failed"), String::new()),
        _ => (
          t!("Unfinished meeting"),
          t!("Wavo quit while recording it. Finish transcribes what was recorded.").to_string(),
        ),
      };
      ui.text(title, TextStyle::new(t.bold(), t.text()));
      ui.col(Style::new().max_w(380.0), |ui| ui.text(text, t.label().color(t.secondary())));
      ui.row(Style::new().gap(8.0).pads([6.0, 0.0, 0.0, 0.0]), |ui| {
        let again = match state {
          State::Failed => (t!("Try Again"), Request::RetryMeeting(dir.to_owned())),
          _ => (t!("Finish"), Request::FinishMeeting(dir.to_owned())),
        };
        let delete = Button::new(t!("Delete…").as_str()).role(ButtonRole::Destructive);
        if delete.show(ui.id("meeting-delete")).clicked {
          act = Some(Act::Delete);
        }

        let ui = ui.button_style(&BorderedProminentButtonStyle);
        if ui.id("meeting-again").button(again.0.as_str()).clicked {
          act = Some(Act::Request(again.1));
        }
      });
    });
    self.meeting_act(ui, act);
  }

  /// The meeting's day and time over its length.
  fn meeting_title(&self, ui: &mut Ui) {
    let Some(l) = self.meetings.shown() else { return };
    let m = &l.manifest;
    let when = local_time(m.started_at).map(Local::hm).unwrap_or_default();
    let title = format!("{}, {when}", day_title(date_of(m.started_at), now_ms()));
    let mut sub = length(m.duration_ms);
    if !m.tracks.them.device.is_empty() {
      sub = t!("{length} · {app}", length = sub, app = m.tracks.them.device);
    }

    title_block(ui, &title, &sub);
  }

  /// Several selected: how many, how long, and Copy and Delete for all of them.
  fn several_meetings(&mut self, ui: &mut Ui) {
    ui.toolbar(|_| {});
    let chosen = self.meetings.chosen();
    let n = chosen.len();
    let ms: u64 = chosen.iter().map(|l| l.manifest.duration_ms).sum();
    let text = chosen.iter().any(|l| l.transcript && l.manifest.state == State::Done);
    let deletes = self.selection_deletable();
    let title = tn!("{count} meeting", "{count} meetings", n, count = thousands(n));
    let (copy, copied) = copy_icon(ui, self.meetings.copied);
    let mut act = None;
    empty_state(ui, STACK, &title, &length(ms), |ui| {
      ui.el(Style::new().h(px(8.0)));
      ui.row(Style::new().gap(8.0), |ui| {
        let ui2 = ui.a11y_label(&copied).disabled(!text);
        if Button::new(t!("Copy").as_str()).icon(copy).show(ui2.id("copy-several")).clicked {
          act = Some(Act::Copy);
        }

        let delete = Button::new(t!("Delete…").as_str()).role(ButtonRole::Destructive);
        if delete.show(ui.disabled(!deletes).id("delete-several")).clicked {
          act = Some(Act::Delete);
        }
      });
    });
    self.meeting_act(ui, act);
  }

  /// Asks to delete the selected meetings, when all of them can go.
  fn ask_delete_meetings(&mut self) {
    if !self.selection_deletable() {
      return;
    }

    let dirs: Vec<PathBuf> = self.meetings.chosen().iter().map(|l| l.dir.clone()).collect();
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
      Act::Copy => {
        let chosen = self.meetings.chosen();
        let done = chosen.iter().rev().filter(|l| l.manifest.state == State::Done);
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
      Act::Delete => self.ask_delete_meetings(),
    }
  }

  /// Under the list: a note about the meetings for a while, else what they come to; the list's ⋯
  /// with the meetings' folder.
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
      None if m.list.is_empty() => Foot::Lines(t!("No meetings").to_string(), String::new()),
      None => {
        let n = m.list.len();
        let ms: u64 = m.list.iter().map(|l| l.manifest.duration_ms).sum();
        let (count, total) = (thousands(n), length(ms));
        let line = tn!("{count} meeting · {total}", "{count} meetings · {total}", n, count, total);
        let dir = m.home.join(meeting::FOLDER);
        let mut under = Vec::new();
        under.extend(m.size.get(ui, &dir, m.reads).map(size_text));
        let first = m.list.iter().map(|l| l.manifest.started_at).filter(|&t| t > 0).min();
        let since = first.and_then(local_time).map(|l| l.day_month_year());
        under.extend(since.map(|since| t!("since {since}", since)));
        Foot::Lines(line, under.join(" · "))
      }
    };
    let (at, _) = list_foot(ui, "meetings-more", &foot);
    let dir = self.meetings.home.join(meeting::FOLDER);
    let menu = || Menu::new(vec![Item::button((), &show_in()).enabled(dir.is_dir())]);
    if ui.context_menu_at(Id::of("meetings-more"), at, menu).is_some() {
      self.shell.reveal(&dir);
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
      empty_state(ui, PEOPLE, &t!("Could not read the meeting"), &t!("See the log."), |_| {});
      return;
    }

    self.voices_bar(ui);
    ui.el(Style::new().w(grow()).h(px(1.0)).bg(t.line()));
    self.transcript(ui);
  }

  /// Who speaks, the one speaking longest first, each with how long: on as many lines as
  /// [LINES], the rest under "+N more". A click on a voice of "Them" names it.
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
            let named = !p.voices.is_empty();
            let on = named && (ui.hovered(id) || m.naming.as_ref().is_some_and(|n| n.1 == id));
            let s = Style::new().pads([3.0, CHIP_X, 3.0, CHIP_X]).gap(5.0).radius(6.0);
            let s = if on { s.bg(fill) } else { s };
            let s = if named { s.hit().cursor(Cursor::Pointer) } else { s };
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

            if named {
              ui.a11y_label(&p.name).a11y(id, Role::Button);
              if ui.clicked(id) {
                clicked = Some((p.voices.clone(), id));
              }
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
          let named = !p.voices.is_empty();
          let s = Style::new().w(grow()).pads([4.0, 8.0, 4.0, 8.0]).gap(12.0).radius(5.0);
          let s = if named && ui.hovered(id) { s.bg(fill) } else { s };
          let s = if named { s.hit().cursor(Cursor::Pointer) } else { s };
          ui.with_id(id).row(s.align(Align::Start, Align::Center), |ui| {
            let ink = if p.side == Side::Me { t.accent() } else { t.text() };
            ui.col(Style::new().w(grow()), |ui| ui.text(&p.name, name.color(ink).line_limit(1)));
            ui.text(compact(p.ms as i64), time);
          });
          if named {
            ui.a11y_label(&p.name).a11y(id, Role::Button);
            if ui.clicked(id) {
              picked = Some(p.voices.clone());
            }
          }
        }
      });
    });
    m.more = open;
    if let Some(voices) = picked {
      m.more = false;
      clicked = Some((voices, Id::of(MORE_VOICES).key("frame")));
    }

    if let Some((voices, anchor)) = clicked {
      self.name_voices(voices, anchor);
    }
  }

  /// Opens the popover that names `voices` at `anchor`, or closes it when it is open there.
  fn name_voices(&mut self, voices: Vec<u32>, anchor: Id) {
    let m = &mut self.meetings;
    if m.naming.as_ref().is_some_and(|n| n.0 == voices && n.1 == anchor) {
      m.naming = None;
      return;
    }

    let Some(o) = &m.open else { return };
    let given = o.manifest.names.iter().find(|(v, _)| voices.contains(v)).map(|(_, n)| n);
    m.name = given.cloned().unwrap_or_default();
    (m.naming, m.more) = (Some((voices, anchor)), false);
  }

  /// The popover that names the voices being named: what they said most at once, the name,
  /// Return.
  fn name_popover(&mut self, ui: &mut Ui) {
    let m = &mut self.meetings;
    let (Some((voices, anchor)), Some(o)) = (m.naming.clone(), &m.open) else { return };
    let Some(p) = o.people.iter().find(|p| p.voices == voices) else {
      m.naming = None;
      return;
    };

    let t = ui.theme();
    let said = o.parts.iter().filter_map(|p| match p {
      Part::Said { speaker: Some(s), text, .. } if voices.contains(s) => Some(text),
      _ => None,
    });
    let quote = said.max_by_key(|text| text.len()).map(|q| crate::history::shorten(q, 120));
    let (mut shown, mut done, mut cancelled, name) = (true, false, false, p.name.clone());
    let field = &mut m.name;
    ui.popover(anchor, &mut shown, |ui| {
      ui.col(Style::new().w(px(282.0)).gap(6.0), |ui| {
        ui.text(t!("Who is {name}?", name), TextStyle::new(t.bold(), t.text()));
        if let Some(q) = &quote {
          let s = TextStyle::new(t.font().size(12.0), t.secondary()).line_limit(3);
          ui.text(format!("“{q}”"), s);
        }

        ui.el(Style::new().h(px(4.0)));
        let r = ui.autofocus().id(NAME).text_field(field, t!("Name").as_str());
        let note =
          t!("Return names every line of this voice. Two voices with one name become one person.");
        ui.text(note, TextStyle::new(t.font().size(11.5), t.secondary()));
        (done, cancelled) = (r.submitted, r.cancelled);
      });
    });
    // Escape in the field: the popover leaves it to the field.
    shown &= !cancelled;
    if done {
      let name = m.name.trim().to_owned();
      if let Some(o) = &m.open {
        for &v in &voices {
          if let Err(e) = meeting::name_voice(&o.dir, v, &name) {
            warn!("meeting: {e:#}");
          }
        }
      }

      shown = false;
      m.changed();
    }

    if !shown {
      m.naming = None;
    }
  }

  /// The text by turns: who speaks and when, a name to click to name the voice, over the lines
  /// they say in a row, each with its menu; a dictation in a box saying where it went; a pause,
  /// a sleep or no microphone as a line of its own. Only the rows in view are built. A search's
  /// matches marked, its first line on a yellow ground, scrolled to.
  fn transcript(&mut self, ui: &mut Ui) {
    let t = ui.theme();
    let m = &mut self.meetings;
    let Some(o) = &m.open else { return };
    if o.rows.is_empty() {
      let s = Style::new().grow().pad(40.0).align(Align::Center, Align::Center);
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
    let (area, rows) = (Id::of((TRANSCRIPT, o.key)), Id::of(("rows", o.key)));
    let fill = alpha(t.text(), 0.08);
    let naming = m.naming.as_ref().map(|n| n.1);
    let head = TextStyle::new(t.bold().size(13.0), t.text()).line_limit(1);
    let when = TextStyle::new(t.font().size(13.0), t.secondary()).nowrap();
    let body = TextStyle::new(t.font().size(14.0), t.text()).line_h(21.0);
    let note = TextStyle::new(t.font().size(12.0), t.secondary());
    let (mut clicked, mut act) = (None, None);
    ui.with_id(area).scroll_area(Style::new().grow(), |ui| {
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
              let id = Id::of(("who", o.key, part));
              let named = !p.voices.is_empty();
              let top = if i == 0 { 0.0 } else { TURN_GAP };
              let line = Style::new().pads([top, BOX_X, 0.0, BOX_X - 4.0]);
              ui.row(line.align(Align::Start, Align::Center), |ui| {
                let on = named && (ui.hovered(id) || naming == Some(id));
                let s = Style::new().pads([1.0, 4.0, 1.0, 4.0]).radius(4.0);
                let s = if on { s.bg(fill) } else { s };
                let s = if named { s.hit().cursor(Cursor::Pointer) } else { s };
                let ink = if p.side == Side::Me { t.accent() } else { t.text() };
                ui.with_id(id).row(s, |ui| ui.text(&p.name, head.color(ink)));
                ui.text(format!("· {}", at(o.parts[part].start_ms())), when);
              });
              if named {
                ui.a11y_label(&p.name).a11y(id, Role::Button);
                if ui.clicked(id) {
                  clicked = Some((p.voices.clone(), id));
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
                let s = match (found == Some(part), dictation) {
                  (true, _) => s.bg(alpha(MARK, 0.22)).radius(6.0),
                  (false, Some(_)) => s.bg(alpha(t.text(), 0.05)).radius(8.0),
                  (false, None) => s,
                };
                ui.col(Style::new().w(grow()).pads([top, 0.0, 0.0, 0.0]), |ui| {
                  ui.with_id(id).col(s, |ui| {
                    if let Some(d) = dictation {
                      let into = match &d.app {
                        Some(app) => t!("Dictated into {app}", app),
                        None => t!("Dictated").to_string(),
                      };
                      ui.text(into, TextStyle::new(t.font().size(11.5), t.secondary()));
                    }

                    match !query.is_empty() && folded(text).contains(&query) {
                      true => ui.selectable_text(&marked(text, &query), body),
                      false => ui.selectable_text(text.as_str(), body),
                    };
                  });
                });
                let rename = o.by[part].map(|p| &o.people[p]).filter(|p| !p.voices.is_empty());
                let picked = ui.context_menu(id, || {
                  let mut items = vec![Item::button(LineAct::Copy, t!("Copy").as_str())];
                  if let Some(p) = rename {
                    items.push(Item::Divider);
                    items.push(Item::button(LineAct::Name, &t!("Rename {name}…", name = p.name)));
                  }

                  Menu::new(items)
                });
                if let Some(a) = picked {
                  act = Some((a, part, rename.map(|p| p.voices.clone())));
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

    // The first match in view: its turn built, then the line in the middle.
    if m.reveal {
      let row = found.and_then(|f| o.rows.iter().position(|r| *r == Row::Part(f)));
      match (row, found.and_then(|f| ui.rect(part_id(o.key, f))), ui.scroll(area)) {
        (None, ..) => m.reveal = false,
        (Some(_), Some(r), Some(sc)) => {
          let y = r.y - sc.viewport.y + sc.offset.y;
          ui.reveal(area, Rect::new(0.0, y, r.w, r.h), Some(UnitPoint::CENTER));
          m.reveal = false;
        }
        (Some(row), ..) => {
          ui.reveal_item(rows, row, Some(UnitPoint::CENTER));
          ui.request_frame();
        }
      }
    }

    match act {
      Some((LineAct::Copy, part, _)) => {
        if let Some(Part::Said { text, .. }) = o.parts.get(part) {
          ui.clipboard().write(text.as_str().into());
        }
      }
      Some((LineAct::Name, part, Some(voices))) => clicked = Some((voices, part_id(o.key, part))),
      _ => {}
    }

    if let Some((voices, anchor)) = clicked {
      self.name_voices(voices, anchor);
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
      m.selected.select(m.list[i].key, i);
    }
  }
}

/// What a line's menu does.
#[derive(Clone, Copy, Debug, PartialEq)]
enum LineAct {
  Copy,
  Name,
}

/// Row `i`'s line no one says, in `style`: a turn's space above.
fn line_note(ui: &mut Ui, i: usize, text: &str, style: TextStyle) {
  let top = if i == 0 { 0.0 } else { TURN_GAP };
  ui.col(Style::new().w(grow()).pads([top, BOX_X, 0.0, BOX_X]), |ui| ui.text(text, style));
}

/// Whether `dir` is the oldest meeting waiting to be transcribed: the one being transcribed.
fn oldest_stopped(list: &[Listed], dir: &Path) -> bool {
  let mut waiting =
    list.iter().filter(|l| matches!(l.manifest.state, State::Stopped | State::Transcribing));
  waiting.next_back().is_some_and(|l| l.dir == dir)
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
