// Copyright (c) vladkens | MIT License | https://github.com/vladkens/wavo-app

//! The meetings: the sidebar's list by day, searched through their transcripts, and the one
//! selected at the right: its voices, each named in a popover, over its text by speaker; the one
//! recording with its time and Stop Recording; one being transcribed, failed or unfinished with
//! what can be done.

use std::fs;
use std::hash::{DefaultHasher, Hash, Hasher};
use std::path::{Path, PathBuf};
use std::time::Duration;

use nimbo::a11y::Role;
use nimbo::{
  Align, AttributedString, Attributes, BorderedProminentButtonStyle, Button, ControlSize, Cursor,
  Font, Icon, Id, Item, List, Menu, Point, Rect, Selection, Style, TextStyle, ToolbarItemPlacement,
  Ui, UnitPoint, Weight, alpha, grow, open, px, t,
};
use tracing::warn;

use super::dictations::{
  GREY_ROWS, MORE, ROWS, date_of, day_head, day_title, empty_state, folded, inks, row_h,
  title_block,
};
use super::{INSET, PAGE_X, Wavo};
use crate::history::{Local, local_time, now_ms};
use crate::meeting::{self, Manifest, Side, State};
use crate::meeting_text::{self, Part};
use crate::menu;
use crate::session::Request;

pub(super) const LIST: &str = "meetings";
const SEARCH: &str = "meeting-search";
const TRANSCRIPT: &str = "transcript";
const NAME: &str = "voice-name";
/// The yellow of a search's match, as Preview's and Safari's find.
const MARK: [f32; 4] = [1.0, 0.85, 0.3, 1.0];

/// A meeting on disk as the list shows it.
struct Listed {
  dir: PathBuf,
  key: u64,
  manifest: Manifest,
  /// Its first line said, and the transcript folded for a search.
  first: String,
  text: String,
}

/// The meeting shown, read whole.
struct Open {
  dir: PathBuf,
  manifest: Manifest,
  parts: Vec<Part>,
  /// "Them"'s voices in the order they first speak.
  voices: Vec<u32>,
}

#[derive(Default)]
pub(super) struct Meetings {
  home: PathBuf,
  list: Vec<Listed>,
  /// The disk changed: read again before the next build.
  stale: bool,
  pub(super) search: String,
  pub(super) selected: Selection,
  open: Option<Open>,
  /// The voices being named (one name, one person: all of its voices), and the name typed.
  naming: Option<Vec<u32>>,
  name: String,
  /// The search that opened the meeting: its lines that match are marked, the first scrolled to
  /// once laid out.
  hit: Option<String>,
  reveal: bool,
}

impl Meetings {
  pub(super) fn new(home: &Path) -> Self {
    Self { home: home.to_owned(), stale: true, ..Self::default() }
  }

  /// A meeting started, stopped, was transcribed or deleted: the list is read again.
  pub(super) fn changed(&mut self) {
    self.stale = true;
  }

  fn load(&mut self) {
    if !std::mem::take(&mut self.stale) {
      return;
    }

    let mut list: Vec<Listed> = meeting::folders(&self.home)
      .into_iter()
      .rev()
      .map(|(dir, manifest)| {
        let text = fs::read_to_string(dir.join(meeting::TRANSCRIPT)).unwrap_or_default();
        let first = text.lines().find_map(said).unwrap_or_default();
        Listed { key: key(&dir), dir, manifest, first, text: folded(&text) }
      })
      .collect();
    list.sort_by_key(|l| std::cmp::Reverse(l.manifest.started_at));
    self.list = list;
    // The one shown read again too: it may have been transcribed, or its names changed.
    self.open = None;
  }

  /// The meetings the search finds, as indices into the list.
  fn found(&self) -> Vec<usize> {
    let q = folded(self.search.trim());
    let all = self.list.iter().enumerate();
    all.filter(|(_, l)| q.is_empty() || l.text.contains(&q)).map(|(i, _)| i).collect()
  }

  fn shown(&self) -> Option<&Listed> {
    let k = self.selected.keys().next()?;
    self.list.iter().find(|l| l.key == k)
  }

  /// The selected meeting read whole, unless it is already.
  fn open(&mut self) {
    let Some(l) = self.shown() else { return };
    if self.open.as_ref().is_some_and(|o| o.dir == l.dir) || l.manifest.state != State::Done {
      return;
    }

    let (dir, manifest) = (l.dir.clone(), l.manifest.clone());
    match meeting::parts(&dir, &manifest) {
      Ok(parts) => {
        let voices = meeting_text::voices(&parts);
        self.open = Some(Open { dir, manifest, parts, voices });
      }
      Err(e) => warn!("meeting {}: {e:#}", dir.display()),
    }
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

/// `32 min`, `1 h 2 min`, `40 s`.
fn length(ms: u64) -> String {
  let min = ms / 60_000;
  match min {
    0 => t!("{seconds} s", seconds = ms / 1000),
    m if m < 60 => t!("{minutes} min", minutes = m),
    m => t!("{hours} h {minutes} min", hours = m / 60, minutes = m % 60),
  }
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

/// How long each part's speaker speaks in it: to the next part, 30 s at most.
fn spans(parts: &[Part]) -> Vec<u64> {
  let start = |p: &Part| match p {
    Part::Said { start_ms, .. } => *start_ms,
    Part::Paused { from_ms, .. } | Part::NoMic { from_ms, .. } => *from_ms,
    Part::Slept { at_ms, .. } => *at_ms,
  };
  let next = parts.iter().skip(1).map(start).map(Some).chain([None]);
  parts
    .iter()
    .zip(next)
    .map(|(p, n)| n.map_or(5_000, |n| n.saturating_sub(start(p)).min(30_000)))
    .collect()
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

impl Wavo {
  /// The search, then the meetings by day: the one recording first, those being transcribed.
  pub(super) fn meeting_list(&mut self, ui: &mut Ui) {
    let pads = Style::new().w(grow()).pads([0.0, INSET, 6.0, INSET]);
    ui.col(pads, |ui| {
      let prompt = t!("Search meetings");
      ui.id(SEARCH).search_field(&mut self.meetings.search, prompt.as_str());
    });
    self.meetings.load();
    let found = self.meetings.found();
    let m = &mut self.meetings;
    if m.shown().is_none()
      && let Some(&i) = found.first()
    {
      m.selected.select(m.list[i].key, 0);
    }

    if found.is_empty() {
      let t = ui.theme();
      let empty = if m.search.trim().is_empty() { "" } else { t!("Nothing found").as_str() };
      let s = Style::new().grow().pad(16.0).align(Align::Center, Align::Start);
      ui.col(s, |ui| ui.text(empty, t.label().color(t.secondary())));
      return;
    }

    let now = now_ms();
    let mut starts = Vec::new();
    let mut titles: Vec<String> = Vec::new();
    for (i, &at) in found.iter().enumerate() {
      let title = day_title(date_of(m.list[at].manifest.started_at), now);
      if titles.last() != Some(&title) {
        starts.push(i);
        titles.push(title);
      }
    }

    let (grey, status) = (self.tab.is_some(), &self.status);
    let Meetings { list, selected, search, .. } = m;
    let head = |ui: &mut Ui, g: usize| day_head(ui, &titles[g]);
    let key = |i: usize| list[found[i]].key;
    let h = row_h(ui);
    let list_ui = List::new(found.len(), h).key(&key).selection(selected);
    let frame = Style::new().grow().pads([0.0, 8.0, 8.0, 8.0]);
    let list_ui = list_ui.sections(&starts, 28.0, &head).style(frame);
    let row = Style::new().w(grow()).pads([7.0, 10.0, 8.0, 10.0]).gap(2.0);
    let style = if grey { &GREY_ROWS } else { &ROWS };
    let ui_list = ui.list_style(style).a11y_label(&t!("Meetings")).id(LIST);
    let mut recording = false;
    let r = list_ui.row_style(row.align(Align::Start, Align::Start)).show(ui_list, |ui, row| {
      let l = &list[found[row.index]];
      let (ink, dim) = inks(ui, row.selected, grey);
      let t = ui.theme();
      let small = TextStyle::new(t.font().size(11.0), dim).line_limit(1);
      let when = local_time(l.manifest.started_at).map(Local::hm).unwrap_or_default();
      let live = status.meeting.as_ref().filter(|m| m.dir == l.dir);
      ui.col(Style::new().w(grow()).gap(2.0), |ui| {
        let line = Style::new().gap(7.0).align(Align::Start, Align::Center);
        match (live, l.manifest.state) {
          (Some(m), _) => {
            recording = true;
            ui.row(line, |ui| {
              let dot = if row.selected && !grey { ink } else { t.danger() };
              ui.el(Style::new().w(px(8.0)).h(px(8.0)).radius(4.0).bg(dot));
              ui.text(t!("Recording"), TextStyle::new(t.bold(), ink).line_limit(1));
            });
            let so_far = menu::clock(m.began.elapsed());
            ui.text(t!("{when} · {time} so far", when, time = so_far), small);
          }
          (None, State::Stopped | State::Transcribing) => {
            let percent = status.meetings.transcribing.filter(|_| oldest_stopped(list, &l.dir));
            let text = match percent {
              Some(p) => t!("Transcribing… {percent}%", percent = p),
              None => t!("Waits to be transcribed").to_string(),
            };
            ui.text(text, t.label().color(ink).line_limit(1));
            if let Some(p) = percent {
              ui.col(Style::new().w(grow()).pads([3.0, 0.0, 3.0, 0.0]), |ui| {
                ui.progress(Some(f32::from(p) / 100.0))
              });
            }

            ui.text(format!("{when} · {}", length(l.manifest.duration_ms)), small);
          }
          (None, state) => {
            let text = match state {
              State::Failed => t!("The transcript failed").to_string(),
              State::Interrupted | State::Recording => t!("Unfinished").to_string(),
              _ if l.first.is_empty() => t!("Nothing was said").to_string(),
              _ => l.first.clone(),
            };
            ui.text(text, t.label().color(ink).line_limit(2));
            let mut meta = vec![when, length(l.manifest.duration_ms)];
            let people = people(&l.manifest);
            if !people.is_empty() {
              meta.push(people.join(", "));
            }

            ui.text(meta.join(" · "), small);
          }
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
  }

  /// The meeting selected: by its state, its text by speaker, the recording, or what can be done.
  pub(super) fn meeting_page(&mut self, ui: &mut Ui) {
    self.meetings.load();
    let Some(l) = self.meetings.shown() else {
      ui.toolbar(|_| {});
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
    if self.status.meeting.as_ref().is_some_and(|m| m.dir == dir) {
      return self.recording_page(ui);
    }

    match state {
      State::Done => self.transcript_page(ui),
      State::Stopped | State::Transcribing => self.waiting_page(ui, &dir),
      State::Failed | State::Interrupted | State::Recording => self.broken_page(ui, &dir, state),
    }
  }

  /// The time since the start, big, the devices, and Stop Recording.
  fn recording_page(&mut self, ui: &mut Ui) {
    let Some(m) = self.status.meeting.clone() else { return };
    let t = ui.theme();
    let since = local_time(now_ms() - m.began.elapsed().as_millis() as i64).map(Local::hm);
    let sub = t!("since {time}", time = since.unwrap_or_default());
    ui.toolbar(|ui| {
      ui.toolbar_item(ToolbarItemPlacement::Navigation, |ui| {
        title_block(ui, &t!("Recording"), &sub);
      });
    });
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
      let ui2 = ui.control_size(ControlSize::Large).button_style(&BorderedProminentButtonStyle);
      if ui2.id("stop-recording").button(t!("Stop Recording").as_str()).clicked {
        self.shell.history(Request::StopMeeting);
      }

      let note = t!("The text by speaker appears here once the meeting is transcribed.");
      let note = match self.settings.meetings_record_calls && cfg!(target_os = "macos") {
        true => format!("{}\n{note}", t!("Stops by itself when the call ends.")),
        false => note.to_string(),
      };
      ui.text(note, TextStyle::new(t.font().size(12.0), t.secondary()));
    });
  }

  /// A stopped meeting before its text: how far the transcription is.
  fn waiting_page(&mut self, ui: &mut Ui, dir: &Path) {
    let t = ui.theme();
    let percent =
      self.status.meetings.transcribing.filter(|_| oldest_stopped(&self.meetings.list, dir));
    ui.toolbar(|ui| {
      ui.toolbar_item(ToolbarItemPlacement::Navigation, |ui| self.meeting_title(ui));
    });
    let s = Style::new().grow().pad(40.0).gap(10.0).align(Align::Center, Align::Center);
    ui.col(s, |ui| {
      let text = match (percent, self.status.meetings.waits_for) {
        (Some(p), _) => t!("Transcribing… {percent}%", percent = p),
        (None, Some(m)) => t!("Waits for {model} to download", model = m.name),
        (None, None) => t!("Waits to be transcribed").to_string(),
      };
      ui.text(text, TextStyle::new(t.bold(), t.text()));
      if let Some(p) = percent {
        ui.col(Style::new().w(px(220.0)), |ui| ui.progress(Some(f32::from(p) / 100.0)));
      }

      ui.text(
        t!("The text by speaker appears here when it’s done."),
        t.label().color(t.secondary()),
      );
    });
  }

  /// A failed or unfinished meeting: why, and what can be done.
  fn broken_page(&mut self, ui: &mut Ui, dir: &Path, state: State) {
    let t = ui.theme();
    ui.toolbar(|ui| {
      ui.toolbar_item(ToolbarItemPlacement::Navigation, |ui| self.meeting_title(ui));
    });
    let failed = self.status.meetings.failed.iter().find(|f| f.dir == dir).cloned();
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
        if ui.id("meeting-delete").button(t!("Delete").as_str()).clicked {
          self.shell.history(Request::DeleteMeeting(dir.to_owned()));
        }

        let ui = ui.button_style(&BorderedProminentButtonStyle);
        if ui.id("meeting-again").button(again.0.as_str()).clicked {
          self.shell.history(again.1);
        }
      });
    });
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

  /// A transcribed meeting: Copy and More in the bar; its voices, each a button that names it; the
  /// text by speaker, a search's matches marked.
  fn transcript_page(&mut self, ui: &mut Ui) {
    self.meetings.open();
    let t = ui.theme();
    let Some(o) = &self.meetings.open else {
      ui.toolbar(|ui| {
        ui.toolbar_item(ToolbarItemPlacement::Navigation, |ui| self.meeting_title(ui))
      });
      empty_state(ui, PEOPLE, &t!("Could not read the meeting"), &t!("See the log."), |_| {});
      return;
    };

    let dir = o.dir.clone();
    let mut copy = false;
    ui.toolbar(|ui| {
      ui.toolbar_item(ToolbarItemPlacement::Navigation, |ui| self.meeting_title(ui));
      ui.toolbar_item(ToolbarItemPlacement::PrimaryAction, |ui| {
        copy = Button::new(t!("Copy").as_str()).icon(Icon::COPY).show(ui.id("copy")).clicked;
        let r = ui.help(t!("More").as_str()).id("more").icon_button(MORE);
        let at =
          r.clicked.then(|| ui.rect(r.id)).flatten().map(|b| Point::new(b.x, b.y + b.h + 4.0));
        let show = t!("Show in {app}", app = open::file_manager());
        if ui.context_menu_at(r.id, at, || Menu::new(vec![Item::button((), &show)])).is_some() {
          self.shell.reveal(&dir);
        }
      });
    });
    if copy {
      let text = fs::read_to_string(dir.join(meeting::TRANSCRIPT)).unwrap_or_default();
      ui.clipboard().write(text.as_str().into());
    }

    self.voices_bar(ui);
    ui.el(Style::new().w(grow()).h(px(1.0)).bg(t.line()));
    self.transcript(ui);
  }

  /// The voices, named ones once for all of theirs, then "Me": each with how long it speaks. A
  /// click on one of "Them" names it.
  fn voices_bar(&mut self, ui: &mut Ui) {
    let t = ui.theme();
    let Some(o) = &self.meetings.open else { return };
    let spans = spans(&o.parts);
    let mut groups: Vec<(String, Vec<u32>, u64)> = Vec::new();
    let mut me = 0;
    for (p, ms) in o.parts.iter().zip(&spans) {
      let Part::Said { side, speaker, .. } = p else { continue };
      if *side == Side::Me {
        me += ms;
        continue;
      }

      let name = meeting_text::who(&o.manifest, &o.voices, Side::Them, *speaker);
      match groups.iter_mut().find(|g| g.0 == name) {
        Some(g) => {
          g.2 += ms;
          g.1.extend(speaker.filter(|s| !g.1.contains(s)));
        }
        None => groups.push((name, speaker.iter().copied().collect(), *ms)),
      }
    }

    let fill = alpha(t.text(), 0.08);
    let mut clicked = None;
    let bar = Style::new().w(grow()).h(px(38.0)).pads([0.0, 22.0, 0.0, 22.0]).gap(6.0);
    ui.row(bar.align(Align::Start, Align::Center), |ui| {
      let minutes = |ms: u64| match ms {
        ms if ms < 60_000 => t!("{seconds} s", seconds = ms / 1000),
        ms => t!("{minutes} min", minutes = ms.div_ceil(60_000)),
      };
      for (i, (name, voices, ms)) in groups.iter().enumerate() {
        let id = Id::of(("voice", i));
        let on = self.meetings.naming.as_ref() == Some(voices);
        let s = Style::new().pads([3.0, 7.0, 3.0, 7.0]).gap(5.0).radius(6.0).hit();
        let s = if on || ui.hovered(id) { s.bg(fill) } else { s };
        let named = !voices.is_empty();
        let ui2 =
          if named { ui.with_id(id).pointer_style(Cursor::Pointer) } else { ui.with_id(id) };
        ui2.row(s.align(Align::Start, Align::Center), |ui| {
          ui.text(name, TextStyle::new(t.bold().size(12.0), t.text()).line_limit(1));
          ui.text(minutes(*ms), TextStyle::new(t.font().size(12.0), t.secondary()).nowrap());
        });
        ui.a11y_label(name).a11y(id, Role::Button);
        if named && ui.clicked(id) {
          clicked = Some((name.clone(), voices.clone()));
        }

        self.name_popover(ui, id, name, voices);
      }

      if me > 0 {
        ui.row(Style::new().pads([3.0, 7.0, 3.0, 7.0]).gap(5.0), |ui| {
          ui.text(t!("Me"), TextStyle::new(t.bold().size(12.0), t.accent()));
          ui.text(minutes(me), TextStyle::new(t.font().size(12.0), t.secondary()).nowrap());
        });
      }
    });

    if let Some((name, voices)) = clicked {
      let open = self.meetings.naming.as_ref() == Some(&voices);
      self.meetings.naming = (!open).then_some(voices);
      let unnamed =
        self.meetings.open.as_ref().is_some_and(|o| !o.manifest.names.values().any(|n| *n == name));
      self.meetings.name = if unnamed { String::new() } else { name };
    }
  }

  /// The popover that names the voices of `id`'s button: what one of them said, the name, Return.
  fn name_popover(&mut self, ui: &mut Ui, id: Id, name: &str, voices: &[u32]) {
    let m = &mut self.meetings;
    let mut shown = m.naming.as_deref() == Some(voices);
    if !shown {
      return;
    }

    let t = ui.theme();
    let quote = m.open.as_ref().and_then(|o| {
      o.parts.iter().find_map(|p| match p {
        Part::Said { speaker: Some(s), text, .. } if voices.contains(s) => Some(text.clone()),
        _ => None,
      })
    });
    let (field, mut done) = (&mut m.name, false);
    ui.popover(id, &mut shown, |ui| {
      ui.col(Style::new().w(px(282.0)).gap(6.0), |ui| {
        ui.text(t!("Who is {name}?", name), TextStyle::new(t.bold(), t.text()));
        if let Some(q) = &quote {
          let q = crate::history::shorten(q, 120);
          ui.text(
            format!("“{q}”"),
            TextStyle::new(t.font().size(12.0), t.secondary()).line_limit(3),
          );
        }

        ui.el(Style::new().h(px(4.0)));
        let r = ui.autofocus().id(NAME).text_field(field, t!("Name").as_str());
        let note =
          t!("Return names every line of this voice. Two voices with one name become one person.");
        ui.text(note, TextStyle::new(t.font().size(11.5), t.secondary()));
        done = r.submitted;
      });
    });
    if done {
      let name = m.name.trim().to_owned();
      if let Some(o) = &m.open {
        for &v in voices {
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

  /// The parts by speaker: the time and, when the speaker changes, the name in a gutter; a
  /// dictation in a box saying where it went; a pause or a sleep as a line of its own.
  fn transcript(&mut self, ui: &mut Ui) {
    let t = ui.theme();
    let m = &mut self.meetings;
    let Some(o) = &m.open else { return };
    let gutter =
      ["Them 2", "00:00:00"].map(|s| ui.measure(s, TextStyle::new(t.bold().size(12.0), t.text())));
    let gutter = gutter[0].clamp(64.0, 110.0);
    let query = m.hit.clone().unwrap_or_default();
    let mut first_hit = None;
    let area = Id::of(TRANSCRIPT);
    ui.with_id(area).scroll_area(Style::new().grow(), |ui| {
      let page = Style::new().w(grow()).pads([10.0, PAGE_X, 24.0, PAGE_X]);
      ui.col(page, |ui| {
        let mut last: Option<(Side, Option<u32>)> = None;
        for (i, p) in o.parts.iter().enumerate() {
          let line = Style::new()
            .w(grow())
            .pads([5.0, 0.0, 5.0, 0.0])
            .gap(14.0)
            .align(Align::Start, Align::Start);
          let time = TextStyle::new(Font::mono(11.0), t.secondary()).line_h(20.0).nowrap();
          let Part::Said { side, speaker, start_ms, text, dictation } = p else {
            let (from, what) = match p {
              Part::Paused { from_ms, .. } => {
                (*from_ms, t!("Your microphone was paused").to_string())
              }
              Part::NoMic { from_ms, .. } => (*from_ms, t!("No microphone").to_string()),
              Part::Slept { at_ms, .. } => (*at_ms, t!("The computer slept").to_string()),
              Part::Said { .. } => unreachable!(),
            };
            ui.row(line, |ui| {
              ui.col(Style::new().w(px(gutter)), |ui| ui.text(at(from), time));
              ui.text(what, TextStyle::new(t.font().size(13.0), t.secondary()).line_h(20.0));
            });
            last = None;
            continue;
          };

          let who = (*side, *speaker);
          let hit = !query.is_empty() && folded(text).contains(&query);
          if hit && first_hit.is_none() {
            first_hit = Some(i);
          }

          let line = match hit && first_hit == Some(i) {
            true => line.bg(alpha(MARK, 0.18)).radius(6.0).pads([5.0, 8.0, 5.0, 8.0]),
            false => line,
          };
          ui.with_id(Id::of(("part", i))).row(line, |ui| {
            ui.col(Style::new().w(px(gutter)).align(Align::Start, Align::Start), |ui| {
              ui.text(at(*start_ms), time);
              if last != Some(who) {
                let name = meeting_text::who(&o.manifest, &o.voices, *side, *speaker);
                let ink = if *side == Side::Me { t.accent() } else { t.text() };
                ui.text(name, TextStyle::new(t.bold().size(12.0), ink).line_limit(1));
              }
            });
            let body = TextStyle::new(t.font().size(14.0), t.text()).line_h(20.0);
            let content = |ui: &mut Ui| match hit {
              true => ui.selectable_text(&marked(text, &query), body),
              false => ui.selectable_text(text.as_str(), body),
            };
            match dictation {
              Some(d) => {
                let s = Style::new().w(grow()).pads([7.0, 10.0, 8.0, 10.0]).gap(2.0).radius(8.0);
                ui.col(s.bg(alpha(t.text(), 0.05)), |ui| {
                  let into = match &d.app {
                    Some(app) => t!("Dictated into {app}", app),
                    None => t!("Dictated").to_string(),
                  };
                  ui.text(into, TextStyle::new(t.font().size(11.5), t.secondary()));
                  content(ui);
                });
              }
              None => _ = ui.col(Style::new().w(grow()), content),
            }
          });
          last = Some(who);
        }
      });
    });

    // The first match into view once laid out, in the middle.
    if m.reveal
      && let (Some(i), Some(sc)) = (first_hit, ui.scroll(area))
      && let Some(r) = ui.rect(Id::of(("part", i)))
    {
      let y = r.y - sc.viewport.y + sc.offset.y;
      ui.reveal(area, Rect::new(0.0, y, r.w, r.h), Some(UnitPoint::CENTER));
      m.reveal = false;
    }
  }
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
