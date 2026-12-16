// Copyright (c) vladkens | MIT License | https://github.com/vladkens/wavo-app

//! The dictations: the sidebar's list by day, searched, and the one selected at the right, its
//! whole text with Play, Copy and the rest in a menu.

use std::collections::HashSet;
use std::ops::Range;
use std::path::{Path, PathBuf};
use std::rc::Rc;
use std::time::Duration;

use nimbo::{
  Align, Button, ButtonRole, FileDialog, Icon, Item, List, ListConfiguration, ListStyle, Menu,
  Point, Selection, Style, TextStyle, ToolbarItemPlacement, Ui, alpha, grow, open, px, t, tn,
};
use tracing::warn;

use super::models::{Export, Import, Transfer, size_text};
use super::{Ask, Delete, INSET, PAGE_X, Wavo};
use crate::audio::Playback;
use crate::history::{Entry, History, Local, fold, local_time, now_ms};
use crate::session::{Request, label};
use crate::transfer::Imported;

/// How long a search waits for the typing to stop.
const SEARCH_WAIT: Duration = Duration::from_millis(150);
/// How long a note stands under the list.
const NOTE_TIME: Duration = Duration::from_secs(4);
pub(super) const LIST: &str = "dictations";
const SEARCH: &str = "dictation-search";
pub(super) const MORE: Icon =
  Icon::new(concat!("M3 12a9 9 0 1 0 18 0a9 9 0 1 0-18 0", "M7.6 12h.1M12 12h.1M16.4 12h.1"))
    .symbol("ellipsis.circle");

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
  /// Their days: each one's entries.
  days: Vec<(Day, Range<usize>)>,
  /// What the entries were loaded for: the search and the revision.
  loaded: Option<(String, u64)>,
  /// The search as typed last, and when ([Ui::now]).
  typed: Option<(String, Duration)>,
  playing: Option<(i64, Playback)>,
  /// The dictation shown, by id.
  pub(super) selected: Selection,
  /// What the line under the list says for [NOTE_TIME], and since when: an error, "Copied".
  note: Option<(String, Duration)>,
  /// A note from outside a frame (a request that failed on its thread), stamped when it shows.
  pub(super) said: Option<String>,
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
  /// result until it stays the same for [SEARCH_WAIT]. Returns how long it still waits.
  fn load(&mut self, now: Duration) -> Option<Duration> {
    let search = self.search.trim().to_owned();
    if self.typed.as_ref().is_none_or(|(s, _)| *s != search) {
      self.typed = Some((search.clone(), now));
    }

    let since = self.typed.as_ref().map_or(SEARCH_WAIT, |(_, at)| now.saturating_sub(*at));
    let other = self.loaded.as_ref().is_some_and(|(s, _)| *s != search);
    if other && since < SEARCH_WAIT {
      return Some(SEARCH_WAIT - since);
    }

    let key = (search, self.revision);
    if self.loaded.as_ref() == Some(&key) {
      return None;
    }

    self.loaded = Some(key.clone());
    let Some(history) = &self.db else {
      self.note = Some((t!("Could not open the history: see the log").to_string(), now));
      return None;
    };

    // All of them: 86k entries read in about 0.1 s.
    match history.db.get_page(&key.0, i64::MAX as usize) {
      Ok(entries) => {
        let read: HashSet<u64> = entries.iter().map(|e| e.id as u64).collect();
        self.selected.retain(|k| read.contains(&k));
        (self.days, self.entries) = (days(&entries), entries);
      }
      Err(e) => {
        self.note = Some((t!("Could not read the history: {e}", e = format!("{e:#}")), now))
      }
    }

    None
  }

  /// The dictation shown.
  fn shown(&self) -> Option<&Entry> {
    let id = self.selected.keys().next()? as i64;
    self.entries.iter().find(|e| e.id == id)
  }

  /// The recording playing ended, or could not play: the speakers are let go.
  pub(super) fn played(&mut self) {
    if let Some((_, p)) = self.playing.take_if(|(_, p)| !p.playing())
      && let Some(e) = p.error()
    {
      self.said = Some(t!("Could not play the recording: {e}", e));
    }
  }
}

/// The days of `entries`, newest first, each with its entries.
fn days(entries: &[Entry]) -> Vec<(Day, Range<usize>)> {
  let mut days: Vec<(Day, Range<usize>)> = Vec::new();
  for (i, e) in entries.iter().enumerate() {
    let day = date_of(e.created_at);
    match days.last_mut() {
      Some((d, r)) if *d == day => r.end = i + 1,
      _ => days.push((day, i..i + 1)),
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

/// `4.2 s`, `1:15`.
pub(super) fn duration_text(ms: i64) -> String {
  if ms < 60_000 {
    // Translators: seconds, short: "4.2 s".
    return t!("{seconds} s", seconds = format!("{:.1}", ms as f64 / 1000.0));
  }

  let s = ms / 1000;
  format!("{}:{:02}", s / 60, s % 60)
}

/// What an entry without text shows, here and in the tray's: `no text · whisper-tiny`, the model
/// that tried it last.
pub(super) fn no_text(tried_model: Option<&str>) -> String {
  match tried_model {
    Some(model) => t!("no text · {model}", model = label(model)),
    None => t!("no text").to_string(),
  }
}

/// A row's text: the dictation's, else [no_text]; one being transcribed has none yet.
fn row_text(e: &Entry, working: bool) -> String {
  if working && e.text.is_empty() {
    return t!("Transcribing…").to_string();
  }

  if e.text.is_empty() {
    return no_text(e.tried_model.as_deref());
  }

  e.text.chars().take(300).map(|c| if c.is_control() { ' ' } else { c }).collect()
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

/// The archive Export suggests, to the second: `wavo-export-2026-10-26-03-15-22.zip`.
fn export_name(ms: i64) -> String {
  let Some(t) = local_time(ms) else { return "wavo-export.zip".into() };
  let (y, mo, d, h, mi, s) = (t.year, t.month, t.day, t.hour, t.minute, ms / 1000 % 60);
  format!("wavo-export-{y:04}-{mo:02}-{d:02}-{h:02}-{mi:02}-{s:02}.zip")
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

/// What the export or the import says under the list while it runs, once it ended, or failed.
fn transfer_text(export: Option<Export>, import: Option<Import>) -> Option<String> {
  let running = |done: u64, total: u64| match total {
    0 => None,
    _ => Some(format!("{:.0}%", done as f64 * 100.0 / total as f64)),
  };
  match (export, import) {
    (Some(Transfer::Running { done, total }), _) => {
      Some(t!("Exporting… {done}", done = running(done, total).unwrap_or_default()))
    }
    (_, Some(Transfer::Running { done, total })) => {
      Some(t!("Importing… {done}", done = running(done, total).unwrap_or_default()))
    }
    (Some(Transfer::Failed(e)), _) => Some(t!("Could not export: {e}", e)),
    (_, Some(Transfer::Failed(e))) => Some(t!("Could not import: {e}", e)),
    (Some(Transfer::Done((file, size))), _) => {
      let name = file.file_name().unwrap_or_default().to_string_lossy().into_owned();
      Some(t!("Exported {name} · {size}", name, size = size_text(size)))
    }
    (_, Some(Transfer::Done(r))) => Some(imported_text(&r)),
    (None, None) => None,
  }
}

/// What the page's buttons and menu do.
enum Act {
  Copy(String),
  Play(i64),
  Stop,
  Reveal(i64),
  Request(Request),
  Delete,
  DeleteAll,
  Export,
  Import,
}

/// The More menu's items.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum More {
  Retranscribe,
  Restore,
  Reveal,
  Export,
  Import,
  Delete,
  DeleteAll,
}

/// The sidebar's rows, as Mail's: the selected one in the accent, grey while the settings show in
/// its place; the hovered one tinted.
pub(super) struct Rows {
  pub(super) grey: bool,
}

pub(super) const ROWS: Rows = Rows { grey: false };
pub(super) const GREY_ROWS: Rows = Rows { grey: true };

impl ListStyle for Rows {
  fn make_body<'a>(&self, ui: &mut Ui<'a>, mut c: ListConfiguration<'_, 'a>) {
    let (t, accent) = (ui.theme(), ui.controls_theme().accent());
    let fill = alpha(t.text(), 0.08);
    let grey = self.grey;
    ui.scroll_area(c.frame(), |ui| {
      c.rows(ui, |ui, mut r| {
        let hot = ui.hot(r.id(), r.is_hovered() && !r.is_selected());
        let bg = match r.is_selected() {
          true if grey => fill,
          true => accent,
          false => alpha(t.text(), 0.04 * hot),
        };
        ui.row(r.frame().radius(8.0).bg(bg), |ui| r.content(ui));
      })
    });
  }
}

/// A row's two inks, its text's and its meta's: white on the accent.
pub(super) fn inks(ui: &Ui, selected: bool, grey: bool) -> (nimbo::Color, nimbo::Color) {
  let t = ui.theme();
  match selected && !grey {
    true => (ui.controls_theme().on_accent(), alpha(ui.controls_theme().on_accent(), 0.8)),
    false => (t.text(), t.secondary()),
  }
}

/// The height of a row of two lines of text over a line of meta.
pub(super) fn row_h(ui: &mut Ui) -> f32 {
  let t = ui.theme();
  let text = ui.line_height(t.label());
  let meta = ui.line_height(TextStyle::new(t.font().size(11.0), t.secondary()));
  2.0 * text + 2.0 + meta + 15.0
}

/// A day's header in the sidebar.
pub(super) fn day_head(ui: &mut Ui, title: &str) {
  let t = ui.theme();
  let s = TextStyle::new(t.font().size(11.0).weight(nimbo::Weight::Semibold), t.secondary());
  ui.text(title, s.line_limit(1));
}

impl Wavo {
  /// The search, then the dictations by day: a click shows one at the right.
  pub(super) fn dictation_list(&mut self, ui: &mut Ui) {
    let pads = Style::new().w(grow()).pads([0.0, INSET, 6.0, INSET]);
    ui.col(pads, |ui| {
      let prompt = t!("Search dictations");
      ui.id(SEARCH).search_field(&mut self.dictations.search, prompt.as_str());
    });
    if let Some(wait) = self.dictations.load(ui.now()) {
      ui.request_frame_in(wait);
    }

    let d = &mut self.dictations;
    if d.selected.is_empty()
      && let Some(e) = d.entries.first()
    {
      d.selected.select(e.id as u64, 0);
    }

    if d.entries.is_empty() {
      let t = ui.theme();
      let empty = match d.search.trim().is_empty() {
        true => "",
        false => t!("Nothing found").as_str(),
      };
      let s = Style::new().grow().pad(16.0).align(Align::Center, Align::Start);
      ui.col(s, |ui| ui.text(empty, t.label().color(t.secondary())));
      return;
    }

    let now = now_ms();
    let (grey, status) = (self.tab.is_some(), &self.status);
    let Dictations { entries, days, selected, .. } = d;
    let starts: Vec<usize> = days.iter().map(|(_, r)| r.start).collect();
    let titles: Vec<String> = days.iter().map(|(day, _)| day_title(*day, now)).collect();
    let head = |ui: &mut Ui, g: usize| day_head(ui, &titles[g]);
    let key = |i: usize| entries[i].id as u64;
    let h = row_h(ui);
    let list = List::new(entries.len(), h).key(&key).selection(selected);
    let list =
      list.sections(&starts, 28.0, &head).style(Style::new().grow().pads([0.0, 8.0, 8.0, 8.0]));
    let row = Style::new()
      .w(grow())
      .pads([7.0, 10.0, 8.0, 10.0])
      .gap(2.0)
      .align(Align::Start, Align::Start);
    let style = if grey { &GREY_ROWS } else { &ROWS };
    let ui = ui.list_style(style).a11y_label(&t!("Dictations")).id(LIST);
    let r = list.row_style(row).show(ui, |ui, row| {
      let e = &entries[row.index];
      let working = status.retranscribing.contains(&e.id) || status.current == Some(e.id);
      let (ink, dim) = inks(ui, row.selected, grey);
      let t = ui.theme();
      ui.col(Style::new().w(grow()).gap(2.0), |ui| {
        ui.text(row_text(e, working), t.label().color(ink).line_limit(2));
        let meta = local_time(e.created_at).map(Local::hm).unwrap_or_default();
        let meta = format!("{meta} · {}", duration_text(e.duration_ms));
        ui.text(meta, TextStyle::new(t.font().size(11.0), dim).line_limit(1));
      });
    });
    if r.pressed.is_some() {
      self.tab = None;
    }

    if r.delete {
      self.ask_delete();
    }
  }

  /// The selected dictation: its time and length in the bar with Play, Copy and More, its whole
  /// text under it; none yet, how to make one.
  pub(super) fn dictation_page(&mut self, ui: &mut Ui) {
    let Some(e) = self.dictations.shown().cloned() else {
      self.no_dictations(ui);
      return;
    };

    let t = ui.theme();
    let now = now_ms();
    let playing = self.dictations.playing.as_ref().is_some_and(|(id, _)| *id == e.id);
    let on_disk = self.dictations.db.as_deref().and_then(|db| db.audio_file(&e)).is_some();
    let busy = self.status.retranscribing.contains(&e.id);
    let restorable = self.status.restorable.contains(&e.id);
    let mut act = None;
    ui.toolbar(|ui| {
      ui.toolbar_item(ToolbarItemPlacement::Navigation, |ui| {
        let when = local_time(e.created_at).map(Local::hm).unwrap_or_default();
        let title = format!("{}, {when}", day_title(date_of(e.created_at), now));
        let mut sub = vec![duration_text(e.duration_ms)];
        sub.extend(e.model.as_deref().map(label));
        title_block(ui, &title, &sub.join(" · "));
      });
      ui.toolbar_item(ToolbarItemPlacement::PrimaryAction, |ui| {
        let (tip, icon) = match playing {
          true => (t!("Stop"), Icon::STOP),
          false => (t!("Play the Recording"), Icon::PLAY),
        };
        let off = e.audio_path.is_none();
        if ui.help(&tip).disabled(off).id("play").icon_button(icon).clicked {
          act = Some(if playing { Act::Stop } else { Act::Play(e.id) });
        }

        let copy = Button::new(t!("Copy").as_str()).icon(Icon::COPY);
        if copy.show(ui.disabled(e.text.is_empty()).id("copy")).clicked {
          act = Some(Act::Copy(e.text.clone()));
        }

        let r = ui.help(t!("More").as_str()).id("more").icon_button(MORE);
        let at =
          r.clicked.then(|| ui.rect(r.id)).flatten().map(|b| Point::new(b.x, b.y + b.h + 4.0));
        let again = self.transcribes() && !busy && e.audio_path.is_some();
        let menu = || {
          let mut items =
            vec![Item::button(More::Retranscribe, t!("Transcribe Again").as_str()).enabled(again)];
          if restorable {
            let restore = Item::button(More::Restore, t!("Restore the Previous Text").as_str());
            items.push(restore.enabled(!busy));
          }

          let show = t!("Show in {app}", app = open::file_manager());
          items.push(Item::button(More::Reveal, &show).enabled(on_disk));
          items.extend([
            Item::Divider,
            Item::button(More::Export, t!("Export All Dictations…").as_str()),
            Item::button(More::Import, t!("Import Dictations…").as_str()),
            Item::Divider,
          ]);
          let delete = Item::button(More::Delete, t!("Delete…").as_str());
          items.push(delete.role(ButtonRole::Destructive).enabled(!busy));
          let all = Item::button(More::DeleteAll, t!("Delete All Dictations…").as_str());
          items.push(all.role(ButtonRole::Destructive));
          Menu::new(items)
        };
        act = match ui.context_menu_at(r.id, at, menu) {
          Some(More::Retranscribe) => Some(Act::Request(Request::Retranscribe(e.id))),
          Some(More::Restore) => Some(Act::Request(Request::Restore(e.id))),
          Some(More::Reveal) => Some(Act::Reveal(e.id)),
          Some(More::Export) => Some(Act::Export),
          Some(More::Import) => Some(Act::Import),
          Some(More::Delete) => Some(Act::Delete),
          Some(More::DeleteAll) => Some(Act::DeleteAll),
          None => act.take(),
        };
      });
    });

    let text = match e.text.is_empty() {
      true if busy || self.status.current == Some(e.id) => t!("Transcribing…").to_string(),
      true => no_text(e.tried_model.as_deref()),
      false => e.text.clone(),
    };
    let page = Style::new().grow();
    ui.id("dictation-text").scroll_area(page, |ui| {
      let s = Style::new().w(grow()).pads([14.0, PAGE_X, 24.0, PAGE_X]);
      ui.col(s, |ui| {
        let body = TextStyle::new(t.font().size(16.0), t.text()).line_h(25.0);
        let body = if e.text.is_empty() { body.color(t.secondary()) } else { body };
        ui.col(Style::new().w(grow()).max_w(500.0), |ui| {
          ui.id(("text", e.id)).selectable_text(&text, body)
        });
      });
    });
    self.dictation_act(ui, act);
  }

  /// No dictation yet: how to make one, by the shortcut.
  fn no_dictations(&mut self, ui: &mut Ui) {
    ui.toolbar(|_| {});
    let key = nimbo::Hotkey::parse(&self.settings.hotkey)
      .map_or_else(|_| self.settings.hotkey.clone(), |h| h.to_string());
    let (title, text) = match self.dictations.search.trim().is_empty() {
      true if self.dictations.in_memory => (
        t!("No dictations since Wavo started"),
        t!(
          "Hold {key} anywhere, speak, and let go. What you say lands where you type; it’s kept here until Wavo quits.",
          key
        ),
      ),
      true => (
        t!("No dictations yet"),
        t!(
          "Hold {key} anywhere, speak, and let go. What you say lands where you type and stays here.",
          key
        ),
      ),
      false => (t!("Nothing found"), String::new()),
    };
    let mut import = false;
    let searching = !self.dictations.search.trim().is_empty();
    empty_state(ui, Icon::MIC, &title, &text, |ui| {
      if !searching {
        ui.el(Style::new().h(px(6.0)));
        import = ui.id("import").link(t!("Import Dictations…").as_str()).clicked;
      }
    });
    if import {
      self.dictation_act(ui, Some(Act::Import));
    }
  }

  /// Deleting the dictation shown, asked first; not while it is transcribed again.
  fn ask_delete(&mut self) {
    let Some(e) = self.dictations.shown() else { return };
    if self.status.retranscribing.contains(&e.id) {
      return;
    }

    let start = crate::history::shorten(&row_text(e, false), 60);
    let message = match e.audio_path.is_some() {
      true => t!("“{start}” and its recording are removed from the history.", start),
      false => t!("“{start}” is removed from the history.", start),
    };
    let title = t!("Delete this dictation?").to_string();
    self.ask = Some(Ask { title, message, delete: Delete::Entries(vec![e.id]) });
  }

  /// Deleting every saved dictation, asked first.
  fn ask_delete_all(&mut self) {
    let d = &self.dictations;
    let total = match d.db.as_ref().filter(|h| !h.in_memory()) {
      Some(h) => h.db.get_total().map(|t| t.0),
      None => History::count_saved(&self.home),
    };
    let n = total.inspect_err(|e| warn!("the saved history: {e:#}")).unwrap_or(0);
    let title = match n {
      1 => t!("Delete 1 dictation and its recording?").to_string(),
      n => tn!(
        "Delete all {count} dictations and their recordings?",
        "Delete all {count} dictations and their recordings?",
        n,
        count = n
      ),
    };
    let message = t!("This can’t be undone. Meetings stay.").to_string();
    self.ask = Some(Ask { title, message, delete: Delete::Saved });
  }

  fn dictation_act(&mut self, ui: &mut Ui, act: Option<Act>) {
    let d = &mut self.dictations;
    match act {
      Some(Act::Copy(text)) => {
        ui.clipboard().write(text.as_str().into());
        d.note = Some((t!("Copied").to_string(), ui.now()));
      }
      Some(act @ (Act::Play(id) | Act::Reveal(id))) => {
        let e = d.entries.iter().find(|e| e.id == id).unwrap();
        let Some(path) = d.db.as_ref().and_then(|db| db.audio_file(e)) else {
          d.note = Some((t!("The recording is gone").to_string(), ui.now()));
          return;
        };

        if matches!(act, Act::Reveal(_)) {
          return self.shell.reveal(&path);
        }

        match self.shell.play(&path) {
          Ok(p) => d.playing = Some((id, p)),
          Err(e) => {
            let why = t!("Could not play the recording: {e}", e = format!("{e:#}"));
            d.note = Some((why, ui.now()));
          }
        }
      }
      Some(Act::Stop) => d.playing = None,
      Some(Act::Request(req)) => {
        d.note = None;
        self.shell.history(req);
      }
      Some(Act::Delete) => self.ask_delete(),
      Some(Act::DeleteAll) => self.ask_delete_all(),
      Some(Act::Export) => {
        self.panel = Some(Panel::Export);
        let dialog = FileDialog::save(t!("Export All Dictations").as_str());
        ui.file_dialog(dialog.name(&export_name(now_ms())).types(&["zip"]));
      }
      Some(Act::Import) => {
        self.panel = Some(Panel::Import);
        ui.file_dialog(FileDialog::open(t!("Import Dictations").as_str()).types(&["zip"]));
      }
      None => {}
    }
  }

  /// Under the list: a note for a few seconds, else how an export or an import goes.
  pub(super) fn sidebar_note(&mut self, ui: &mut Ui) {
    let now = ui.now();
    let d = &mut self.dictations;
    if let Some(said) = d.said.take() {
      d.note = Some((said, now));
    }

    let note = d.note.as_ref().filter(|(_, at)| now < *at + NOTE_TIME);
    let text = match note {
      Some((note, at)) => {
        ui.request_frame_in(*at + NOTE_TIME - now);
        Some(note.clone())
      }
      None => transfer_text(self.shell.export_state(), self.shell.import_state()),
    };
    let Some(text) = text else { return };

    let t = ui.theme();
    ui.el(Style::new().w(grow()).h(px(1.0)).bg(t.line()));
    let s =
      Style::new().w(grow()).pads([8.0, INSET, 10.0, INSET]).align(Align::Center, Align::Center);
    ui.row(s, |ui| {
      let s = TextStyle::new(t.font().size(11.0), t.secondary()).line_limit(2);
      ui.id("sidebar-note").text(&text, s);
    });
  }
}

/// A page's title in the bar: bold over a line in secondary text.
pub(super) fn title_block(ui: &mut Ui, title: &str, sub: &str) {
  let t = ui.theme();
  ui.col(Style::new().pads([0.0, 0.0, 0.0, 8.0]).align(Align::Start, Align::Center), |ui| {
    ui.text(title, TextStyle::new(t.bold(), t.text()).line_limit(1));
    if !sub.is_empty() {
      ui.text(sub, TextStyle::new(t.font().size(11.0), t.secondary()).line_limit(1));
    }
  });
}

/// An empty page: `icon` in a circle, a title, what to do, and `more` under it, in the middle.
pub(super) fn empty_state(
  ui: &mut Ui,
  icon: Icon,
  title: &str,
  text: &str,
  more: impl FnOnce(&mut Ui),
) {
  let t = ui.theme();
  let s = Style::new().grow().pad(40.0).gap(8.0).align(Align::Center, Align::Center);
  ui.col(s, |ui| {
    let circle =
      Style::new().w(px(52.0)).h(px(52.0)).radius(26.0).bg(alpha(t.text(), 0.06)).center();
    ui.row(circle, |ui| _ = ui.icon(icon, 24.0, t.secondary()));
    ui.el(Style::new().h(px(4.0)));
    ui.text(title, TextStyle::new(t.bold().size(15.0), t.text()).line_limit(1));
    if !text.is_empty() {
      ui.col(Style::new().max_w(340.0), |ui| ui.text(text, t.body().color(t.secondary())));
    }

    more(ui);
  });
}

/// Folds `text` for a search, as the history's does.
pub(super) fn folded(text: &str) -> String {
  fold(text)
}
