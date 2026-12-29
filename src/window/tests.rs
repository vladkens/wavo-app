// Copyright (c) vladkens | MIT License | https://github.com/vladkens/wavo-app

use std::cell::{RefCell, RefMut};
use std::collections::HashMap;
use std::path::{Path, PathBuf};
use std::rc::Rc;
use std::time::{Duration, Instant};

use nimbo::harness::mac_titlebar;
use nimbo::{Appearance, CMD, Cursor, Event, Harness, Locale, Menu, Modifiers, NamedKey, Rect};
use shipo::Release;
use wavo::hub;

use super::permissions::{SHEET_WAIT, Sheet};
use super::*;
use crate::audio::Transport;
use crate::engine::{Turn, Word};
use crate::history::{Entry, local_time, now_ms};
use crate::meeting::{Manifest, Side, State};
use crate::meeting_text::Part;
use crate::session::MeetingStatus;
use crate::settings::OnCall;
use crate::testing::TempDir;

#[derive(Default)]
struct Log {
  settings: Settings,
  /// All allowed unless set.
  access: Option<Access>,
  allowed: Vec<Pane>,
  restarts: usize,
  /// Permissions' Enable… for typing, clicked.
  typing: usize,
  states: HashMap<&'static str, Download>,
  downloads: Vec<&'static str>,
  /// Each model asked for, which the downloads of [Shell::downloading] are while they have a
  /// state.
  asked: Vec<&'static ModelInfo>,
  /// The links Add Model checked, and how the check goes: the test answers it.
  links: Vec<String>,
  check: Option<Check>,
  cancelled: Vec<String>,
  deleted: Vec<&'static str>,
  requests: Vec<Request>,
  autostarts: Vec<bool>,
  update: Option<updater::State>,
  checks: usize,
  /// Check for Updates' popover closed.
  closed: usize,
  acts: Vec<updater::Act>,
  abouts: usize,
  export: Option<Export>,
  import: Option<Import>,
  exported: Vec<PathBuf>,
  opened: Vec<PathBuf>,
  revealed: Vec<PathBuf>,
  urls: Vec<String>,
  no_tray: Option<String>,
}

#[derive(Clone, Default)]
struct Fake(Rc<RefCell<Log>>);

impl Fake {
  fn log(&self) -> RefMut<'_, Log> {
    self.0.borrow_mut()
  }
}

impl Shell for Fake {
  fn edit(&self, edit: Box<dyn FnOnce(&mut Settings) + Send>) {
    edit(&mut self.log().settings);
  }

  fn devices(&self) -> Vec<audio::Device> {
    let device = |name: &str, default, transport| audio::Device {
      id: Some(name.to_lowercase()),
      name: name.into(),
      default,
      transport,
    };
    let mac = device("MacBook Pro Microphone", true, Transport::BuiltIn);
    vec![mac, device("USB Mic", false, Transport::Usb)]
  }

  fn access(&self) -> Access {
    let all = Access {
      accessibility: true,
      asked: false,
      input_method: None,
      needs_admin: false,
      microphone: Grant::Granted,
      system_audio: Grant::Granted,
      secure_input: false,
      clipboard_unread: false,
    };
    self.log().access.unwrap_or(all)
  }

  fn allow(&self, pane: Pane) {
    self.log().allowed.push(pane);
  }

  fn restart(&self) {
    self.log().restarts += 1;
  }

  fn enable_typing(&self) {
    self.log().typing += 1;
  }

  /// It runs 42% through until the test says otherwise.
  fn download(&self, m: &'static ModelInfo) {
    let mut log = self.log();
    log.downloads.push(m.name);
    log.asked.push(m);
    let running = Download::Running { done: m.size * 42 / 100, total: m.size, rate: Some(4e6) };
    log.states.insert(m.name, running);
  }

  fn cancel_download(&self, name: &str) {
    let mut log = self.log();
    log.states.retain(|n, _| *n != name);
    log.cancelled.push(name.to_owned());
  }

  fn download_state(&self, name: &str) -> Option<Download> {
    self.log().states.get(name).cloned()
  }

  fn downloading(&self) -> Vec<&'static ModelInfo> {
    let log = self.log();
    log.asked.iter().copied().filter(|m| log.states.contains_key(m.name)).collect()
  }

  /// No network: it runs until the test answers.
  fn check(&self, link: String) {
    let mut log = self.log();
    log.links.push(link.clone());
    log.check = Some(Check::Running(link));
  }

  fn check_state(&self) -> Option<Check> {
    self.log().check.clone()
  }

  fn delete_model(&self, m: &'static ModelInfo) {
    self.log().deleted.push(m.name);
  }

  fn history(&self, req: Request) {
    self.log().requests.push(req);
  }

  fn autostart(&self) -> Result<Autostart, String> {
    Ok(Autostart::NotRegistered)
  }

  fn set_autostart(&self, on: bool) {
    self.log().autostarts.push(on);
  }

  fn export(&self, file: PathBuf) {
    self.log().exported.push(file);
  }

  fn export_state(&self) -> Option<Export> {
    self.log().export.clone()
  }

  fn import_state(&self) -> Option<Import> {
    self.log().import.clone()
  }

  fn open(&self, file: &Path) {
    self.log().opened.push(file.to_owned());
  }

  fn reveal(&self, dir: &Path) {
    self.log().revealed.push(dir.to_owned());
  }

  /// No speakers in tests.
  fn play(&self, _file: &Path) -> anyhow::Result<Playback> {
    Err(anyhow::anyhow!("no speakers"))
  }

  fn update_state(&self) -> Option<updater::State> {
    self.log().update.clone()
  }

  fn check_updates(&self) {
    self.log().checks += 1;
  }

  fn updates_closed(&self) {
    self.log().closed += 1;
  }

  fn update(&self, act: updater::Act) {
    self.log().acts.push(act);
  }

  fn about(&self) {
    self.log().abouts += 1;
  }

  fn has_neural_engine(&self) -> bool {
    true
  }

  fn open_url(&self, url: &str) {
    self.log().urls.push(url.to_owned());
  }

  fn no_tray(&self) -> Option<String> {
    self.log().no_tray.clone()
  }
}

/// A home in a temp dir with a Hugging Face cache in it that has `models`.
struct Home {
  dir: TempDir,
  hub: Hub,
}

impl Home {
  fn new(name: &str, models: &[&str]) -> Self {
    let dir = TempDir::new(name);
    let hub = Hub::at(dir.path().join("hub"));
    for m in models {
      crate::testing::download(&hub, m);
    }

    Self { dir, hub }
  }

  /// The custom model `file` of [DEV] on disk, as wavo makes it.
  fn custom(&self, file: &str) -> &'static ModelInfo {
    crate::testing::custom(&self.hub, DEV, file, &crate::testing::tiny_gguf());
    self.hub.lookup(&format!("{DEV}/{file}")).unwrap()
  }

  fn harness(&self, fake: &Fake, settings: Settings) -> Harness<Wavo> {
    fake.log().settings = settings.clone();
    let shell = Box::new(fake.clone());
    let in_memory = settings.history_retention.in_memory();
    let history = History::open_as(self.dir.path(), in_memory).ok().map(Rc::new);
    let wavo = Wavo::new(shell, settings, self.hub.clone(), self.dir.path(), history);
    let cfg = config();
    let mut h = Harness::new(wavo, cfg.size(), 2.0);
    crate::testing::shots_locale(&mut h);
    // macOS 26's, as nimbo's own shots draw it.
    h.set_titlebar(Some(mac_titlebar(cfg.title(), false)));
    h.event(Event::Appearance(Appearance::LIGHT));
    h.frame();
    h.frame();
    h
  }

  /// Dictations `(text, minutes ago)`, the oldest first, with a recording each; their ids.
  fn dictations(&self, items: &[(&str, i64)]) -> Vec<i64> {
    let h = History::open(self.dir.path()).unwrap();
    let now = now_ms();
    let entries: Vec<Entry> = (items.iter())
      .map(|&(text, ago)| {
        let created_at = now - ago * 60_000;
        let audio_path = h.recordings.as_ref().map(|r| {
          let (name, path) = r.new_file(created_at);
          crate::testing::write_wav(&path, &[0.0; 1_600]);
          name
        });
        Entry {
          created_at,
          duration_ms: 1_500 + 70 * text.len() as i64,
          audio_path,
          text: text.into(),
          model: Some("parakeet-tdt-0.6b-v3-Q8_0".to_owned()),
          pasted: true,
          ..Entry::default()
        }
      })
      .collect();
    h.db.insert(&entries).unwrap()
  }

  /// A transcribed meeting `ago` minutes back, of `lines` (`(voice, seconds in, text)`, voice
  /// `None` for "Me"): its folder.
  fn meeting(&self, ago: i64, lines: &[(Option<u32>, u64, &str)]) -> PathBuf {
    let started_at = now_ms() - ago * 60_000;
    let t = local_time(started_at).unwrap();
    let name = format!("{:04}-{:02}-{:02} {}-{:02}", t.year, t.month, t.day, t.hm(), ago % 60);
    let dir = self.dir.path().join(crate::meeting::FOLDER).join(name.replace(':', "-"));
    std::fs::create_dir_all(&dir).unwrap();
    let words = |text: &str, at: u64| -> Vec<Word> {
      let words = text.split(' ').enumerate();
      words
        .map(|(i, w)| {
          let start_ms = at * 1000 + i as u64 * 300;
          Word { start_ms, end_ms: start_ms + 250, text: w.to_owned() }
        })
        .collect()
    };
    let (mut me, mut them, mut turns) = (Vec::new(), Vec::new(), Vec::new());
    for &(voice, at, text) in lines {
      let w = words(text, at);
      let (from_ms, to_ms) = (w[0].start_ms, w.last().unwrap().end_ms);
      match voice {
        None => me.push(serde_json::json!({ "from_ms": from_ms, "to_ms": to_ms, "words": w })),
        Some(speaker) => {
          turns.push(Turn { speaker, start_ms: from_ms, end_ms: to_ms });
          them.push(serde_json::json!({ "from_ms": from_ms, "to_ms": to_ms, "words": w }));
        }
      }
    }

    let jsonl =
      |lines: &[serde_json::Value]| lines.iter().map(|l| format!("{l}\n")).collect::<String>();
    std::fs::write(dir.join("me.words.jsonl"), jsonl(&me)).unwrap();
    std::fs::write(dir.join("them.words.jsonl"), jsonl(&them)).unwrap();
    std::fs::write(dir.join(crate::meeting::TURNS), serde_json::to_vec(&turns).unwrap()).unwrap();
    let end = lines.iter().map(|l| l.1).max().unwrap_or(0) * 1000 + 5_000;
    let mut manifest = Manifest {
      state: State::Done,
      started_at,
      duration_ms: end,
      model: Some("parakeet-v3".into()),
      ..Manifest::default()
    };
    manifest.tracks.me.device = "MacBook Pro Microphone".into();
    manifest.tracks.me.first_ms = Some(0);
    manifest.tracks.them.device = "Zoom".into();
    manifest.save(&dir).unwrap();
    let parts = crate::meeting::parts(&dir, &manifest).unwrap();
    let text = crate::meeting_text::markdown(&manifest, &parts);
    std::fs::write(dir.join(crate::meeting::TRANSCRIPT), text).unwrap();
    dir
  }
}

/// A call: Anna and Marco on the other side, me between.
const CALL: &[(Option<u32>, u64, &str)] = &[
  (Some(0), 4, "Right so the export is done but the totals per currency are still off"),
  (None, 12, "Off how much"),
  (Some(0), 16, "A few cents on mixed carts rounding happens per line"),
  (Some(1), 26, "That is on me I wrote that rounding last spring"),
  (None, 34, "Can we round once at the end"),
  (Some(1), 40, "Yes and conversion with live rates goes to a follow up"),
  (Some(0), 50, "Fine with me ship the split totals on Monday"),
];

/// A long call of `n` lines: "Me" and `voices` voices of "Them", the first ones speaking most, in
/// turns of one to four lines of 3 to 16 words (every 17th a long one), each line 2 s after the
/// last ends: 1,600 lines are two hours.
fn long_call(n: usize, voices: u32) -> Vec<(Option<u32>, u64, String)> {
  const WORDS: &[&str] = &[
    "the", "export", "totals", "per", "currency", "are", "still", "off", "by", "a", "few", "cents",
    "on", "mixed", "carts", "so", "we", "round", "once", "at", "end", "and", "ship", "it",
    "Monday", "after", "review", "with", "Anna", "Marco", "release", "ticket", "numbers", "again",
  ];
  let (mut lines, mut at, mut turn, mut them) = (Vec::new(), 0, 0usize, 0);
  while lines.len() < n {
    // Every fourth turn is "Me"'s; each voice speaks once, then the first ones most.
    let r = (them * 37 + 11) % 100;
    let voice = match turn % 4 {
      3 => None,
      _ if them < voices as usize => Some(them as u32),
      _ => Some((r * r * voices as usize / 10_000) as u32),
    };
    them += usize::from(voice.is_some());
    for _ in 0..1 + turn * 5 % 4 {
      let i = lines.len();
      let count = if i % 17 == 16 { 60 } else { 3 + i * 7 % 14 };
      let text: Vec<&str> = (0..count).map(|w| WORDS[(i * 5 + w * 3) % WORDS.len()]).collect();
      lines.push((voice, at, text.join(" ")));
      at += (count as u64 * 300 + 2000).div_ceil(1000);
    }

    turn += 1;
  }

  lines.truncate(n);
  lines
}

/// [long_call]'s lines as [Home::meeting] takes them.
fn borrowed(lines: &[(Option<u32>, u64, String)]) -> Vec<(Option<u32>, u64, &str)> {
  lines.iter().map(|(v, at, text)| (*v, *at, text.as_str())).collect()
}

/// Clicks `id` and lets the frames after it settle.
/// The frames until the sizes the lists measure on their threads are in: their answer comes in
/// real time, the harness's frames in its own.
fn sized(h: &mut Harness<Wavo>) {
  let t = Instant::now();
  while h.app_mut().measuring() && t.elapsed() < Duration::from_secs(10) {
    std::thread::sleep(Duration::from_millis(1));
  }

  h.frame();
}

#[track_caller]
fn click(h: &mut Harness<Wavo>, id: Id) {
  assert!(h.rect(id).is_some(), "{id:?} is not shown");
  h.click_id(id);
  h.frame();
  h.frame();
}

fn segment(picker: &str, i: usize) -> Id {
  Id::of(picker).key(("item", i))
}

/// The dialog's Delete, once it has faded in.
fn confirm(h: &mut Harness<Wavo>) {
  assert!(h.rect(Id::of(CONFIRM).key("card")).is_some(), "the dialog");
  h.wait(Duration::from_millis(200));
  click(h, Id::of(CONFIRM).key("action"));
}

/// The row of a model by any of wavo's names for it, a custom one's by its own.
fn model_row(name: &str) -> Id {
  Id::of(("model", hub::lookup(name).map_or(name, |m| m.name)))
}

/// The four tabs fit the settings pane of the narrowest window in every language, each segment at
/// least its name's width (the bar's share of it).
#[test]
fn four_tabs_fit_the_narrowest_window() {
  let home = Home::new("window-tabs", &["parakeet-v3"]);
  let fake = Fake::default();
  // Permissions with its mark: the widest.
  let access = fake.access();
  fake.log().access = Some(Access { microphone: Grant::Denied, ..access });
  let mut h = home.harness(&fake, Settings::default());
  let (w, side) = (SIDE_MIN + DETAIL_MIN, SIDE_MIN);
  h.resize(nimbo::Size::new(w, 600.0), 2.0);
  h.app_mut().show(Page::Settings(Tab::General));
  for (tag, _) in crate::LANGUAGES {
    h.set_locale(Locale::Tag(tag), crate::LOCALES);
    h.frame();
    h.frame();
    if let Some(dir) = std::env::var_os("WAVO_SHOTS") {
      h.shot(&PathBuf::from(dir).join(format!("window-tabs-narrow-{tag}.png"))).unwrap();
    }

    let bar = h.rect(Id::of(TABS)).unwrap();
    assert!(bar.x >= side + 8.0 && bar.x + bar.w <= w - 8.0, "{tag}: {bar:?}");
    for i in 0..4 {
      let r = h.rect(segment(TABS, i)).unwrap();
      assert!(r.w > 40.0 && r.x >= bar.x && r.x + r.w <= bar.x + bar.w, "{tag} {i}: {r:?}");
    }
  }
}

#[test]
fn the_gear_puts_the_settings_in_place_of_the_item() {
  let home = Home::new("window-gear", &["parakeet-v3"]);
  let fake = Fake::default();
  let mut h = home.harness(&fake, Settings::default());
  assert_eq!((h.app().topic, h.app().tab), (Topic::Dictations, None));
  click(&mut h, Id::of(GEAR));
  assert_eq!(h.app().tab, Some(Tab::General));
  let tabs = [(1, Tab::Models), (2, Tab::Permissions), (3, Tab::Advanced)];
  for (i, tab) in tabs.into_iter().chain([(0, Tab::General)]) {
    click(&mut h, segment(TABS, i));
    assert_eq!(h.app().tab, Some(tab));
  }

  // A topic keeps the settings; the gear again closes them.
  click(&mut h, segment(TOPICS, 1));
  assert_eq!((h.app().topic, h.app().tab), (Topic::Meetings, Some(Tab::General)));
  click(&mut h, Id::of(GEAR));
  assert_eq!(h.app().tab, None, "the gear again");
}

/// The settings stay while the sidebar shows the other topic, either way; a row picked in its
/// list, Escape or the gear closes them.
#[test]
fn the_settings_stay_over_either_topic() {
  let home = Home::new("window-topics", &["parakeet-v3"]);
  let ids = home.dictations(&[("One.", 3)]);
  let dir = home.meeting(30, CALL);
  let fake = Fake::default();
  let mut h = home.harness(&fake, Settings::default());
  click(&mut h, Id::of(GEAR));
  for (i, topic) in [(1, Topic::Meetings), (0, Topic::Dictations), (1, Topic::Meetings)] {
    click(&mut h, segment(TOPICS, i));
    assert_eq!((h.app().topic, h.app().tab), (topic, Some(Tab::General)), "{topic:?}");
    click(&mut h, segment(TOPICS, i));
    assert_eq!(h.app().tab, Some(Tab::General), "{topic:?} again");
  }

  click(&mut h, meeting_row(&dir));
  assert_eq!(h.app().tab, None, "a meeting picked");
  click(&mut h, segment(TOPICS, 0));
  click(&mut h, Id::of(GEAR));
  click(&mut h, dictation_row(ids[0]));
  assert_eq!(h.app().tab, None, "a dictation picked");

  click(&mut h, Id::of(GEAR));
  h.key(NamedKey::Escape, Modifiers::empty());
  h.frame();
  assert_eq!(h.app().tab, None, "Escape");
  click(&mut h, Id::of(GEAR));
  click(&mut h, Id::of(GEAR));
  assert_eq!(h.app().tab, None, "the gear");
}

/// Every icon button's glyph is the one size, the bars', the lists' feet's and the Models rows'
/// alike; a ⋯ is named "More" with no tip, the others keep theirs.
#[test]
fn every_icon_button_is_one_size() {
  let home = Home::new("window-icons", &["parakeet-v3", "gigaam-v3"]);
  home.dictations(&[("One.", 3)]);
  home.meeting(30, CALL);
  let fake = Fake::default();
  let settings = Settings { model: Some("parakeet-v3".into()), ..Settings::default() };
  let mut h = home.harness(&fake, settings);
  let mut glyphs = Vec::new();
  let mut measure = |h: &Harness<Wavo>, ids: &[Id]| {
    for &id in ids {
      let r = h.rect(id.key("glyph")).unwrap_or_else(|| panic!("{id:?}: no glyph"));
      glyphs.push((id, r));
    }
  };
  let no_tip = |h: &Harness<Wavo>| {
    let tree = h.a11y();
    assert!(tree.lines().any(|l| l.trim() == r#"button "More""#), "{tree}");
    assert!(!tree.contains(r#""More" desc"#), "a ⋯ has no tip: {tree}");
  };

  let bar = ["play", "copy", "more"].map(Id::of);
  measure(&h, &[&[Id::of(GEAR), Id::of("dictations-more")], &bar[..]].concat());
  no_tip(&h);
  let tree = h.a11y();
  assert!(tree.contains(r#"button "Play the Recording" desc "Play the Recording""#), "{tree}");

  h.app_mut().show(Page::Meetings);
  h.frame();
  h.frame();
  measure(&h, &["copy", "more", "meetings-more"].map(Id::of));
  no_tip(&h);

  models_tab(&mut h, "ru");
  let row = ["download", "more"].map(|k| Id::of((k, "gigaam-v4")));
  measure(
    &h,
    &[&row[..], &[Id::of(("use", "gigaam-v3")), Id::of(("in-use", "parakeet-v3"))]].concat(),
  );
  no_tip(&h);
  fake.log().states.insert("gigaam-v4", Download::Preparing);
  h.redraw();
  h.frame();
  measure(&h, &[Id::of(("stop", "gigaam-v4"))]);
  for (id, r) in glyphs {
    assert!(r.w == icons::ICON && r.h == icons::ICON, "{id:?}: {r:?}");
  }
}

/// A search marks its matches, inside words too ("хуй" in "нахуй"): in the dictation's page on
/// the yellow, the first scrolled into view; in a row in bold, from a little before the match
/// where the row's start doesn't show it, the meetings' as the dictations'. With no search the
/// rows show their start and the page nothing marked.
#[test]
fn a_search_marks_its_matches_in_the_rows_and_the_page() {
  let s = "Да пошёл ты нахуй.";
  let i = s.find("нахуй").unwrap() + "на".len();
  let found = |s: &str| dictations::matches(s, "хуй").into_iter().map(|m| (m.start, m.end));
  assert_eq!(found(s).collect::<Vec<_>>(), [(i, i + "хуй".len())], "inside a word");
  assert_eq!(found("Хуй знает").collect::<Vec<_>>(), [(0, "Хуй".len())], "folded");

  let home = Home::new("window-marks", &["parakeet-v3"]);
  let filler = "Слушай, я тут подумал про релиз и про то, как мы будем его выкатывать. ".repeat(40);
  let far = format!("{filler}А ты мне начал отвечать: да пошёл ты нахуй, короче. Ладно, потом.");
  home.dictations(&[("Купи кофе.", 30), ("Хуй его знает, что там с релизом.", 20), (&far, 1)]);
  home.meeting(30, CALL);
  let fake = Fake::default();
  let mut h = home.harness(&fake, Settings::default());
  sized(&mut h);
  let texts = |h: &Harness<Wavo>| -> Vec<String> {
    let tree = h.a11y();
    let texts = tree.lines().filter_map(|l| l.trim().strip_prefix("static text \""));
    texts.map(|t| t.split('"').next().unwrap_or_default().to_owned()).collect()
  };
  let yellow = |h: &mut Harness<Wavo>| {
    let pane = h.rect(Id::of("dictation-text")).unwrap();
    let image = h.render();
    let (mut y, mut found) = (pane.y, false);
    while y < pane.y + pane.h && !found {
      let mut x = pane.x;
      while x < pane.x + pane.w && !found {
        let [r, g, b, _] = image.pixel(x, y);
        found = r > 230 && g > 190 && b < 120;
        x += 1.0;
      }

      y += 1.0;
    }

    found
  };
  let starts = texts(&h).iter().any(|t| t.starts_with("Слушай, я тут подумал"));
  assert!(starts && !texts(&h).iter().any(|t| t.starts_with('…')), "{:?}", texts(&h));
  assert!(!yellow(&mut h), "nothing marked");

  click(&mut h, Id::of(dictations::SEARCH));
  h.type_text("хуй");
  h.frame();
  h.advance(Duration::from_millis(200));
  for _ in 0..3 {
    h.frame();
  }

  let rows = texts(&h);
  let excerpt = rows.iter().find(|t| t.starts_with('…')).expect("an excerpt");
  assert!(excerpt.contains("нахуй") && excerpt.len() < far.len() / 4, "{rows:?}");
  assert!(
    rows.iter().any(|t| t == "Хуй его знает, что там с релизом."),
    "a match in view: {rows:?}"
  );
  assert!(h.scroll(Id::of("dictation-text")).unwrap().offset.y > 100.0, "scrolled to the match");
  assert!(yellow(&mut h), "the match marked");

  h.app_mut().dictations.search.clear();
  h.frame();
  h.frame();
  assert!(!texts(&h).iter().any(|t| t.starts_with('…')), "{:?}", texts(&h));
  assert!(!yellow(&mut h), "nothing marked");

  h.app_mut().show(Page::Meetings);
  h.frame();
  click(&mut h, Id::of(meetings::SEARCH));
  h.type_text("rounding");
  h.frame();
  h.frame();
  let rows = texts(&h);
  let excerpt = rows.iter().find(|t| t.starts_with('…')).expect("a meeting's excerpt");
  assert!(excerpt.contains("rounding happens per line"), "{rows:?}");
}

/// An item's bar, the dictation's and the meeting's: its title over the line under it, apart,
/// the two in the bar's middle; a hairline under the bar across the item's pane. None over the
/// settings.
#[test]
fn an_items_bar_has_a_hairline_under_it() {
  let home = Home::new("window-bar", &["parakeet-v3"]);
  home.dictations(&[("One.", 3)]);
  home.meeting(30, CALL);
  let fake = Fake::default();
  let mut h = home.harness(&fake, Settings::default());
  for topic in ["dictation", "meeting"] {
    if topic == "meeting" {
      h.app_mut().show(Page::Meetings);
      h.frame();
      h.frame();
    }

    let line = |h: &Harness<Wavo>, n: u8| h.rect(Id::of((dictations::BAR_TITLE, n))).unwrap();
    let (title, sub) = (line(&h, 0), line(&h, 1));
    assert!(sub.y - (title.y + title.h) >= 2.0, "{topic}: apart: {title:?} {sub:?}");
    let mid = (title.y + sub.y + sub.h) / 2.0;
    assert!((mid - 26.0).abs() <= 1.0, "{topic}: in the bar's middle: {title:?} {sub:?}");
    let rule = h.rect(Id::of(dictations::BAR_RULE)).unwrap();
    let side = h.rect(Id::of(TOPICS)).unwrap().w + 2.0 * INSET;
    let across = rule.x >= side && rule.x - side < 2.0 && rule.x + rule.w == h.size().w;
    assert!(rule.y == 52.0 && rule.h == 1.0 && across, "{topic}: under the bar: {rule:?}");
  }

  h.app_mut().show(Page::Settings(Tab::General));
  h.frame();
  assert!(h.rect(Id::of(dictations::BAR_RULE)).is_none(), "the settings");
}

/// The window `w` wide, its sidebar `side` of it, from the start: the sidebar's width as laid
/// out.
fn sidebar_at(h: &mut Harness<Wavo>, w: f32, side: f32) -> f32 {
  let size = h.size();
  h.app_mut().side = side / w;
  h.resize(nimbo::Size::new(w, size.h), 2.0);
  h.frame();
  h.frame();
  h.rect(Id::of(TOPICS)).unwrap().w + 2.0 * INSET
}

/// wavo's wordmark in the sidebar's bar: centred between the window's buttons and the gear,
/// clear of both, 20 high where there is room and lower in proportion where there isn't, never
/// squashed; at the bar's start without the buttons (off macOS); read as "Wavo".
#[test]
fn the_logo_sits_between_the_buttons_and_the_gear() {
  let home = Home::new("window-logo", &["parakeet-v3"]);
  let fake = Fake::default();
  // The window's buttons as a window with a toolbar has them.
  let lights = mac_titlebar("Wavo", true).buttons.unwrap();
  let (w, hi, _) = LOGO.rgba();
  let ratio = w as f32 / hi as f32;
  // Sidebars of 400, 300 and 240, and narrower than the window's least (the panes share it).
  let mut heights = Vec::new();
  for (w, side) in
    [(1000.0, 400.0), (1000.0, 300.0), (SIDE_MIN + DETAIL_MIN, SIDE_MIN), (520.0, 0.0)]
  {
    let mut h = home.harness(&fake, Settings::default());
    let width = sidebar_at(&mut h, w, side);
    assert!(side == 0.0 || (width - side).abs() < 1.0, "{w}: a sidebar of {width}");
    let (logo, gear) = (h.rect(Id::of(LOGO_ID)).unwrap(), h.rect(Id::of(GEAR)).unwrap());
    let (start, end) = (lights.x + lights.w, gear.x);
    assert!(logo.x >= start + 8.0 - 0.01 && logo.x + logo.w <= end - 8.0 + 0.01, "{w}: {logo:?}");
    let mid = logo.x + logo.w / 2.0;
    assert!((mid - (start + end) / 2.0).abs() < 0.5, "{w}: centred: {logo:?} {gear:?}");
    assert!((logo.y + logo.h / 2.0 - 26.0).abs() < 0.5, "{w}: on the buttons' middle: {logo:?}");
    assert!((logo.w - logo.h * ratio).abs() <= 0.5, "{w}: in proportion: {logo:?}");
    heights.push(logo.h);
  }

  let [h400, h300, h240, narrower] = heights[..] else { unreachable!() };
  assert_eq!((h400, h300, h240), (20.0, 20.0, 20.0), "{heights:?}");
  assert!(0.0 < narrower && narrower < h240, "{heights:?}");
  let mut h = home.harness(&fake, Settings::default());
  assert!(h.a11y().contains("\"Wavo\""), "{}", h.a11y());
  h.set_titlebar(None);
  sidebar_at(&mut h, 1000.0, 300.0);
  let logo = h.rect(Id::of(LOGO_ID)).unwrap();
  assert_eq!((logo.x, logo.h), (INSET, 20.0), "at the start");
}

/// The wordmark in sidebars of 240, 300 and 400, and off macOS, in both appearances. With
/// `WAVO_SHOTS` set (`make shots`), written there as `window-logo-*.png`.
#[test]
fn every_state_renders_the_logo() {
  let home = Home::new("window-logo-shots", &["parakeet-v3"]);
  home.dictations(&[("One.", 3)]);
  let dir = std::env::var_os("WAVO_SHOTS").map(PathBuf::from);
  for (look, appearance) in [("light", Appearance::LIGHT), ("dark", Appearance::DARK)] {
    let fake = Fake::default();
    let mut h = home.harness(&fake, Settings::default());
    h.event(Event::Appearance(appearance));
    let sides = [(SIDE_MIN + DETAIL_MIN, SIDE_MIN, "240"), (1000.0, 300.0, "300")];
    for (w, side, name) in [sides[0], sides[1], (1000.0, 400.0, "400"), (1000.0, 300.0, "plain")] {
      if name == "plain" {
        h.set_titlebar(None);
      }

      sidebar_at(&mut h, w, side);
      sized(&mut h);
      if let Some(dir) = &dir {
        std::fs::create_dir_all(dir).unwrap();
        h.shot(&dir.join(format!("window-logo-{name}-{look}.png"))).unwrap();
      }
    }
  }
}

/// A big history's foot in the narrowest sidebar and a wide one, in both appearances, the wide
/// one at 1× too: the ⋯ crisp at both. With `WAVO_SHOTS` set (`make shots`), written there as
/// `window-foot-big-*.png`.
#[test]
fn every_state_renders_a_big_foot() {
  let home = Home::new("window-foot-shots", &["parakeet-v3"]);
  home.dictations(&[("One.", 3)]);
  let dir = std::env::var_os("WAVO_SHOTS").map(PathBuf::from);
  for (look, appearance) in [("light", Appearance::LIGHT), ("dark", Appearance::DARK)] {
    let fake = Fake::default();
    let mut h = home.harness(&fake, Settings::default());
    h.event(Event::Appearance(appearance));
    sized(&mut h);
    // November 2, 2026, at noon UTC.
    h.app_mut().set_totals(18_323, (45 * 60 + 29) * 60_000, 1_793_620_800_000, 5_300_000_000);
    for (w, side, name) in [(SIDE_MIN + DETAIL_MIN, SIDE_MIN, "240"), (1000.0, 400.0, "400")] {
      sidebar_at(&mut h, w, side);
      if let Some(dir) = &dir {
        std::fs::create_dir_all(dir).unwrap();
        h.shot(&dir.join(format!("window-foot-big-{name}-{look}.png"))).unwrap();
      }
    }

    h.resize(h.size(), 1.0);
    h.frame();
    if let Some(dir) = &dir {
      h.shot(&dir.join(format!("window-foot-big-400-1x-{look}.png"))).unwrap();
    }
  }
}

/// A settings file from before the redesign loads into the values of the settings, a fixed one's
/// dropped, and Advanced shows each as stored; its switches change their settings.
#[test]
fn advanced_shows_an_older_files_values() {
  use crate::settings::{Activation, HudPosition, HudStyle};

  let home = Home::new("window-advanced", &["parakeet-v3", "gigaam-v3"]);
  let file = home.dir.path().join(crate::settings::FILE);
  let old = r#"{"schema_version": 1, "hotkey": "right_option", "activation": "hold_or_toggle",
    "auto_paste": true, "keep_in_clipboard": true, "unload_after_minutes": 15,
    "hud_position": "top", "hud_style": "gradient", "live_preview": false,
    "show_transcription_time": true, "meetings_model": "gigaam-v3", "meetings_language": "ru",
    "meetings_echo": false, "auto_update": false}"#;
  std::fs::write(&file, old).unwrap();
  let (settings, warning) = Settings::load(&file);
  assert_eq!(warning, None);
  let s = &settings;
  assert_eq!(
    (s.activation, s.hud_style, s.unload_after_minutes, s.hud_position),
    (Activation::HoldOrToggle, HudStyle::Gradient, Some(15), HudPosition::Top)
  );
  let fixed = Settings::default();
  let fixed = (fixed.keep_in_clipboard, fixed.show_transcription_time, fixed.meetings_echo);
  assert_eq!((s.keep_in_clipboard, s.show_transcription_time, s.meetings_echo), fixed);
  assert!(s.auto_update, "fixed: on");

  let fake = Fake::default();
  let mut h = home.harness(&fake, settings);
  // Tall enough for the whole page: the tree has what the scroll area shows.
  h.resize(nimbo::Size::new(WIDTH, 1000.0), 2.0);
  h.app_mut().show(Page::Settings(Tab::Advanced));
  h.frame();
  h.frame();
  let tree = h.a11y();
  for shown in [
    "\"Hold to talk, or tap to start and stop\"",
    "switch \"Paste automatically\" on",
    "switch \"Copy when not pasted\" off",
    "\"Top of the screen\"",
    "\"Gradient\"",
    "\"After 15 minutes\"",
    "\"System\"",
    "switch \"Show the text while speaking\" off",
  ] {
    assert!(tree.contains(shown), "{shown} in\n{tree}");
  }

  for gone in ["Keep the text on the clipboard", "Remove echo", "Check for updates"] {
    assert!(!tree.contains(gone), "{gone}: fixed");
  }

  // Meetings are transcribed as dictations are, their language detected: no model nor language.
  for gone in ["meetings-model", "meetings-lang"] {
    assert!(h.rect(Id::of(gone)).is_none(), "{gone}");
  }

  click(&mut h, Id::of("paste"));
  assert!(!fake.log().settings.auto_paste);
  click(&mut h, Id::of("copy"));
  assert!(fake.log().settings.copy_unpasted);
  click(&mut h, Id::of("live"));
  assert!(fake.log().settings.live_preview);
}

/// General says how the key records under the shortcut, as Advanced › Activation sets it.
#[test]
fn general_says_what_advanced_sets() {
  let home = Home::new("window-general-says", &["parakeet-v3"]);
  let fake = Fake::default();
  let settings =
    Settings { activation: crate::settings::Activation::PushToTalk, ..Settings::default() };
  let mut h = home.harness(&fake, settings);
  h.app_mut().show(Page::Settings(Tab::General));
  h.frame();
  let tree = h.a11y();
  assert!(tree.contains("\"Hold to talk.\""), "{tree}");
}

/// The insert shortcut's row: its switch turns it off and on again, and keys the other shortcut has
/// are not taken for either, which the row says until the next try.
#[test]
fn the_two_shortcuts_are_never_the_same() {
  let home = Home::new("window-insert-key", &["parakeet-v3"]);
  let fake = Fake::default();
  let keys = |fake: &Fake| {
    let s = fake.log().settings.clone();
    (s.hotkey, s.insert_hotkey)
  };
  let default = Settings::default();
  let both = (default.hotkey.clone(), default.insert_hotkey.clone());
  let mut h = home.harness(&fake, default);
  h.app_mut().show(Page::Settings(Tab::General));
  h.frame();
  click(&mut h, Id::of("insert-on"));
  assert_eq!(keys(&fake).1, None);
  assert!(h.rect(Id::of("insert-hotkey")).is_none(), "off: no recorder");
  click(&mut h, Id::of("insert-on"));
  assert_eq!(keys(&fake), both);

  let main =
    if cfg!(target_os = "macos") { Modifiers::ALT } else { Modifiers::CONTROL | Modifiers::ALT };
  for (row, note, taken) in
    [("insert-hotkey", "insert-note", main), ("hotkey", "shortcut-note", main | Modifiers::SHIFT)]
  {
    click(&mut h, Id::of(row));
    h.key(' ', taken);
    h.frame();
    assert_eq!(keys(&fake), both, "{row}");
    let said = h.text(Id::of(note)).unwrap_or_default();
    assert!(said.contains("already"), "{row}: {said}");
    click(&mut h, Id::of(row));
    assert!(h.rect(Id::of(note)).is_none(), "{row}: gone at the next try");
    h.key(NamedKey::Escape, Modifiers::empty());
    h.frame();
  }

  click(&mut h, Id::of("insert-hotkey"));
  h.key('k', main);
  h.frame();
  let hotkey = keys(&fake).1.unwrap();
  assert!(hotkey.ends_with("+k"), "{hotkey}");
  click(&mut h, Id::of("insert-reset"));
  assert_eq!(keys(&fake), both);
}

/// Whoever dictates with the insert shortcut's default can turn the insert on too: with the other's
/// default.
#[test]
fn the_insert_turns_on_beside_its_default_taken() {
  let home = Home::new("window-insert-taken", &["parakeet-v3"]);
  let fake = Fake::default();
  let default = Settings::default();
  let hotkey = default.insert_hotkey.clone().unwrap();
  let mut h = home.harness(&fake, Settings { hotkey, insert_hotkey: None, ..Settings::default() });
  h.app_mut().show(Page::Settings(Tab::General));
  h.frame();
  click(&mut h, Id::of("insert-on"));
  assert_eq!(fake.log().settings.insert_hotkey.as_ref(), Some(&default.hotkey));
  assert!(h.rect(Id::of("insert-note")).is_none());
}

/// General has the eight settings, by name, in their order.
#[test]
fn general_has_eight_settings() {
  let home = Home::new("window-general", &["parakeet-v3"]);
  let fake = Fake::default();
  let mut h = home.harness(&fake, Settings::default());
  h.app_mut().show(Page::Settings(Tab::General));
  h.frame();
  let tree = h.a11y();
  let names = [
    "Microphone",
    "Language",
    "Model",
    "Dictation shortcut",
    "Insert last dictation",
    "Record calls",
    "Beta",
    "Open at login",
    "Keep dictations",
  ];
  let at: Vec<usize> =
    names.iter().map(|n| tree.find(&format!("\"{n}\"")).unwrap_or(usize::MAX)).collect();
  assert!(at.iter().all(|&i| i != usize::MAX), "{names:?} in\n{tree}");
  assert!(at.windows(2).all(|w| w[0] < w[1]), "in order: {at:?}");

  click(&mut h, Id::of("login"));
  assert_eq!(fake.log().autostarts, [true]);
  if cfg!(target_os = "macos") {
    assert!(tree.contains("Asks when a call starts"), "{tree}");
    click(&mut h, Id::of("record-calls"));
    h.click_menu_item("Always");
    h.frame();
    assert_eq!(fake.log().settings.meetings_calls, OnCall::Always);
  }
}

/// The apps answered Never show under Record calls by name, until Ask Again clears them.
#[test]
fn ignored_apps_show_until_asked_again() {
  let home = Home::new("window-ignored-calls", &["parakeet-v3"]);
  let fake = Fake::default();
  let ignored = vec!["/Applications/zoom.us.app".to_string(), "com.apple.avconferenced".into()];
  fake.log().settings.meetings_ignored_apps = ignored.clone();
  let settings = Settings { meetings_ignored_apps: ignored, ..Settings::default() };
  let mut h = home.harness(&fake, settings);
  h.app_mut().show(Page::Settings(Tab::General));
  h.frame();
  let tree = h.a11y();
  for shown in ["\"Never asked about\"", "\"zoom.us, FaceTime\"", "button \"Ask Again\""] {
    assert!(tree.contains(shown), "{shown} in\n{tree}");
  }

  click(&mut h, Id::of("ask-again"));
  assert!(fake.log().settings.meetings_ignored_apps.is_empty());

  let mut h = home.harness(&fake, Settings::default());
  h.app_mut().show(Page::Settings(Tab::General));
  h.frame();
  assert!(!h.a11y().contains("Never asked about"), "none ignored: no row");
}

/// The models listed top to bottom, folds as `›`.
fn listed(h: &Harness<Wavo>) -> Vec<&'static str> {
  let all = engine::models().chain(h.app().customs());
  let mut rows: Vec<(f32, &str)> =
    all.filter_map(|m| Some((h.rect(model_row(m.name))?.y, m.name))).collect();
  for f in 0..3u8 {
    rows.extend(h.rect(Id::of(("fold", f))).map(|r| (r.y, "›")));
  }

  rows.sort_by(|a, b| a.0.total_cmp(&b.0));
  rows.into_iter().map(|r| r.1).collect()
}

/// The rows of `a` that `b` lists too, in `a`'s order.
fn common<'a>(a: &[&'a str], b: &[&str]) -> Vec<&'a str> {
  a.iter().copied().filter(|n| b.contains(n)).collect()
}

/// Clicks model `name`'s row by its name, with `mods`.
fn click_model(h: &mut Harness<Wavo>, name: &str, mods: Modifiers) {
  let r = h.rect(model_row(name)).unwrap_or_else(|| panic!("no row for {name}"));
  h.modifiers(mods).press(r.x + 40.0, r.y + r.h / 2.0);
  h.release(r.x + 40.0, r.y + r.h / 2.0);
  h.frame();
  h.frame();
}

/// The models selected, by name.
fn selected(h: &Harness<Wavo>) -> Vec<&'static str> {
  let sel = &h.app().models.sel;
  hub::MODELS.iter().filter(|m| sel.contains(&models::model_key(m))).map(|m| m.name).collect()
}

/// Settings › Models on `lang` (`""` for all languages).
fn models_tab(h: &mut Harness<Wavo>, lang: &'static str) {
  h.app_mut().show(Page::Settings(Tab::Models));
  h.app_mut().models.lang = Some(lang);
  h.frame();
  h.frame();
}

/// The foot is one line: the version, which asks for the About window, beside it the updater's
/// calm states, and the link to Check for Updates' popover, which says what the update waits for;
/// nothing over General's settings in any state, level with the sidebar's foot; the version alone
/// when this copy doesn't update itself; GitHub opens the source.
#[test]
fn the_footer_says_what_the_updater_does() {
  let home = Home::new("window-footer", &["parakeet-v3"]);
  let fake = Fake::default();
  let mut h = home.harness(&fake, Settings::default());
  h.app_mut().show(Page::Settings(Tab::General));
  h.frame();
  let (version, state, check) = (Id::of("version"), Id::of("update-state"), Id::of("updates"));
  // A copy that doesn't update itself: the version alone.
  assert!(h.rect(state).is_none() && h.rect(check).is_none());
  // Level with the sidebar's foot beside it.
  let mid = |r: Rect| r.y + r.h / 2.0;
  let (v, bar) =
    (h.rect(version).unwrap(), h.rect(dictations::foot_id("dictations-more")).unwrap());
  assert!((mid(v) - mid(bar)).abs() <= 1.0, "{v:?} beside {bar:?}");
  let mic = |h: &Harness<Wavo>| h.rect(Id::of("mic-row")).unwrap().y;
  let top = mic(&h);

  let r = || Release::test("1.2.0");
  for (update, said, link) in [
    (updater::State::Idle, None, Some("Check for Updates")),
    (updater::State::Checking, Some("Checking…"), None),
    (updater::State::UpToDate, Some("Up to date"), None),
    (updater::State::Available(r()), None, Some("Update Available")),
    (updater::State::Downloading(r(), 42), None, Some("Downloading… 42%")),
    (updater::State::Restarting(r()), None, Some("Restarting to Update")),
    (updater::State::Failed(Some(r()), "no space left".into()), None, Some("Update Failed")),
    (updater::State::Failed(None, "offline".into()), None, Some("Check Failed")),
    (updater::State::Relaunched("the swap failed".into()), None, Some("Update Failed")),
  ] {
    fake.log().update = Some(update.clone());
    h.redraw();
    h.frame();
    let named = h.rect(check).and_then(|_| h.find(Role::Link, link?)).map(|l| l.name);
    assert_eq!((h.text(state), named.as_deref()), (said, link), "{update:?}: {}", h.a11y());
    assert_eq!(mic(&h), top, "{update:?}: nothing over the settings");
    // One line: the version, the state and the links side by side.
    let mid = |id| h.rect(id).map(|r: Rect| (r.y + r.h / 2.0).round());
    let line = [version, Id::of(("link", "source")), Id::of(("link", "coffee"))].map(mid);
    assert!(line.iter().all(|y| y.is_some() && *y == line[0]), "{update:?}: {line:?}");
    if said.is_some() || link.is_some() {
      assert_eq!(mid(if link.is_some() { check } else { state }), line[0], "{update:?}");
    }
  }

  // While the popover shows, the link stays and says the update's state; the popover says the
  // rest.
  fake.log().update = Some(updater::State::Idle);
  h.redraw();
  h.frame();
  click(&mut h, check);
  assert_eq!(fake.log().checks, 1);
  assert!(h.rect(Id::of("updates-slot").key("popover")).is_some(), "the check's popover");
  for (update, link) in [
    (updater::State::Checking, "Check for Updates"),
    (updater::State::UpToDate, "Check for Updates"),
    (updater::State::Available(r()), "Update Available"),
    (updater::State::Downloading(r(), 7), "Downloading… 7%"),
  ] {
    fake.log().update = Some(update.clone());
    h.redraw();
    h.frame();
    assert!(h.rect(Id::of("updates-slot").key("popover")).is_some(), "{update:?}: closed");
    assert!(h.rect(state).is_none(), "{update:?}: said twice");
    assert!(h.find(Role::Link, link).is_some(), "{update:?}: {}", h.a11y());
    assert_eq!(mic(&h), top, "{update:?}: nothing over the settings");
  }

  h.key(NamedKey::Escape, Modifiers::empty());
  h.frame();
  assert!(h.rect(Id::of("updates-slot").key("popover")).is_none(), "closed");
  assert_eq!(fake.log().closed, 1, "the updater is told");
  click(&mut h, Id::of(("link", "source")));
  assert_eq!(fake.log().urls, ["https://github.com/vladkens/wavo-app"]);

  // The window closed over the popover: the updater is told too.
  click(&mut h, check);
  drop(h);
  assert_eq!(fake.log().closed, 2, "closed with the window");
}

/// The foot's one line fits the narrowest window in every language, Check for Updates its
/// longest: the links whole, side by side; only a dev build's long version gives way.
#[test]
fn the_footer_fits_the_narrowest_window() {
  let home = Home::new("window-footer-narrow", &["parakeet-v3"]);
  let fake = Fake::default();
  fake.log().update = Some(updater::State::Idle);
  let mut h = home.harness(&fake, Settings::default());
  let w = SIDE_MIN + DETAIL_MIN;
  h.resize(nimbo::Size::new(w, 600.0), 2.0);
  h.app_mut().show(Page::Settings(Tab::General));
  for (tag, _) in crate::LANGUAGES {
    h.set_locale(Locale::Tag(tag), crate::LOCALES);
    h.frame();
    h.frame();
    if let Some(dir) = std::env::var_os("FOOT_SHOTS") {
      h.shot(&PathBuf::from(dir).join(format!("foot-narrow-{tag}.png"))).unwrap();
    }

    // A release's version, as on its commit: a dev build's longer one may be cut.
    let line = (Id::of("version"), format!("v{}", env!("CARGO_PKG_VERSION")));
    let links = [
      (Id::of("updates"), t!("Check for Updates").to_string()),
      (Id::of(("link", "source")), "GitHub".to_owned()),
      (Id::of(("link", "coffee")), t!("Buy Me a Coffee").to_string()),
    ];
    let mut rects = vec![];
    for (id, text) in std::iter::once(&line).chain(&links) {
      let r = h.rect(*id).unwrap_or_else(|| panic!("{tag}: {id:?}"));
      assert!(r.w + 0.5 >= h.measure(text, nimbo::Font::ui(13.0)), "{tag}: {text} cut");
      rects.push(r);
    }

    assert!(rects[0].x >= SIDE_MIN && rects[3].x + rects[3].w <= w, "{tag}: {rects:?}");
    for pair in rects.windows(2) {
      assert!(pair[0].x + pair[0].w <= pair[1].x, "{tag}: {rects:?}");
      // One line: the same height and middle, so the same font sits on one baseline.
      let mid = |r: &nimbo::Rect| r.y + r.h / 2.0;
      let level =
        (pair[0].h - pair[1].h).abs() < 0.5 && (mid(&pair[0]) - mid(&pair[1])).abs() < 0.5;
      assert!(level, "{tag}: {rects:?}");
    }
  }
}

/// The version and the links stand under every settings page, at the same place and in the window
/// at its lowest, where the pages scroll.
#[test]
fn the_foot_is_under_every_page() {
  let home = Home::new("window-foot-pages", &["parakeet-v3"]);
  let mut h = home.harness(&Fake::default(), Settings::default());
  for height in [600.0, 440.0] {
    h.resize(nimbo::Size::new(880.0, height), 2.0);
    let mut first = None;
    for (tab, _) in TAB_NAMES {
      h.app_mut().show(Page::Settings(tab));
      h.frame();
      h.frame();
      let ids = [Id::of("version"), Id::of(("link", "source")), Id::of(("link", "coffee"))];
      let rects = ids.map(|id| h.rect(id).unwrap_or_else(|| panic!("{tab:?}: {id:?}")));
      assert!(rects.iter().all(|r| r.y > 0.0 && r.y + r.h <= height), "{tab:?}: {rects:?}");
      assert_eq!(*first.get_or_insert(rects), rects, "{tab:?}");
    }
  }
}

/// Once Wavo has been of use since it began to count, 50 dictations or a meeting's transcript, the
/// sidebar asks for a star on GitHub, never before: Star on GitHub opens the repository, it and
/// Already Starred put the plate away for good, its × until a later round, which counts again.
/// What came before doesn't count.
#[test]
fn a_star_is_asked_for_once() {
  let star = Id::of(STAR);
  let many = |n: i64| (0..n).map(|i| ("A dictation.", n - i)).collect::<Vec<_>>();
  let since = |min: f64| Settings {
    star_since: Some(now_ms() - (min * 60_000.0) as i64),
    ..Settings::default()
  };
  let shown = |home: &Home, settings: Settings| {
    let fake = Fake::default();
    let mut h = home.harness(&fake, settings);
    h.frame();
    h.frame();
    let on = h.rect(star).is_some();
    (fake, h, on)
  };

  let home = Home::new("window-star-early", &["parakeet-v3"]);
  home.dictations(&many(49));
  assert!(!shown(&home, since(60.0)).2, "49 dictations");

  let home = Home::new("window-star", &["parakeet-v3"]);
  home.dictations(&many(50));
  assert!(!shown(&home, Settings::default()).2, "not counting yet");
  assert!(!shown(&home, since(49.5)).2, "one of them before");
  let answered = |star| Settings { star: Some(star), ..since(60.0) };
  assert!(!shown(&home, answered(Star::Starred)).2, "starred");
  assert!(!shown(&home, answered(Star::Later(STAR_ROUND))).2, "put off in this round");
  assert!(shown(&home, answered(Star::Later(STAR_ROUND - 1))).2, "put off in an earlier round");
  let (fake, mut h, on) = shown(&home, since(60.0));
  assert!(on, "50 dictations");
  assert!(h.a11y().contains("\"Enjoying Wavo?\""), "{}", h.a11y());
  if let Some(dir) = std::env::var_os("WAVO_SHOTS").map(PathBuf::from) {
    h.shot(&dir.join("window-star.png")).unwrap();
    h.event(Event::Appearance(Appearance::DARK));
    h.set_locale(Locale::Tag("ru"), crate::LOCALES);
    h.frame();
    h.shot(&dir.join("window-star-ru-dark.png")).unwrap();
  }

  // Its buttons and its × inside it in every language, beside each other.
  // The topics' switch as wide as the sidebar lets it be, in English: a plate too wide widens it.
  let side = h.rect(Id::of(TOPICS)).unwrap();
  for (tag, _) in crate::LANGUAGES {
    h.set_locale(Locale::Tag(tag), crate::LOCALES);
    h.frame();
    let plate = h.rect(star).unwrap();
    let [github, starred, close] =
      ["github", "starred", "close"].map(|k| h.rect(Id::of((STAR, k))).unwrap());
    let inside =
      plate.x + plate.w <= side.x + side.w + 0.5 && close.x + close.w <= plate.x + plate.w;
    assert!(
      inside && starred.x + starred.w <= plate.x + plate.w,
      "{tag}: {plate:?} {starred:?} {close:?} in {side:?}"
    );
    assert!(
      github.x + github.w <= starred.x && (github.y - starred.y).abs() < 4.0,
      "{tag}: {github:?} {starred:?}"
    );
  }

  h.set_locale(Locale::Tag("en"), crate::LOCALES);
  h.frame();
  click(&mut h, Id::of((STAR, "github")));
  assert_eq!(fake.log().urls, ["https://github.com/vladkens/wavo-app"]);
  assert_eq!(h.app().settings.star, Some(Star::Starred));
  h.frame();
  assert!(h.rect(star).is_none(), "answered");

  let (fake, mut h, _) = shown(&home, since(60.0));
  click(&mut h, Id::of((STAR, "starred")));
  assert!(fake.log().urls.is_empty());
  assert_eq!(h.app().settings.star, Some(Star::Starred));
  h.frame();
  assert!(h.rect(star).is_none(), "already starred");

  let home = Home::new("window-star-meeting", &["parakeet-v3"]);
  home.meeting(5, &[(None, 0, "Hello there."), (Some(0), 2, "Hi.")]);
  assert!(!shown(&home, since(1.0)).2, "a meeting before");
  let (fake, mut h, on) = shown(&home, since(10.0));
  assert!(on, "a meeting's transcript");
  click(&mut h, Id::of((STAR, "close")));
  assert!(fake.log().urls.is_empty());
  let s = &h.app().settings;
  assert_eq!((s.star, s.star_since), (Some(Star::Later(STAR_ROUND)), None), "counted again later");
  h.frame();
  assert!(h.rect(star).is_none(), "put off");
}

/// The gear has a dot while an update waits for the person: one to install, or one that failed
/// to; none while it's calm, checking, downloading or restarting.
#[test]
fn the_gear_has_a_dot_while_an_update_waits() {
  use updater::State as U;
  let home = Home::new("window-gear-dot", &["parakeet-v3"]);
  let fake = Fake::default();
  let h = home.harness(&fake, Settings::default());
  let r = || Release::test("1.2.0");
  let states = [
    (None, false),
    (Some(U::Idle), false),
    (Some(U::Checking), false),
    (Some(U::UpToDate), false),
    (Some(U::Failed(None, "offline".into())), false),
    (Some(U::Available(r())), true),
    (Some(U::Downloading(r(), 40)), false),
    (Some(U::Restarting(r())), false),
    (Some(U::Failed(Some(r()), "no disk".into())), true),
    (Some(U::Relaunched("it didn't start".into())), true),
  ];
  for (state, dot) in states {
    fake.log().update = state.clone();
    assert_eq!(h.app().update_waits(), dot, "{state:?}");
  }
}

/// A click on the version line asks for the About window, as the app menu's About Wavo; it reads
/// as the text it was, with the pointing hand over it.
#[test]
fn the_version_opens_about() {
  let home = Home::new("window-about", &["parakeet-v3"]);
  let fake = Fake::default();
  let mut h = home.harness(&fake, Settings::default());
  h.app_mut().show(Page::Settings(Tab::General));
  h.frame();
  let button = h.find(Role::Button, crate::VERSION).expect("the version, a button");
  assert_eq!(Some(button.rect), h.rect(Id::of("version")));
  let r = button.rect;
  h.move_to(r.x + r.w / 2.0, r.y + r.h / 2.0);
  h.frame();
  assert_eq!(h.cursor(), Cursor::Pointer);
  assert_eq!(fake.log().abouts, 0);
  click(&mut h, Id::of("version"));
  assert_eq!(fake.log().abouts, 1);
}

/// Check for Updates' popover says what goes on in a short title, a failure's reason under it,
/// the download's percent beside its bar, and its one step, which goes to the updater; it stays
/// in the window at the link as its content changes.
#[test]
fn the_update_popover_says_what_goes_on() {
  let home = Home::new("window-update-popover", &["parakeet-v3"]);
  let fake = Fake::default();
  fake.log().update = Some(updater::State::Available(Release::test("1.2.0")));
  let mut h = home.harness(&fake, Settings::default());
  h.app_mut().show(Page::Settings(Tab::General));
  h.frame();
  let (link, step, notes) = (Id::of("updates"), Id::of("updates-step"), Id::of("updates-notes"));
  let card = Id::of("updates-slot").key("popover");
  click(&mut h, link);
  assert_eq!(fake.log().checks, 0, "an update to show: no check");
  let set = |h: &mut Harness<Wavo>, update: updater::State| {
    // The pointer away, as it rests while a download runs: no hover lays it out again.
    h.leave();
    h.frame();
    fake.log().update = Some(update);
    h.redraw();
    h.frame();
    // Placed again from its new size.
    h.frame();
  };

  let r = || Release::test("1.2.0");
  let mut noted = r();
  noted.notes = Some("https://github.com/vladkens/wavo-app/releases/tag/v1.2.0".into());
  let mut x = None;
  for (update, title, button, why) in [
    (updater::State::Checking, "Checking for updates…", None, None),
    (updater::State::UpToDate, "You’re up to date", None, None),
    (updater::State::Available(noted.clone()), "Wavo 1.2.0 is available", Some("Update"), None),
    (updater::State::Downloading(r(), 42), "Downloading Wavo 1.2.0…", None, None),
    (updater::State::Restarting(r()), "Wavo will restart to update", None, None),
    (
      updater::State::Failed(Some(r()), "no space left".into()),
      "Couldn’t update Wavo",
      Some("Try Again"),
      Some("No space left"),
    ),
    (
      updater::State::Failed(None, "offline".into()),
      "Couldn’t check for updates",
      Some("Try Again"),
      Some("Offline"),
    ),
    (
      updater::State::Relaunched("the swap failed".into()),
      "Couldn’t update Wavo",
      Some("Try Again"),
      Some("The swap failed"),
    ),
  ] {
    set(&mut h, update.clone());
    let at = h.rect(card).unwrap_or_else(|| panic!("{update:?}: closed"));
    h.redraw();
    h.frame();
    assert_eq!(h.rect(card), Some(at), "{update:?}: placed from its old size");
    // A title alone is as wide as it, under the arrow's middle; the rest share a place.
    if matches!(update, updater::State::Checking | updater::State::UpToDate) {
      let slot = h.rect(Id::of("updates-slot")).unwrap();
      let off = (at.x + at.w / 2.0 - (slot.x + slot.w / 2.0)).abs();
      assert!(off <= 1.0 && at.w < 260.0, "{update:?}: {at:?} under {slot:?}");
    } else {
      assert_eq!(at.x, *x.get_or_insert(at.x), "{update:?}: moved sideways");
    }
    let (size, by) = (h.size(), h.rect(link).unwrap());
    assert!(at.y >= 0.0 && at.y + at.h <= size.h, "{update:?}: {at:?} out of the window");
    assert!(at.y + at.h <= by.y || at.y >= by.y + by.h, "{update:?}: {at:?} over the link");
    assert_eq!(h.text(Id::of("updates-title")), Some(title), "{update:?}");
    let shown = h.rect(step).and_then(|_| h.find(Role::Button, button?)).map(|b| b.name);
    assert_eq!(shown.as_deref(), button, "{update:?}");
    if let Some(why) = why {
      assert!(h.find(Role::StaticText, why).is_some(), "{update:?}: {}", h.a11y());
    }
  }

  // The percent beside the bar, on its line.
  set(&mut h, updater::State::Downloading(r(), 42));
  let percent = h.rect(Id::of("updates-percent")).unwrap();
  assert_eq!(h.text(Id::of("updates-percent")), Some("42%"));
  let bar = h.find_all(Role::ProgressIndicator);
  let bar = bar.first().expect("the bar").rect;
  assert!(percent.x >= bar.x + bar.w, "{percent:?} beside {bar:?}");
  let mid = |r: Rect| (r.y + r.h / 2.0).round();
  assert_eq!(mid(percent), mid(bar), "{percent:?} on the bar's line {bar:?}");

  // Update to the download and as it counts, the popover stays where it was, the title too.
  let mut was = None;
  for update in [
    updater::State::Available(r()),
    updater::State::Downloading(r(), 5),
    updater::State::Downloading(r(), 100),
  ] {
    set(&mut h, update.clone());
    let now = (h.rect(card), h.rect(Id::of("updates-title")).map(|t| t.y));
    assert_eq!(now, *was.get_or_insert(now), "{update:?}");
  }

  // Its steps go to the updater.
  set(&mut h, updater::State::Available(noted));
  click(&mut h, notes);
  click(&mut h, step);
  set(&mut h, updater::State::Available(r()));
  assert!(h.rect(notes).is_none(), "no notes, no link");
  set(&mut h, updater::State::Failed(Some(r()), "no space left".into()));
  click(&mut h, step);
  assert_eq!(fake.log().acts, [updater::Act::Notes, updater::Act::Install, updater::Act::Retry]);
}

/// A click on a row selects it and uses nothing; Use uses the model, and nothing moves.
#[test]
fn a_click_selects_a_model_and_use_uses_it() {
  let home = Home::new("window-models", &["parakeet-v3", "gigaam-v3", "whisper-tiny"]);
  let fake = Fake::default();
  let settings = Settings { model: Some("parakeet-v3".into()), ..Settings::default() };
  let mut h = home.harness(&fake, settings);
  models_tab(&mut h, "ru");
  let order = listed(&h);
  click_model(&mut h, "gigaam-v3", Modifiers::empty());
  assert_eq!(selected(&h), ["gigaam-v3"]);
  assert_eq!(fake.log().settings.model.as_deref(), Some("parakeet-v3"), "a click uses nothing");
  assert!(h.rect(Id::of(("use", "parakeet-v3"))).is_none(), "in use");

  click(&mut h, Id::of(("use", "gigaam-v3")));
  assert_eq!(fake.log().settings.model.as_deref(), Some("gigaam-v3"));
  assert_eq!(selected(&h), ["gigaam-v3"], "the button's click, not the row's");
  let (gigaam, parakeet) = (Id::of(("use", "gigaam-v3")), Id::of(("use", "parakeet-v3")));
  assert!(h.rect(gigaam).is_none() && h.rect(parakeet).is_some());
  assert_eq!(listed(&h), order, "nothing moved");
}

/// TinyASR's models: a fold of their own with all languages, a row among a language's, found by
/// name; downloaded from the row as wavo's are.
#[test]
fn tinyasrs_models_are_listed_and_download() {
  // A model not measured in use, at the list's end, which opens there.
  let home = Home::new("window-tinyasr", &["gigaam-v4-dev"]);
  let fake = Fake::default();
  let used = Settings { model: Some("gigaam-v4-dev".into()), ..Settings::default() };
  let mut h = home.harness(&fake, used.clone());
  let (name, fold) = ("tinyasr-en-ru-uk", Id::of(("fold", 2u8)));
  let end = |h: &Harness<Wavo>, n: usize| listed(h).split_off(listed(h).len() - n);
  models_tab(&mut h, "");
  assert_eq!(end(&h, 3), ["›", "›", "gigaam-v4-dev"]);
  assert!(h.rect(fold).is_some() && h.a11y().contains("TinyASR"), "{}", h.a11y());
  click(&mut h, fold);
  h.frame();
  assert!(listed(&h).contains(&"tinyasr-am"), "open: {:?}", listed(&h));
  click(&mut h, fold);
  h.frame();
  assert_eq!(end(&h, 3), ["›", "›", "gigaam-v4-dev"], "closed");

  h.app_mut().models.search = "tinyasr".into();
  models_tab(&mut h, "uk");
  assert_eq!(listed(&h), [name]);
  let row = "TinyASR EN-RU-UK English, Russian, Ukrainian · 33 MB";
  assert!(h.a11y().contains(row), "{}", h.a11y());
  click(&mut h, Id::of(("download", name)));
  assert_eq!(fake.log().downloads, [name]);

  let mut h = home.harness(&fake, used);
  models_tab(&mut h, "");
  assert_eq!(end(&h, 4), ["›", name, "›", "gigaam-v4-dev"], "downloading, under the closed fold");
}

/// ⋯ and a right-click open the same menu, what the row's icon doesn't do: Show in Finder, Model
/// Page, Delete…, off for the model in use, with why; not on disk, Model Page alone.
#[test]
fn a_models_menu_shows_and_deletes_it() {
  let home = Home::new("window-model-menu", &["parakeet-v3", "gigaam-v3"]);
  let fake = Fake::default();
  let settings = Settings { model: Some("parakeet-v3".into()), ..Settings::default() };
  let mut h = home.harness(&fake, settings);
  h.set_native_menus(true);
  models_tab(&mut h, "ru");
  let labels = |menu: &Menu<usize>| -> Vec<(String, bool)> {
    menu.items().iter().map(|i| (i.label().to_owned(), i.is_enabled())).collect()
  };

  click(&mut h, Id::of(("more", "parakeet-v3")));
  let (_, menu) = h.context_menu(None).expect("the ⋯ menu");
  let finder = format!("Show in {}", nimbo::open::file_manager());
  let items = labels(&menu);
  assert!(!items.iter().any(|i| i.0 == "Use" || i.0 == "Download"), "the icon's: {items:?}");
  assert_eq!(items[0].0, finder);
  assert_eq!(items[1].0, "Model Page");
  assert!(items.contains(&("In use: choose another model first".to_owned(), false)), "{items:?}");
  assert_eq!(items.last().unwrap(), &("Delete…".to_owned(), false));
  h.frame();

  for state in [None, Some(Download::Preparing)] {
    if let Some(state) = state {
      fake.log().states.insert("gigaam-v4", state);
    }

    h.frame();
    click(&mut h, Id::of(("more", "gigaam-v4")));
    let (_, menu) = h.context_menu(None).expect("the ⋯ menu");
    assert_eq!(labels(&menu), [("Model Page".to_owned(), true)]);
    h.frame();
  }

  let r = h.rect(model_row("gigaam-v3")).unwrap();
  h.right_click(r.x + 40.0, r.y + r.h / 2.0);
  h.frame();
  let (_, menu) = h.context_menu(Some("Model Page")).expect("the row's menu");
  assert_eq!(labels(&menu).last().unwrap(), &("Delete…".to_owned(), true));
  h.frame();
  h.frame();
  assert_eq!(fake.log().urls, [hub::lookup("gigaam-v3").unwrap().card]);
  assert_eq!(selected(&h), ["gigaam-v3"], "a right-click selects the row");

  h.right_click(r.x + 40.0, r.y + r.h / 2.0);
  h.frame();
  h.context_menu(Some(&finder)).expect("the row's menu");
  h.frame();
  h.frame();
  let file = home.hub.resolve("gigaam-v3").unwrap();
  assert_eq!(fake.log().revealed, [file]);

  h.right_click(r.x + 40.0, r.y + r.h / 2.0);
  h.frame();
  h.context_menu(Some("Delete…")).expect("the row's menu");
  h.frame();
  h.frame();
  let ask = h.app().ask.as_ref().expect("the dialog");
  assert_eq!(ask.title, "Delete GigaAM v3?");
  assert!(ask.message.starts_with("It frees 274 MB"), "{}", ask.message);
  confirm(&mut h);
  assert_eq!(fake.log().deleted, ["gigaam-v3"]);
}

/// Download downloads and uses nothing; its ring says how far and stops it; a failure says why
/// in red and offers Retry. The row stays where it was.
#[test]
fn a_model_downloads_without_being_used_and_its_ring_stops_it() {
  let home = Home::new("window-download", &[]);
  let fake = Fake::default();
  let mut h = home.harness(&fake, Settings { language: "en".into(), ..Settings::default() });
  h.app_mut().show(Page::Settings(Tab::Models));
  h.frame();
  let order = listed(&h);
  click(&mut h, Id::of(("download", "parakeet-v2")));
  assert_eq!(fake.log().downloads, ["parakeet-v2"]);
  assert_eq!(fake.log().settings.model, None, "a download uses nothing");
  h.frame();
  let tree = h.a11y();
  assert!(tree.contains("42% · 306 MB / 730 MB · 4.0 MB/s"), "{tree}");
  assert_eq!(listed(&h), order, "nothing moved");
  click(&mut h, Id::of(("stop", "parakeet-v2")));
  assert_eq!(fake.log().cancelled, ["parakeet-v2"]);

  fake.log().states.insert("parakeet-v2", Download::Failed("connection reset".into()));
  h.frame();
  let error = h.text(model_row("parakeet-v2").key("error")).map(str::to_owned);
  assert_eq!(error.as_deref(), Some("Could not download: connection reset"));
  click(&mut h, Id::of(("download", "parakeet-v2")));
  assert_eq!(fake.log().downloads, ["parakeet-v2", "parakeet-v2"], "Retry");
}

/// ⌘-click and ⇧-click select several; Delete asks about those on disk, the one in use staying,
/// and the menu says how many go.
#[test]
fn several_models_are_deleted_together() {
  let names = ["parakeet-v3", "gigaam-v3", "whisper-turbo"];
  let home = Home::new("window-bulk", &names);
  let fake = Fake::default();
  let settings = Settings { model: Some("gigaam-v3".into()), ..Settings::default() };
  let mut h = home.harness(&fake, settings);
  models_tab(&mut h, "ru");
  click_model(&mut h, "parakeet-v3", Modifiers::empty());
  click_model(&mut h, "gigaam-v3", nimbo::CMD);
  click_model(&mut h, "whisper-turbo", nimbo::CMD);
  click_model(&mut h, "parakeet-ultra", nimbo::CMD);
  assert_eq!(selected(&h).len(), 4);
  click_model(&mut h, "parakeet-ultra", nimbo::CMD);
  assert_eq!(selected(&h).len(), 3, "⌘-click takes away");

  h.set_native_menus(true);
  let r = h.rect(model_row("whisper-turbo")).unwrap();
  h.right_click(r.x + 40.0, r.y + r.h / 2.0);
  h.frame();
  let (_, menu) = h.context_menu(None).expect("the selection's menu");
  let last = menu.items().last().unwrap();
  assert_eq!((last.label(), last.is_enabled()), ("Delete 2 Models…", true));
  h.frame();
  assert_eq!(selected(&h).len(), 3, "a right-click inside the selection keeps it");

  // A selected row's ⋯ is the selection's menu; another row's, its own.
  let labels = |menu: &Menu<usize>| -> Vec<String> {
    menu.items().iter().map(|i| i.label().to_owned()).collect()
  };
  click(&mut h, Id::of(("more", "parakeet-v3")));
  let (_, menu) = h.context_menu(None).expect("the selection's ⋯ menu");
  assert_eq!(labels(&menu).last().map(String::as_str), Some("Delete 2 Models…"));
  h.frame();
  click(&mut h, Id::of(("more", "parakeet-ultra")));
  let (_, menu) = h.context_menu(None).expect("the row's ⋯ menu");
  assert_eq!(labels(&menu), ["Model Page"]);
  h.frame();
  assert_eq!(selected(&h).len(), 3, "⋯ selects nothing");

  h.set_focus(Some(Id::of(models::LIST)));
  h.key(NamedKey::Delete, Modifiers::empty());
  h.frame();
  h.frame();
  let ask = h.app().ask.as_ref().expect("the dialog");
  assert_eq!(ask.title, "Delete 2 models?");
  assert!(ask.message.starts_with("They free 1.6 GB on this computer."), "{}", ask.message);
  assert!(ask.message.ends_with("GigaAM v3 is in use and stays."), "{}", ask.message);
  confirm(&mut h);
  let mut deleted = fake.log().deleted.clone();
  deleted.sort();
  assert_eq!(deleted, ["parakeet-v3", "whisper-turbo"]);
  assert!(h.app().models.sel.is_empty());
}

/// A row's icon says what it offers and does it: the cloud downloads, the ring stops, after a
/// failure the cloud again; on disk the circle uses, the check says it is in use and does
/// nothing. Each is named for assistive technology and on its hover.
#[test]
fn the_row_icons_download_stop_and_use() {
  let home = Home::new("window-model-icons", &["parakeet-v3", "gigaam-v3"]);
  let fake = Fake::default();
  let settings = Settings { model: Some("parakeet-v3".into()), ..Settings::default() };
  let mut h = home.harness(&fake, settings);
  models_tab(&mut h, "ru");
  let named = |h: &Harness<Wavo>, line: &str| h.a11y().lines().any(|l| l.trim() == line);
  let (get, stop) = (Id::of(("download", "gigaam-v4")), Id::of(("stop", "gigaam-v4")));
  assert!(named(&h, r#"button "Download" desc "Download""#), "{}", h.a11y());
  click(&mut h, get);
  assert_eq!(fake.log().downloads, ["gigaam-v4"]);

  fake.log().states.insert("gigaam-v4", Download::Preparing);
  h.frame();
  let stopping = r#"button "Stop the Download" desc "Stop the Download""#;
  assert!(h.rect(get).is_none() && named(&h, stopping), "{}", h.a11y());
  click(&mut h, stop);
  assert_eq!(fake.log().cancelled, ["gigaam-v4"]);
  assert!(h.app().models.sel.is_empty(), "the icon's click, not the row's");

  fake.log().states.insert("gigaam-v4", Download::Failed("offline".into()));
  h.frame();
  assert!(h.rect(stop).is_none() && named(&h, r#"button "Retry Download" desc "Retry Download""#));
  click(&mut h, get);
  assert_eq!(fake.log().downloads, ["gigaam-v4", "gigaam-v4"]);

  let (used, use_v3) = (Id::of(("in-use", "parakeet-v3")), Id::of(("use", "gigaam-v3")));
  assert!(h.rect(used).is_some() && h.rect(Id::of(("use", "parakeet-v3"))).is_none());
  assert!(named(&h, r#"static text "In Use" desc "In Use""#), "{}", h.a11y());
  click(&mut h, used);
  assert_eq!(fake.log().settings.model.as_deref(), Some("parakeet-v3"), "the check does nothing");
  assert!(named(&h, r#"button "Use" desc "Use""#));
  click(&mut h, use_v3);
  assert_eq!(fake.log().settings.model.as_deref(), Some("gigaam-v3"));
  assert!(h.rect(Id::of(("in-use", "gigaam-v3"))).is_some() && h.rect(use_v3).is_none());
}

/// The custom models of the tests: GigaAM-Tuned's repository, [crate::testing::tiny_gguf] as its
/// files.
const DEV: &str = "someone/GigaAM-Tuned-GGUF";
const DEV_LINK: &str = "https://huggingface.co/someone/GigaAM-Tuned-GGUF";
const DEV_FILES: [&str; 2] = ["GigaAM-Tuned-10K-Q8_0.gguf", "GigaAM-Tuned-Q8_0.gguf"];

/// The custom model `file` of [DEV] as Add Model's check finds it: made from a cache of its own,
/// the Hub's stand-in, not the window's.
fn dev_model(file: &str) -> &'static ModelInfo {
  let remote = TempDir::new("window-hub-remote");
  let hub = Hub::at(remote.path());
  crate::testing::custom(&hub, DEV, file, &crate::testing::tiny_gguf());
  hub.lookup(&format!("{DEV}/{file}")).unwrap()
}

/// Add Model's check of [DEV_LINK]: its two files.
fn dev_found() -> Check {
  let file = |f: &str| {
    let m = dev_model(f);
    models::Candidate { file: f.into(), size: m.size, model: Ok(m) }
  };
  Check::Found(DEV_LINK.into(), DEV_FILES.map(file).to_vec())
}

/// A file of [DEV_LINK] that is no model Wavo runs, as wavo says why.
fn aligner() -> models::Candidate {
  let why = "general.architecture is \"qwen3_forced_aligner\", only gigaam, parakeet, whisper, \
             moonshine, cohere_v2 and qwen3_asr are supported";
  let file = "Qwen3-ForcedAligner-0.6B-Q8_0.gguf".to_owned();
  models::Candidate { file, size: 994_515_296, model: Err(why.into()) }
}

/// The name of button `id`, as assistive technology reads it.
fn button(h: &Harness<Wavo>, id: Id) -> Option<String> {
  h.find_all(Role::Button).into_iter().find(|b| b.id == id).map(|b| b.name)
}

/// The button of Add Model's file `file`.
fn found_button(h: &Harness<Wavo>, file: &str) -> Option<String> {
  button(h, Id::of(("found", file)).key("act"))
}

/// Settings › Models with Add Model's popover open, the link typed.
fn add_model(h: &mut Harness<Wavo>, link: &str) {
  models_tab(h, "");
  click(h, Id::of(models::ADD));
  assert!(h.rect(Id::of(models::ADD).key("popover")).is_some(), "the popover");
  h.type_text(link);
  h.frame();
}

/// Add Model checks a link on the shell's thread: Check says "Checking…" and takes no second
/// click; then each file the link holds with what it is and Download, a file Wavo can't run with
/// why and no button, or why the link could not be checked; till then, and for another link,
/// what to paste. The popover keeps its height through it all.
#[test]
fn add_model_checks_a_link_and_lists_its_files() {
  let home = Home::new("window-add-model", &["parakeet-v3"]);
  let fake = Fake::default();
  let mut h =
    home.harness(&fake, Settings { model: Some("parakeet-v3".into()), ..Settings::default() });
  models_tab(&mut h, "");
  let (card, tip) = (Id::of(models::ADD).key("popover"), Id::of("add-model-tip"));
  assert!(h.rect(card).is_none());
  click(&mut h, Id::of(models::ADD));
  assert!(h.rect(card).is_some() && h.rect(tip).is_some(), "the popover, what to paste");
  assert_eq!(h.focus_id(), Some(Id::of(models::LINK)), "the field takes the keys");
  let high = h.rect(card).unwrap().h;
  click(&mut h, Id::of(models::CHECK));
  assert!(fake.log().links.is_empty(), "nothing typed, nothing checked");

  click(&mut h, Id::of(models::LINK));
  h.type_text(DEV_LINK);
  h.key(NamedKey::Enter, Modifiers::empty());
  h.frame();
  assert_eq!(fake.log().links, [DEV_LINK]);
  assert_eq!(button(&h, Id::of(models::CHECK)).as_deref(), Some("Checking…"));
  click(&mut h, Id::of(models::CHECK));
  assert_eq!(fake.log().links, [DEV_LINK], "one check at a time");
  assert_eq!(h.rect(card).unwrap().h, high, "checking");

  // Its two files, each with its own button.
  fake.log().check = Some(dev_found());
  h.frame();
  for f in DEV_FILES {
    let id = Id::of(("found", f));
    assert_eq!(h.text(id.key("file")), Some(f));
    let what = h.text(id.key("what")).unwrap_or_default();
    let does = "lowercase, no punctuation, word times, ANE";
    let what = what.replace('\u{a0}', " ");
    assert_eq!(what, format!("Based on GigaAM v3 CTC · Russian · 175 KB · {does}"));
    assert!(h.rect(id.key("act")).is_some(), "{f}: Download");
  }

  assert_eq!(
    DEV_FILES.map(|f| found_button(&h, f)),
    [Some("Download".into()), Some("Download".into())]
  );
  assert_eq!(button(&h, Id::of(models::CHECK)).as_deref(), Some("Check"), "checked");
  assert_eq!(h.rect(card).unwrap().h, high, "two files");

  // A file Wavo can't run: why, and no button.
  fake.log().check = Some(Check::Found(DEV_LINK.into(), vec![aligner()]));
  h.frame();
  let id = Id::of(("found", aligner().file.as_str()));
  let what = h.text(id.key("what")).unwrap_or_default();
  assert!(what.starts_with("Wavo can’t run it: general.architecture is"), "{what}");
  assert!(h.rect(id.key("act")).is_none());
  assert_eq!(h.rect(card).unwrap().h, high, "a file it can't run");

  // The link could not be checked.
  let why = "Could not check the link: someone/GigaAM-Tuned-GGUF: no such model repository";
  fake.log().check = Some(Check::Failed(DEV_LINK.into(), why.into()));
  h.frame();
  assert_eq!(h.text(Id::of("model-check-error")), Some(why));
  assert_eq!(h.rect(card).unwrap().h, high, "an error");

  // Another link's check: what to paste again.
  fake.log().check = Some(Check::Failed("hf.co/someone/else".into(), why.into()));
  h.frame();
  assert!(h.rect(tip).is_some() && h.rect(Id::of("model-check-error")).is_none());

  // Escape closes it, and only it; the link typed stays for the next time.
  h.key(NamedKey::Escape, Modifiers::empty());
  h.frame();
  h.frame();
  assert!(h.rect(card).is_none());
  assert_eq!(h.app().tab, Some(Tab::Models));
  assert_eq!(h.app().models.link, DEV_LINK);
}

/// What Add Model answers for wavo's: why a file doesn't run without wavo's "invalid model", why
/// a link doesn't check, and not a link said in the app's words rather than with every model
/// wavo knows.
#[test]
fn add_model_says_wavos_answers_in_its_words() {
  let llama = wavo::Error::Model("general.architecture is \"llama\"".into());
  assert_eq!(models::why(llama), "general.architecture is \"llama\"");
  let link = || DEV_LINK.to_owned();
  let gated = wavo::Error::Hub("someone/private: no such model repository".into());
  let why = "Could not check the link: someone/private: no such model repository";
  assert_eq!(Check::of(link(), Err(gated)), Check::Failed(link(), why.into()));
  let unknown = wavo::Error::UnknownModel { name: "not a link".into(), suggestion: None };
  let Check::Failed(_, why) = Check::of("not a link".into(), Err(unknown)) else { panic!() };
  assert!(why.starts_with("This is not a link to Hugging Face"), "{why}");
}

/// Download in Add Model downloads the file as a model of Wavo's downloads, using nothing: the
/// model is listed first, its download's ring and progress there, and its button says Stop,
/// which stops it; the row stays, and after a failure the button says Retry and why.
#[test]
fn add_model_downloads_a_file_as_wavos_downloads() {
  let home = Home::new("window-add-download", &["parakeet-v3"]);
  let fake = Fake::default();
  let mut h =
    home.harness(&fake, Settings { model: Some("parakeet-v3".into()), ..Settings::default() });
  add_model(&mut h, DEV_LINK);
  h.key(NamedKey::Enter, Modifiers::empty());
  fake.log().check = Some(dev_found());
  h.frame();
  let order = listed(&h);
  let m = dev_model(DEV_FILES[1]);
  let found = Id::of(("found", DEV_FILES[1]));
  click(&mut h, found.key("act"));
  assert_eq!(fake.log().downloads, [m.name]);
  assert_eq!(fake.log().settings.model.as_deref(), Some("parakeet-v3"), "a download uses nothing");
  h.frame();
  let now = listed(&h);
  assert_eq!(now[0], m.name, "the custom model first, in view");
  assert_eq!(common(&now, &order), common(&order, &now), "nothing else moved");
  let progress = "42% · 74 KB / 175 KB · 4.0 MB/s";
  assert_eq!(h.text(found.key("what")), Some(progress));
  assert_eq!(found_button(&h, DEV_FILES[1]).as_deref(), Some("Stop"));
  assert!(h.rect(Id::of(("stop", m.name))).is_some(), "the list's ring");
  assert!(h.a11y().contains(progress));

  click(&mut h, found.key("act"));
  assert_eq!(fake.log().cancelled, [m.name]);
  h.frame();
  assert_eq!(listed(&h)[0], m.name, "listed still");
  assert!(h.rect(Id::of(("download", m.name))).is_some(), "the list's cloud");

  fake.log().states.insert(m.name, Download::Failed("connection reset".into()));
  h.frame();
  assert_eq!(h.text(found.key("what")), Some("Could not download: connection reset"));
  click(&mut h, found.key("act"));
  assert_eq!(fake.log().downloads, [m.name, m.name], "Retry");
}

/// Add Model takes the meetings' own models, the speech detector and the speaker model, for what
/// they are: no button, as meetings download them.
#[test]
fn add_model_leaves_the_meetings_models_to_meetings() {
  let home = Home::new("window-add-meetings", &["parakeet-v3"]);
  let fake = Fake::default();
  let mut h = home.harness(&fake, Settings::default());
  add_model(&mut h, "gigaam-vad");
  h.key(NamedKey::Enter, Modifiers::empty());
  let file =
    |m: &'static ModelInfo| models::Candidate { file: m.file(), size: m.size, model: Ok(m) };
  let found = [engine::detector(), engine::diarizer()].map(file);
  fake.log().check = Some(Check::Found("gigaam-vad".into(), found.to_vec()));
  h.frame();
  for c in &found {
    assert_eq!(found_button(&h, &c.file), None, "{}", h.a11y());
    let what = h.text(Id::of(("found", c.file.as_str())).key("what"));
    assert_eq!(what, Some("For meetings: Wavo downloads it when a meeting needs it."));
  }
}

/// A file a keyboard layout's row names but that is not on disk downloads from Add Model.
#[test]
fn add_model_downloads_a_file_a_layout_names() {
  let home = Home::new("window-add-layout", &["parakeet-v3"]);
  let fake = Fake::default();
  let m = dev_model(DEV_FILES[1]);
  let rows = [("ru".to_owned(), Some(m.name.to_owned()))].into();
  let language = crate::settings::KEYBOARD.into();
  let mut h =
    home.harness(&fake, Settings { language, keyboard_models: rows, ..Settings::default() });
  add_model(&mut h, DEV_LINK);
  h.key(NamedKey::Enter, Modifiers::empty());
  fake.log().check = Some(dev_found());
  h.frame();
  assert_eq!(found_button(&h, DEV_FILES[1]).as_deref(), Some("Download"), "{}", h.a11y());
  click(&mut h, Id::of(("found", DEV_FILES[1])).key("act"));
  assert_eq!(fake.log().downloads, [m.name]);
  assert_eq!(found_button(&h, DEV_FILES[1]).as_deref(), Some("Stop"));
}

/// A custom model on disk is listed first under every language it knows, marked Custom with its
/// repository on hover, said as based on wavo's model; Use uses it by its custom name, as
/// General's Model does; its menu shows it on Hugging Face and deletes it once it's not in use;
/// Add Model offers Use for it, In Use once used.
#[test]
fn a_custom_model_is_listed_used_and_deleted() {
  let home = Home::new("window-custom", &["gigaam-v3", "parakeet-v3"]);
  let m = home.custom(DEV_FILES[1]);
  assert_eq!(m.name, "someone/GigaAM-Tuned-GGUF/GigaAM-Tuned-Q8_0.gguf");
  let fake = Fake::default();
  let mut h =
    home.harness(&fake, Settings { model: Some("gigaam-v3".into()), ..Settings::default() });
  h.set_native_menus(true);
  models_tab(&mut h, "ru");
  let row = model_row(m.name);
  assert_eq!(listed(&h)[0], m.name);
  assert!(h.rect(row.key("custom")).is_some(), "the badge");
  let line = r#"row "GigaAM-Tuned-Q8_0 Based on GigaAM v3 CTC · Russian · 175 KB · ANE""#;
  assert!(h.a11y().lines().any(|l| l.trim() == line), "{}", h.a11y());
  assert!(h.a11y().contains(r#"desc "From someone/GigaAM-Tuned-GGUF on Hugging Face""#));
  models_tab(&mut h, "en");
  assert!(h.rect(row).is_none(), "not under a language it doesn't know");
  models_tab(&mut h, "ru");
  h.app_mut().models.search = "custom".into();
  h.frame();
  h.frame();
  assert_eq!(listed(&h), [m.name], "found as custom");
  h.app_mut().models.search.clear();
  h.frame();

  click(&mut h, Id::of(("use", m.name)));
  assert_eq!(fake.log().settings.model.as_deref(), Some(m.name));
  assert!(h.rect(Id::of(("in-use", m.name))).is_some());
  assert_eq!(h.app().pick.active.map(|i| h.app().found[i].0.name), Some(m.name));
  assert_eq!(h.app().model_note(), None);

  let labels = |menu: &Menu<usize>| -> Vec<(String, bool)> {
    menu.items().iter().map(|i| (i.label().to_owned(), i.is_enabled())).collect()
  };
  click(&mut h, Id::of(("more", m.name)));
  let (_, menu) = h.context_menu(None).expect("the ⋯ menu");
  let items = labels(&menu);
  assert_eq!(items[1], ("Show on Hugging Face".to_owned(), true));
  assert_eq!(items.last().unwrap(), &("Delete…".to_owned(), false), "in use");
  h.frame();

  // Add Model knows it's on disk and used.
  add_model(&mut h, DEV_LINK);
  h.key(NamedKey::Enter, Modifiers::empty());
  fake.log().check = Some(dev_found());
  h.frame();
  let buttons = DEV_FILES.map(|f| found_button(&h, f));
  assert_eq!(buttons, [Some("Download".into()), Some("In Use".into())], "{}", h.a11y());
  h.key(NamedKey::Escape, Modifiers::empty());
  h.frame();
  h.frame();

  models_tab(&mut h, "ru");
  click(&mut h, Id::of(("use", "gigaam-v3")));
  let r = h.rect(row).unwrap();
  h.right_click(r.x + 40.0, r.y + r.h / 2.0);
  h.frame();
  h.context_menu(Some("Show on Hugging Face")).expect("the row's menu");
  h.frame();
  h.frame();
  assert_eq!(fake.log().urls, ["https://huggingface.co/someone/GigaAM-Tuned-GGUF"]);
  h.right_click(r.x + 40.0, r.y + r.h / 2.0);
  h.frame();
  h.context_menu(Some("Delete…")).expect("the row's menu");
  h.frame();
  h.frame();
  let ask = h.app().ask.as_ref().expect("the dialog");
  assert_eq!(ask.title, "Delete GigaAM-Tuned-Q8_0?");
  confirm(&mut h);
  assert_eq!(fake.log().deleted, [m.name]);
}

/// A custom model chosen whose file is gone is as a built-in one that is: another transcribes,
/// and the note and General's Model say which, by the custom model's name.
#[test]
fn a_custom_model_gone_is_as_a_built_in_one_gone() {
  let home = Home::new("window-custom-gone", &["parakeet-v3"]);
  let m = dev_model(DEV_FILES[1]);
  let fake = Fake::default();
  let mut h = home.harness(&fake, Settings { model: Some(m.name.into()), ..Settings::default() });
  let note = h.app().model_note();
  assert_eq!(
    note.as_deref(),
    Some("GigaAM-Tuned-Q8_0 is not on disk: Parakeet v3 transcribes instead.")
  );
  h.app_mut().show(Page::Settings(Tab::General));
  h.frame();
  assert!(h.a11y().contains("GigaAM-Tuned-Q8_0 (not on disk)"), "{}", h.a11y());
  models_tab(&mut h, "");
  assert!(h.rect(model_row(m.name)).is_none(), "neither on disk nor downloading");
}

/// A model transcribing in place of a chosen one gone is not in use as chosen: Use makes it the
/// choice from Models, the page that says so (#100).
#[test]
fn a_model_in_a_gone_one_s_place_can_be_used() {
  let home = Home::new("window-gone-use", &["parakeet-v3"]);
  let fake = Fake::default();
  let mut h =
    home.harness(&fake, Settings { model: Some("gigaam-v3".into()), ..Settings::default() });
  models_tab(&mut h, "ru");
  assert!(h.rect(Id::of(("in-use", "parakeet-v3"))).is_none(), "{}", h.a11y());
  click(&mut h, Id::of(("use", "parakeet-v3")));
  assert_eq!(fake.log().settings.model.as_deref(), Some("parakeet-v3"));
}

/// A custom model chosen whose file is gone, with no other on disk: the note doesn't send to a
/// row Models doesn't have, as it does for wavo's model.
#[test]
fn a_custom_model_gone_alone_asks_for_a_model() {
  let home = Home::new("window-custom-gone-alone", &[]);
  let note = |model: &str| {
    let settings = Settings { model: Some(model.into()), ..Settings::default() };
    home.harness(&Fake::default(), settings).app().model_note()
  };
  let custom = note(dev_model(DEV_FILES[1]).name);
  assert_eq!(
    custom.as_deref(),
    Some("GigaAM-Tuned-Q8_0 is not on disk: download a model in Models.")
  );
  let wavos = note("parakeet-v3");
  assert_eq!(wavos.as_deref(), Some("Parakeet v3 is not on disk: download it again in Models."));
}

/// The models that write without punctuation come after the others, in the list whatever the
/// language or the search, a triangle after the name saying so on its hover.
#[test]
fn models_without_punctuation_come_last_with_a_triangle() {
  let home = Home::new("window-model-plain", &["gigaam-v3-ctc"]);
  let fake = Fake::default();
  let mut h = home.harness(&fake, Settings::default());
  models_tab(&mut h, "ru");
  let plain = ["gigaam-v3-rnnt", "gigaam-v3-ctc", "gigaam-multilingual"];
  let rows: Vec<&str> = listed(&h).into_iter().take_while(|r| *r != "›").collect();
  let at = rows.len() - plain.len();
  let mut last = rows[at..].to_vec();
  last.sort();
  let mut want = plain.to_vec();
  want.sort();
  assert_eq!(last, want, "{rows:?}");
  assert!(rows[..at].iter().all(|m| engine::lookup(m).unwrap().punctuated), "{rows:?}");
  for m in plain {
    assert!(h.rect(model_row(m).key("plain")).is_some(), "{m}");
  }

  assert!(h.rect(model_row("gigaam-v4").key("plain")).is_none());
  let tip = r#"static text "Writes in lowercase, without punctuation" desc "Writes in lowercase, without punctuation""#;
  assert!(h.a11y().lines().any(|l| l.trim() == tip), "{}", h.a11y());
  let caption = h.a11y();
  assert!(!caption.contains("no punctuation"), "not in the caption: {caption}");

  h.app_mut().models.search = "gigaam".into();
  h.frame();
  let found = listed(&h);
  assert_eq!(found[found.len() - plain.len()..].iter().filter(|m| plain.contains(m)).count(), 3);
}

/// Opened, the list shows the model in use where it lies, selecting nothing.
#[test]
fn the_model_in_use_shows_when_the_list_opens() {
  let home = Home::new("window-model-reveal", &["parakeet-v3"]);
  let fake = Fake::default();
  let settings = Settings { model: Some("parakeet-v3".into()), ..Settings::default() };
  let mut h = home.harness(&fake, Settings { language: "en".into(), ..settings });
  h.app_mut().show(Page::Settings(Tab::Models));
  h.frame();
  h.frame();
  let list = h.rect(Id::of(models::LIST)).unwrap();
  let row = h.rect(model_row("parakeet-v3")).expect("the model in use built");
  assert!(row.y >= list.y && row.y + row.h <= list.y + list.h, "{row:?} in {list:?}");
  assert!(h.rect(model_row("parakeet-v2")).is_none_or(|r| r.y + r.h <= list.y), "scrolled");
  assert!(selected(&h).is_empty());
}

/// The language starts as the dictation's; one with models of too many errors folds them under
/// a row, which opens with a click and selects nothing; a search lists all it finds, flat, or
/// says none matches.
#[test]
fn the_list_follows_the_language_and_the_search() {
  let home = Home::new("window-model-lang", &["parakeet-v3"]);
  let fake = Fake::default();
  let mut h = home.harness(&fake, Settings { language: "el".into(), ..Settings::default() });
  h.app_mut().show(Page::Settings(Tab::Models));
  h.frame();
  h.frame();
  let shown = |h: &Harness<Wavo>, name: &str| h.rect(model_row(name)).is_some();
  assert!(shown(&h, "whisper-turbo") && !shown(&h, "parakeet-v2"), "Greek's");
  assert!(h.a11y().contains("\"Recommended\""));
  // parakeet-v3, on disk, opens its fold.
  let poor = Id::of(("fold", 1u8));
  assert!(shown(&h, "parakeet-v3") && shown(&h, "parakeet-ultra"), "open");
  click(&mut h, poor);
  assert!(!shown(&h, "parakeet-v3") && !shown(&h, "parakeet-ultra"), "closed");
  assert!(h.app().models.sel.is_empty(), "a fold's click selects nothing");

  models_tab(&mut h, "bn");
  let note = h.text(Id::of("no-usable-model")).map(str::to_owned);
  assert_eq!(note.as_deref(), Some("No model recognizes Bengali well yet."));
  assert!(!h.a11y().contains("\"Recommended\""));

  h.app_mut().models.search = "moonshine".into();
  models_tab(&mut h, "");
  assert_eq!(listed(&h), ["moonshine-tiny", "moonshine-base"]);
  h.app_mut().models.search = "nothing like it".into();
  h.frame();
  assert_eq!(h.text(Id::of("no-model-matches")), Some("No model matches"));
  assert_eq!(h.text(Id::of("models-on-disk")), Some("1 model on disk · 740 MB"));
}

/// With Keyboard layout, each layout's language under Language picks its model, the main one is
/// the default; Download More… opens Models on that language.
#[test]
fn keyboard_languages_pick_their_models() {
  let home = Home::new("window-keyboard", &["parakeet-v3", "gigaam-v3"]);
  let fake = Fake::default();
  let settings = Settings { language: crate::settings::KEYBOARD.into(), ..Settings::default() };
  let mut h = home.harness(&fake, settings);
  h.app_mut().layouts = vec![("ru".into(), "Russian – PC".into()), ("en".into(), "ABC".into())];
  h.app_mut().show(Page::Settings(Tab::General));
  h.frame();
  h.frame();
  assert!(h.a11y().contains("\"Default model\""));
  let ru = Id::of("keyboard-ru");
  click(&mut h, ru);
  click(&mut h, ru.key(("item", 2usize)));
  let ru_model = fake.log().settings.keyboard_models.get("ru").cloned().flatten();
  assert!(ru_model.is_some(), "{:?}", fake.log().settings.keyboard_models);
  click(&mut h, ru);
  click(&mut h, ru.key(("item", 0usize)));
  assert_eq!(fake.log().settings.keyboard_models.get("ru"), Some(&None), "the default");

  click(&mut h, ru);
  let last = h.app().keyboard_choices("ru").0.len() - 1;
  click(&mut h, ru.key(("item", last)));
  assert_eq!(h.app().tab, Some(Tab::Models));
  assert_eq!(h.app().models.lang, Some("ru"));
}

/// A voice's name in its popover names every line of it, in the window and the transcript.
#[test]
fn a_voice_is_named_for_all_its_lines() {
  let home = Home::new("window-voice", &["parakeet-v3"]);
  let dir = home.meeting(30, CALL);
  let fake = Fake::default();
  let mut h = home.harness(&fake, Settings::default());
  h.app_mut().show(Page::Meetings);
  h.frame();
  h.frame();
  let voice = Id::of(("voice", 1));
  click(&mut h, voice);
  h.frame();
  assert!(h.rect(voice.key("popover")).is_some(), "the popover");
  h.type_text("Marco");
  h.key(NamedKey::Enter, Modifiers::empty());
  h.frame();
  h.frame();
  let manifest = Manifest::load(&dir).unwrap();
  assert_eq!(manifest.names.values().collect::<Vec<_>>(), ["Marco"]);
  let text = std::fs::read_to_string(dir.join(crate::meeting::TRANSCRIPT)).unwrap();
  assert_eq!(text.matches("**Marco**").count(), 2, "{text}");
  assert!(text.contains("**Them 1**"), "{text}");
  assert!(h.rect(voice.key("popover")).is_none(), "closed");
}

/// Stop Recording in the window stops the meeting; till then its day and the totals count its
/// time so far, not the 0 s its manifest has.
#[test]
fn stop_recording_is_in_the_window() {
  let home = Home::new("window-stop", &["parakeet-v3"]);
  let dir = home.meeting(0, &[]);
  let manifest =
    Manifest { state: State::Recording, started_at: now_ms() - 65_000, ..Manifest::default() };
  manifest.save(&dir).unwrap();
  let fake = Fake::default();
  let mut h = home.harness(&fake, Settings::default());
  let meeting = MeetingStatus {
    began: Instant::now() - Duration::from_secs(65),
    dir,
    mic: "MacBook Pro Microphone".into(),
    system: "Zoom".into(),
    mic_paused: false,
    warnings: Vec::new(),
    live: None,
    hearing: false,
  };
  let status = Status { meeting: Some(meeting), ..Status::default() };
  h.app_mut().update(&Settings::default(), &status, 0);
  h.app_mut().show(Page::Meetings);
  h.frame();
  h.frame();
  let tree = h.a11y();
  assert!(tree.contains("1 · 1m ") && tree.contains("1 meeting · 1m "), "{tree}");
  assert!(!tree.contains("0s"), "{tree}");
  click(&mut h, Id::of("stop-recording"));
  assert_eq!(fake.log().requests, [Request::StopMeeting]);
}

/// A search over the meetings opens the one found at its line, in view.
#[test]
fn a_search_opens_a_meeting_at_the_line() {
  let home = Home::new("window-search", &["parakeet-v3"]);
  let mut long: Vec<(Option<u32>, u64, &str)> = Vec::new();
  for i in 0..40 {
    long.push((Some(i % 2), i as u64 * 10, "We go through the numbers once more"));
  }

  long.push((None, 420, "The rounding happens per line"));
  let older = home.meeting(90, &long);
  home.meeting(30, CALL);
  let fake = Fake::default();
  let mut h = home.harness(&fake, Settings::default());
  h.app_mut().show(Page::Meetings);
  h.frame();
  h.frame();
  assert!(h.rect(Id::of("meeting-search")).is_some(), "the search");
  click(&mut h, Id::of("meeting-search"));
  h.type_text("rounding happens");
  h.frame();
  h.frame();
  click(&mut h, Id::of(meetings::LIST).key(("row", meetings::key(&older))));
  h.frame();
  let r = h.rect(meetings::part_id(meetings::key(&older), long.len() - 1));
  let r = r.expect("the line laid out");
  assert!(r.y > 0.0 && r.y + r.h < h.size().h, "in view: {r:?}");
}

/// A search that finds a line deep in a two-hour meeting opens it there: built and in view.
#[test]
fn a_search_opens_a_long_meeting_at_the_line() {
  let home = Home::new("window-search-long", &["parakeet-v3"]);
  let mut lines = long_call(1600, 8);
  lines[1234].2 = "the invoice of Wolfgang goes out on Friday".into();
  let dir = home.meeting(90, &borrowed(&lines));
  let fake = Fake::default();
  let mut h = home.harness(&fake, Settings::default());
  h.app_mut().show(Page::Meetings);
  h.frame();
  click(&mut h, Id::of("meeting-search"));
  h.type_text("wolfgang");
  h.frame();
  click(&mut h, Id::of(meetings::LIST).key(("row", meetings::key(&dir))));
  for _ in 0..6 {
    h.frame();
  }

  let r = h.rect(meetings::part_id(meetings::key(&dir), 1234)).expect("the line laid out");
  let mid = r.y + r.h / 2.0;
  assert!(mid > h.size().h * 0.3 && mid < h.size().h * 0.8, "in the middle: {r:?}");
}

/// The voices of a meeting: each its whole name and how long it speaks, the one speaking longest
/// first; on two lines at most, the rest under "+N more", whose popover names them too.
#[test]
fn every_voice_shows_whole_or_under_more() {
  let home = Home::new("window-voices", &["parakeet-v3"]);
  let fake = Fake::default();
  for (voices, ago) in [(1, 30), (2, 40), (8, 50), (19, 60)] {
    let lines = long_call(120, voices);
    let dir = home.meeting(ago, &borrowed(&lines));
    if voices == 8 {
      for (v, name) in [(0, "Hans-Joachim Müller-Lüdenscheidt"), (1, "Екатерина Соколова")]
      {
        crate::meeting::name_voice(&dir, v, name).unwrap();
      }
    }

    let mut h = home.harness(&fake, Settings::default());
    h.app_mut().show(Page::Meetings);
    h.frame();
    click(&mut h, Id::of(meetings::LIST).key(("row", meetings::key(&dir))));
    let manifest = Manifest::load(&dir).unwrap();
    let parts = crate::meeting::parts(&dir, &manifest).unwrap();
    let (people, _) = crate::meeting_text::people(&manifest, &parts);
    let font = nimbo::Theme::system(Appearance::LIGHT).bold().size(12.0);
    let fits = |h: &mut Harness<Wavo>| {
      let strip = h.rect(Id::of(meetings::VOICES)).expect("the strip");
      let shown: Vec<_> = people.iter().filter_map(|p| h.rect(meetings::chip_id(p))).collect();
      for (p, r) in people.iter().zip(&shown) {
        assert!(r.w >= h.measure(&p.name, font), "{} whole: {r:?}", p.name);
        assert!(r.x + r.w <= strip.x + strip.w, "{} in the strip: {r:?} of {strip:?}", p.name);
      }

      let mut lines: Vec<f32> = shown.iter().map(|r| r.y).collect();
      lines.dedup();
      assert!(lines.len() <= 2, "{voices}: {lines:?}");
      assert!(strip.x + strip.w <= h.size().w, "{voices}: the strip in the window: {strip:?}");
      (shown, lines.len())
    };

    // A wider window packs the strip again, on as many lines or fewer, and back.
    let size = h.size();
    let (_, before) = fits(&mut h);
    h.resize(nimbo::Size::new(size.w + 400.0, size.h), 2.0);
    h.frame();
    h.frame();
    let (_, lines) = fits(&mut h);
    assert!(lines <= before, "{voices}: {lines} lines wide, {before} before");
    h.resize(size, 2.0);
    h.frame();
    h.frame();
    let (shown, _) = fits(&mut h);
    let more = Id::of(meetings::MORE_VOICES);
    assert_eq!(h.rect(more).is_some(), shown.len() < people.len(), "{voices} voices");
    if shown.len() == people.len() {
      continue;
    }

    click(&mut h, more);
    h.frame();
    let rest = &people[shown.len()..];
    for p in rest {
      assert!(h.rect(meetings::chip_id(p).key("more")).is_some(), "{} in the popover", p.name);
    }

    let them = rest.iter().find(|p| !p.voices.is_empty()).unwrap();
    click(&mut h, meetings::chip_id(them).key("more"));
    h.frame();
    assert!(h.rect(more.key("popover")).is_none(), "the list closed");
    assert!(h.rect(more.key("frame").key("popover")).is_some(), "naming {}", them.name);
    h.type_text("Lena");
    h.key(NamedKey::Enter, Modifiers::empty());
    h.frame();
    let names = Manifest::load(&dir).unwrap().names;
    assert_eq!(names.get(&them.voices[0]).map(String::as_str), Some("Lena"));
  }
}

/// A click on a turn's name names its voice, in every turn of it and the strip; a line's menu
/// copies it, or names its voice.
#[test]
fn a_turn_names_its_voice_and_a_line_copies() {
  let home = Home::new("window-turn", &["parakeet-v3"]);
  let dir = home.meeting(30, CALL);
  let key = meetings::key(&dir);
  let fake = Fake::default();
  let mut h = home.harness(&fake, Settings::default());
  h.app_mut().show(Page::Meetings);
  h.frame();
  h.frame();
  let who = Id::of(("who", key, 0usize));
  // Under the turn's first line.
  let card = meetings::part_id(key, 0).key("popover");
  click(&mut h, who);
  h.frame();
  assert!(h.rect(card).is_some(), "the popover");
  h.key(NamedKey::Escape, Modifiers::empty());
  h.frame();
  assert!(h.rect(card).is_none(), "Escape closes it");
  click(&mut h, who);
  h.frame();
  h.type_text("Anna");
  h.key(NamedKey::Enter, Modifiers::empty());
  h.frame();
  h.frame();
  let names = Manifest::load(&dir).unwrap().names;
  assert_eq!(names.values().collect::<Vec<_>>(), ["Anna"]);
  let tree = h.a11y();
  assert_eq!(tree.matches("\"Anna\"").count(), 4, "the strip and three turns:\n{tree}");

  let r = h.rect(meetings::part_id(key, 1)).expect("Me's line");
  h.right_click(r.x + 20.0, r.y + r.h / 2.0);
  h.frame();
  h.click_menu_item("Copy Text");
  h.frame();
  assert_eq!(h.clipboard().read().as_deref(), Some("Off how much"));

  let r = h.rect(meetings::part_id(key, 3)).expect("Them 2's line");
  h.right_click(r.x + 20.0, r.y + r.h / 2.0);
  h.frame();
  h.click_menu_item("Rename Them 2…");
  h.frame();
  assert!(h.rect(meetings::part_id(key, 3).key("popover")).is_some(), "naming from the line");
}

/// "Me" isn't named but steps through its lines, from the strip and from a turn, the time before
/// the name.
#[test]
fn me_steps_through_my_lines() {
  let home = Home::new("window-me-lines", &["parakeet-v3"]);
  let dir = home.meeting(30, CALL);
  let key = meetings::key(&dir);
  let fake = Fake::default();
  let mut h = home.harness(&fake, Settings::default());
  h.app_mut().show(Page::Meetings);
  h.frame();
  h.frame();
  let tree = h.a11y();
  assert!(tree.contains("\"0:12 ·\""), "the time first: {tree}");

  let chip = Id::of(("voice", "me"));
  click(&mut h, chip);
  h.frame();
  assert!(h.rect(chip.key("popover")).is_some(), "the popover");
  assert!(h.rect(Id::of(meetings::NAME)).is_none(), "no name to give");
  let tree = h.a11y();
  assert!(tree.contains("“Off how much”") && tree.contains("\"1 of 2\""), "{tree}");
  click(&mut h, Id::of(meetings::NEXT_LINE));
  h.frame();
  let tree = h.a11y();
  assert!(tree.contains("“Can we round once at the end”") && tree.contains("\"2 of 2\""), "{tree}");

  h.key(NamedKey::Escape, Modifiers::empty());
  h.frame();
  click(&mut h, meetings::who_id(key, 4));
  h.frame();
  assert!(h.rect(meetings::part_id(key, 4).key("popover")).is_some(), "under its turn's line");
  assert!(h.a11y().contains("\"2 of 2\""), "{}", h.a11y());
}

/// A long call where a third voice speaks twice deep in it, a fourth once: its folder and the
/// third's lines.
fn deep_voices(home: &Home) -> (PathBuf, [usize; 2]) {
  let mut lines = long_call(600, 2);
  let (first, second) = (400, 520);
  // Long enough to be someone, not a stray voice: 10 words, 3 s each; 23 words.
  let says = |what: &str| format!("The {what} thing the third voice says about the totals");
  lines[first] = (Some(2), lines[first].1, says("first"));
  lines[second] = (Some(2), lines[second].1, says("last"));
  let fourth = "and the fourth one says a little more than that, about the cents on the mixed \
    carts we round once at the end";
  // In a line of 60 words' time, so it ends before the next starts.
  lines[458] = (Some(3), lines[458].1, fourth.into());
  (home.meeting(30, &borrowed(&lines)), [first, second])
}

/// Line `part`'s middle is in the middle of the window: scrolled to it, centred.
fn centred(h: &Harness<Wavo>, key: u64, part: usize) -> bool {
  let r = h.rect(meetings::part_id(key, part)).expect("the line laid out");
  let mid = r.y + r.h / 2.0;
  mid > h.size().h * 0.3 && mid < h.size().h * 0.8
}

/// Whether the button named `name` is disabled.
fn disabled(h: &Harness<Wavo>, name: &str) -> bool {
  let tree = h.a11y();
  let line = tree.lines().find(|l| l.trim().starts_with(&format!("button \"{name}\"")));
  line.unwrap_or_else(|| panic!("no {name}: {tree}")).trim().ends_with("disabled")
}

/// A voice's chip opens its popover at its first line, scrolled to the middle, "1 of 2"; › goes
/// to the next, scrolled to too, the popover staying at the chip, disabled at the last. One who
/// says a single line has neither.
#[test]
fn a_voice_steps_through_its_lines_from_the_strip() {
  let home = Home::new("window-voice-lines", &["parakeet-v3"]);
  let (dir, [first, second]) = deep_voices(&home);
  let key = meetings::key(&dir);
  let fake = Fake::default();
  let mut h = home.harness(&fake, Settings::default());
  h.app_mut().show(Page::Meetings);
  h.frame();
  h.frame();
  let chip = Id::of(("voice", 2u32));
  click(&mut h, chip);
  for _ in 0..6 {
    h.frame();
  }

  assert!(h.rect(chip.key("popover")).is_some(), "the popover");
  assert!(centred(&h, key, first), "the first line in the middle");
  let tree = h.a11y();
  assert!(tree.contains("“The first thing the third voice says about the totals”"), "{tree}");
  assert!(tree.contains("\"1 of 2\""), "{tree}");
  assert!(disabled(&h, "Previous Line") && !disabled(&h, "Next Line"));

  click(&mut h, Id::of(meetings::NEXT_LINE));
  for _ in 0..6 {
    h.frame();
  }

  assert!(h.rect(chip.key("popover")).is_some(), "still at the chip");
  assert!(centred(&h, key, second), "the next line in the middle");
  let tree = h.a11y();
  assert!(tree.contains("“The last thing the third voice says about the totals”"), "{tree}");
  assert!(tree.contains("\"2 of 2\""), "{tree}");
  assert!(!disabled(&h, "Previous Line") && disabled(&h, "Next Line"));
  click(&mut h, Id::of(meetings::NEXT_LINE));
  assert!(h.a11y().contains("\"2 of 2\""), "no wrapping");

  h.key(NamedKey::Escape, Modifiers::empty());
  h.frame();
  let once = Id::of(("voice", 3u32));
  click(&mut h, once);
  h.frame();
  assert!(h.rect(once.key("popover")).is_some(), "the popover");
  let none = [meetings::PREVIOUS_LINE, meetings::NEXT_LINE].map(Id::of);
  assert!(none.iter().all(|&id| h.rect(id).is_none()), "no arrows for one line");
  assert!(!h.a11y().contains("1 of 1"), "{}", h.a11y());
}

/// From a turn's name the popover is under that turn's first line, the name and the line in
/// view; ‹ scrolls to the one before, far up, and the popover goes along under it.
#[test]
fn a_turns_popover_follows_its_lines() {
  let home = Home::new("window-voice-follow", &["parakeet-v3"]);
  let (dir, [first, second]) = deep_voices(&home);
  let key = meetings::key(&dir);
  let fake = Fake::default();
  let mut h = home.harness(&fake, Settings::default());
  h.app_mut().show(Page::Meetings);
  h.frame();
  h.frame();
  // Scrolled to the second line from the strip, there the name over it.
  click(&mut h, Id::of(("voice", 2u32)));
  click(&mut h, Id::of(meetings::NEXT_LINE));
  h.key(NamedKey::Escape, Modifiers::empty());
  h.frame();
  let (from, to) = (meetings::part_id(key, second), meetings::part_id(key, first));
  let scrolled = h.scroll(Id::of(("transcript", key))).unwrap().offset.y;
  click(&mut h, meetings::who_id(key, second));
  h.frame();
  let (line, card) = (h.rect(from).unwrap(), h.rect(from.key("popover")).expect("at the line"));
  assert!(card.y >= line.y + line.h, "under the line: {line:?} {card:?}");
  assert!(h.a11y().contains("\"2 of 2\""), "at its line: {}", h.a11y());
  assert_eq!(h.scroll(Id::of(("transcript", key))).unwrap().offset.y, scrolled, "not scrolled");

  click(&mut h, Id::of(meetings::PREVIOUS_LINE));
  for _ in 0..8 {
    h.frame();
  }

  assert!(centred(&h, key, first), "the line before in the middle");
  assert!(h.rect(from.key("popover")).is_none(), "gone from the line scrolled away");
  let (line, card) = (h.rect(to).expect("its line"), h.rect(to.key("popover")).expect("moved"));
  assert!(card.y >= line.y + line.h, "under it: {line:?} {card:?}");
  assert!(h.rect(meetings::who_id(key, first)).is_some(), "the name over it");
  assert!(h.a11y().contains("\"1 of 2\""), "{}", h.a11y());
}

/// A meeting waiting for a download shows its progress, or why it failed and Retry, which
/// downloads it again; the tray's item opens that meeting.
#[test]
fn a_waiting_meeting_shows_its_download() {
  let home = Home::new("window-waits", &["parakeet-v3"]);
  let waiting = home.meeting(90, &CALL[..2]);
  let manifest = Manifest { state: State::Stopped, ..Manifest::load(&waiting).unwrap() };
  manifest.save(&waiting).unwrap();
  home.meeting(30, CALL);
  let fake = Fake::default();
  let vad = engine::detector();
  fake.log().states.insert(vad.name, Download::Failed("the network is down".into()));
  let mut h = home.harness(&fake, Settings::default());
  let meetings = session::Meetings { waits_for: Some(vad), ..session::Meetings::default() };
  let status = Status { meetings, ..Status::default() };
  h.app_mut().update(&Settings::default(), &status, 0);
  h.app_mut().show(Page::Meetings);
  h.frame();
  assert!(h.rect(Id::of("meeting-retry-download")).is_none(), "the newest is shown");
  h.app_mut().show(Page::Settings(Tab::General));
  h.app_mut().show_waiting();
  h.frame();
  h.frame();
  assert_eq!(h.app().tab, None);
  let tree = h.a11y();
  assert!(tree.contains("Could not download: the network is down"), "{tree}");
  click(&mut h, Id::of("meeting-retry-download"));
  assert_eq!(fake.log().downloads, [vad.name]);
  h.frame();
  assert!(h.a11y().contains(" MB / "), "its progress");
}

/// The percent shows on the meeting the session transcribes, not on an older one that waits.
#[test]
fn the_percent_shows_on_the_meeting_transcribed() {
  let home = Home::new("window-transcribing", &["parakeet-v3"]);
  let older = home.meeting(90, &CALL[..2]);
  let newer = home.meeting(30, &CALL[..2]);
  for dir in [&older, &newer] {
    let manifest = Manifest { state: State::Stopped, ..Manifest::load(dir).unwrap() };
    manifest.save(dir).unwrap();
  }

  let fake = Fake::default();
  let mut h = home.harness(&fake, Settings::default());
  let transcribing = Some((newer.clone(), 42));
  let meetings = session::Meetings { transcribing, ..session::Meetings::default() };
  let status = Status { meetings, ..Status::default() };
  h.app_mut().update(&Settings::default(), &status, 0);
  h.app_mut().show(Page::Meetings);
  h.frame();
  let said = |h: &Harness<Wavo>| h.a11y().matches("static text \"Transcribing… 42%\"").count();
  click_with(&mut h, meeting_row(&older), Modifiers::empty(), false);
  assert_eq!(said(&h), 1, "the newer row's: {}", h.a11y());
  click_with(&mut h, meeting_row(&newer), Modifiers::empty(), false);
  assert_eq!(said(&h), 2, "its row's and its page's: {}", h.a11y());
}

/// A transcription's percent steps don't read the meetings again; its end does.
#[test]
fn a_percent_step_reads_no_meeting_again() {
  let home = Home::new("window-percent-step", &["parakeet-v3"]);
  let waiting = home.meeting(90, &CALL[..2]);
  let manifest = Manifest { state: State::Stopped, ..Manifest::load(&waiting).unwrap() };
  manifest.save(&waiting).unwrap();
  let done = home.meeting(30, CALL);
  let fake = Fake::default();
  let mut h = home.harness(&fake, Settings::default());
  h.app_mut().show(Page::Meetings);
  let step = |h: &mut Harness<Wavo>, transcribing| {
    let meetings = session::Meetings { transcribing, ..session::Meetings::default() };
    h.app_mut().update(&Settings::default(), &Status { meetings, ..Status::default() }, 0);
    h.frame();
  };
  step(&mut h, Some((waiting.clone(), 10)));
  let text = "**Anna** [00:00:04] Written behind the list's back\n";
  std::fs::write(done.join(crate::meeting::TRANSCRIPT), text).unwrap();
  step(&mut h, Some((waiting.clone(), 11)));
  assert!(!h.a11y().contains("Written behind"), "{}", h.a11y());
  step(&mut h, None);
  assert!(h.a11y().contains("Written behind"), "{}", h.a11y());
}

/// A two-hour meeting builds only the lines in view while it scrolls end to end, each frame in
/// a few milliseconds.
#[test]
fn a_long_meeting_scrolls_in_view_only() {
  let home = Home::new("window-long", &["parakeet-v3"]);
  let dir = home.meeting(150, &borrowed(&long_call(1600, 8)));
  let fake = Fake::default();
  let mut h = home.harness(&fake, Settings::default());
  h.app_mut().show(Page::Meetings);
  h.frame();
  h.frame();
  let area = Id::of(("transcript", meetings::key(&dir)));
  let r = h.rect(area).expect("the transcript");
  let pos = nimbo::Point::new(r.x + r.w / 2.0, r.y + r.h / 2.0);
  let (mut times, mut built) = (Vec::new(), 0);
  for _ in 0..400 {
    let (delta, mods) = (nimbo::Point::new(0.0, -480.0), Modifiers::empty());
    let (phase, momentum) = (nimbo::Phase::Changed, nimbo::Phase::None);
    h.event(Event::Scroll { pos, delta, precise: true, phase, momentum, mods });
    let at = Instant::now();
    h.frame();
    times.push(at.elapsed());
    built = built.max(h.built());
  }

  let sc = h.scroll(area).unwrap();
  assert!(sc.offset.y >= sc.max().y - 1.0, "at the end: {sc:?}");
  times.sort();
  let mean = times.iter().sum::<Duration>() / times.len() as u32;
  let (p95, max) = (times[times.len() * 95 / 100], times[times.len() - 1]);
  eprintln!(
    "1600 lines: {built} elements at most, a frame {mean:.2?} on average, {p95:.2?} p95, {max:.2?} at most"
  );
  assert!(built < 3000, "{built} elements");
  assert!(mean < Duration::from_millis(16), "{mean:?} a frame");
}

/// At first launch Permissions asks for what is missing: a click on Allow… asks the system, Open
/// Settings… once the system won't ask again; pasting too, on macOS, and System Audio once a
/// meeting asked for it.
#[test]
fn permissions_ask_for_what_is_missing() {
  let home = Home::new("window-permissions", &[]);
  let fake = Fake::default();
  let none = Access {
    accessibility: false,
    asked: false,
    input_method: None,
    needs_admin: false,
    microphone: Grant::NotDetermined,
    system_audio: Grant::NotDetermined,
    secure_input: false,
    clipboard_unread: false,
  };
  fake.log().access = Some(none);
  let mut h = home.harness(&fake, Settings::default());
  h.app_mut().show(Page::Settings(Tab::Permissions));
  h.frame();
  let label = |h: &Harness<Wavo>, label| h.a11y().contains(&format!("button \"{label}\""));
  assert!(label(&h, "Allow…"), "{}", h.a11y());
  click(&mut h, Id::of("allow-microphone"));
  let mut allowed = vec![Pane::Microphone];
  if cfg!(target_os = "macos") {
    click(&mut h, Id::of("allow-paste"));
    click(&mut h, Id::of("allow-system-audio"));
    allowed.extend([Pane::Accessibility, Pane::SystemAudio]);
  }

  assert_eq!(fake.log().allowed, allowed);
  click(&mut h, Id::of("permissions-download"));
  assert_eq!(fake.log().downloads.len(), 1, "the recommended model");

  // Said no to: the system's pane.
  fake.log().access =
    Some(Access { microphone: Grant::Denied, system_audio: Grant::Denied, ..none });
  h.app_mut().refresh();
  h.frame();
  assert!(label(&h, "Open Settings…"), "{}", h.a11y());
  assert_eq!(h.rect(Id::of("allow-system-audio")).is_some(), cfg!(target_os = "macos"));
  assert!(h.rect(Id::of("no-tray")).is_none());
  fake.log().no_tray = Some("no StatusNotifierItem host".into());
  h.frame();
  assert!(h.rect(Id::of("no-tray")).is_some(), "the desktop shows no tray icon");
}

/// Permissions' tab is marked while something needed there waits for a click, whatever tab is
/// open: not once all is allowed, for the optional, during the model's download, or for typing
/// with auto-paste off.
#[test]
fn the_permissions_tab_says_something_waits() {
  let home = Home::new("window-permissions-mark", &["parakeet-v3"]);
  let empty = Home::new("window-permissions-mark-empty", &[]);
  let mac = cfg!(target_os = "macos");
  let all = Access {
    accessibility: true,
    asked: false,
    input_method: Some(InputMethod::Ready),
    needs_admin: false,
    microphone: Grant::Granted,
    system_audio: Grant::Granted,
    secure_input: false,
    clipboard_unread: false,
  };
  let off = Access { input_method: Some(InputMethod::Disabled), ..all };
  let running = Download::Running { done: 1, total: 2, rate: None };
  let cases = [
    ("all allowed", &home, all, true, None, false),
    ("no microphone", &home, Access { microphone: Grant::Denied, ..all }, true, None, true),
    ("typing off", &home, off, true, None, mac),
    ("typing off, auto-paste off", &home, off, false, None, false),
    ("optional", &home, Access { system_audio: Grant::Denied, ..all }, true, None, false),
    ("no model", &empty, all, true, None, true),
    ("downloading", &empty, all, true, Some(("parakeet-v3", running.clone())), false),
    ("downloading another", &empty, all, true, Some(("gigaam-v3", running)), false),
  ];
  for (name, home, access, auto_paste, state, marked) in cases {
    let fake = Fake::default();
    fake.log().access = Some(access);
    fake.log().states.extend(state);
    let mut h = home.harness(&fake, Settings { auto_paste, ..Settings::default() });
    h.app_mut().show(Page::Settings(Tab::General));
    h.frame();
    assert_eq!(h.a11y().contains("Needs your attention"), marked, "{name}: {}", h.a11y());
  }
}

/// A file of its own as the model is the model step, done: nothing to download in its place.
#[test]
fn permissions_take_a_file_of_its_own_as_the_model() {
  let home = Home::new("window-permissions-file", &[]);
  let file = home.dir.path().join("my-model.gguf");
  std::fs::write(&file, crate::testing::tiny_gguf()).unwrap();
  let path = file.to_string_lossy().into_owned();
  let fake = Fake::default();
  let mut h = home.harness(&fake, Settings { model: Some(path.clone()), ..Settings::default() });
  h.app_mut().show(Page::Settings(Tab::Permissions));
  h.frame();
  assert!(h.rect(Id::of("permissions-download")).is_none(), "{}", h.a11y());
  assert!(h.a11y().contains("my-model"), "{}", h.a11y());
  click(&mut h, Id::of("permissions-change"));
  assert_eq!(h.app().tab, Some(Tab::Models));
  assert_eq!(fake.log().settings.model, Some(path));
}

/// wavo's model on disk but being prepared for the Neural Engine is no file of its own: the
/// model step says so.
#[test]
fn permissions_show_the_model_being_prepared() {
  let home = Home::new("window-permissions-preparing", &["parakeet-v3"]);
  let fake = Fake::default();
  fake.log().states.insert("parakeet-v3", Download::Preparing);
  let mut h =
    home.harness(&fake, Settings { model: Some("parakeet-v3".into()), ..Settings::default() });
  h.app_mut().show(Page::Settings(Tab::Permissions));
  h.frame();
  assert!(h.a11y().contains("Preparing for the Neural Engine…"), "{}", h.a11y());
}

/// A Mac account that isn't an administrator can't allow pasting: no button, and a single key,
/// which needs it, is no shortcut that works; Try it says so under the key.
#[test]
fn permissions_say_what_an_administrator_must_do() {
  let home = Home::new("window-permissions-admin", &["parakeet-v3"]);
  let fake = Fake::default();
  let access = fake.access();
  fake.log().access = Some(Access { accessibility: false, needs_admin: true, ..access });
  let mut h = home.harness(&fake, Settings { hotkey: "fn".into(), ..Settings::default() });
  h.app_mut().show(Page::Settings(Tab::Permissions));
  h.frame();
  if cfg!(target_os = "macos") {
    assert!(h.rect(Id::of("allow-paste")).is_none(), "nothing to click");
  }

  let note = h.text(Id::of("shortcut-note")).unwrap_or_default();
  assert!(note.starts_with("A single key needs Accessibility"), "{note}");
  h.app_mut().update(&Settings::default(), &Status::default(), 0);
  h.frame();
  assert!(h.rect(Id::of("shortcut-note")).is_none(), "⌥Space works");
}

/// Where Wavo's input method types (a Mac, the app's bundle), Permissions offers it, with
/// Accessibility below among the optional: Enable… asks the shell, and the row then says what to
/// click in System Settings. Its button stands out only while nothing delivers the text: never
/// for a person who allowed Accessibility. Accessibility is needed again for a single key as the
/// shortcut.
#[test]
fn permissions_offer_typing_before_accessibility() {
  if !cfg!(target_os = "macos") {
    return;
  }

  let home = Home::new("window-permissions-typing", &["parakeet-v3"]);
  let fake = Fake::default();
  let none = Access {
    accessibility: false,
    asked: false,
    input_method: Some(InputMethod::NotInstalled),
    needs_admin: false,
    microphone: Grant::Granted,
    system_audio: Grant::Granted,
    secure_input: false,
    clipboard_unread: false,
  };
  fake.log().access = Some(none);
  let mut h = home.harness(&fake, Settings::default());
  h.app_mut().show(Page::Settings(Tab::Permissions));
  h.frame();
  let a11y = h.a11y();
  assert!(a11y.contains("Type into other apps"), "{a11y}");
  let below = |h: &Harness<Wavo>| {
    h.rect(Id::of("allow-paste")).unwrap().y > h.rect(Id::of("try-it")).unwrap().y
  };
  assert!(
    below(&h)
      && a11y.contains(
        "Only for a single-key shortcut like fn, and as a fallback: ⌘V in apps where typing fails."
      ),
    "optional: {a11y}"
  );
  click(&mut h, Id::of("enable-typing"));
  assert_eq!(fake.log().typing, 1);
  assert!(fake.log().allowed.is_empty());
  fake.log().access = Some(Access { input_method: Some(InputMethod::Disabled), ..none });
  h.app_mut().refresh();
  h.frame();
  assert!(h.a11y().contains("Click Allow in System Settings"), "{}", h.a11y());
  assert!(!h.a11y().contains("No such window?"), "{}", h.a11y());

  // No Allow in a while: the wait ends by itself, saying what to do; the button asks again.
  h.wait(SHEET_WAIT + Duration::from_millis(100));
  assert!(h.a11y().contains("No such window? Click Enable… again."), "{}", h.a11y());
  click(&mut h, Id::of("enable-typing"));
  assert_eq!(fake.log().typing, 2);
  assert!(!h.a11y().contains("No such window?"), "{}", h.a11y());

  // Allowed: done; Accessibility stays optional.
  fake.log().access = Some(Access { input_method: Some(InputMethod::Ready), ..none });
  h.app_mut().refresh();
  h.frame();
  assert!(h.rect(Id::of("enable-typing")).is_none(), "{}", h.a11y());
  assert!(below(&h));

  // The insert shortcut's too.
  let insert_hotkey = Some("right_option".into());
  h.app_mut().update(&Settings { insert_hotkey, ..Settings::default() }, &Status::default(), 0);
  h.frame();
  assert!(h.a11y().contains("Needed for your shortcut, a single key."), "{}", h.a11y());

  // A single key needs Accessibility: the row and the shortcut's note say so.
  h.app_mut().update(
    &Settings { hotkey: "fn".into(), ..Settings::default() },
    &Status::default(),
    0,
  );
  h.frame();
  assert!(h.a11y().contains("Needed for your shortcut, a single key."), "{}", h.a11y());
  assert!(!below(&h), "needed now");
  let note = h.text(Id::of("shortcut-note")).unwrap_or_default();
  assert!(note.starts_with("A single key needs Accessibility, under Permissions"), "{note}");

  // Not an administrator: nothing to click for the single key; typing works without it.
  fake.log().access =
    Some(Access { needs_admin: true, input_method: Some(InputMethod::Ready), ..none });
  h.app_mut().refresh();
  h.frame();
  assert!(h.rect(Id::of("allow-paste")).is_none(), "{}", h.a11y());
  assert!(h.a11y().contains("Wavo types without it"), "{}", h.a11y());

  // Allowed before: it says so, whatever the shortcut.
  fake.log().access = Some(Access { accessibility: true, ..none });
  h.app_mut().update(&Settings::default(), &Status::default(), 0);
  h.app_mut().refresh();
  h.frame();
  assert!(h.a11y().contains("Accessibility"), "{}", h.a11y());
}

/// Allowed in System Settings, and a running Wavo may not see it: back in the window, its row
/// offers a restart beside its button; not before the person was sent there, nor once it shows.
#[test]
fn accessibility_unseen_offers_a_restart() {
  if !cfg!(target_os = "macos") {
    return;
  }

  let home = Home::new("window-permissions-restart", &["parakeet-v3"]);
  let fake = Fake::default();
  let mut access = Access {
    accessibility: false,
    asked: false,
    input_method: Some(InputMethod::Ready),
    needs_admin: false,
    microphone: Grant::Granted,
    system_audio: Grant::Granted,
    secure_input: false,
    clipboard_unread: false,
  };
  fake.log().access = Some(access);
  let mut h = home.harness(&fake, Settings { hotkey: "fn".into(), ..Settings::default() });
  h.app_mut().show(Page::Settings(Tab::Permissions));
  let restart = Id::of("restart");
  let back = |h: &mut Harness<Wavo>, access| {
    fake.log().access = Some(access);
    h.event(Event::Focus(false));
    h.event(Event::Focus(true));
    h.frame();
  };
  back(&mut h, access);
  assert!(h.rect(restart).is_none(), "never sent there: {}", h.a11y());

  access.asked = true;
  back(&mut h, access);
  assert!(h.a11y().contains("Already allowed it?"), "{}", h.a11y());
  assert!(h.rect(Id::of("allow-paste")).is_some(), "the way back there stays");
  click(&mut h, restart);
  assert_eq!(fake.log().restarts, 1);

  access.accessibility = true;
  back(&mut h, access);
  assert!(h.rect(restart).is_none(), "{}", h.a11y());
}

/// Permissions with the input method, at the window's narrowest: a first launch, Enable…
/// clicked, a person who allowed Accessibility before, a single key as the shortcut and an
/// account that isn't an administrator; with `WAVO_SHOTS` set (`make shots`), written there as
/// `window-typing-*.png`.
#[test]
fn every_typing_state_renders() {
  let home = Home::new("window-shots-typing", &[]);
  let dir = std::env::var_os("WAVO_SHOTS").map(PathBuf::from);
  let base = Access {
    accessibility: false,
    asked: false,
    input_method: Some(InputMethod::NotInstalled),
    needs_admin: false,
    microphone: Grant::NotDetermined,
    system_audio: Grant::NotDetermined,
    secure_input: false,
    clipboard_unread: false,
  };
  let ready = Some(InputMethod::Ready);
  let states = [
    ("first-run", base, "option+space", false),
    ("asked", Access { input_method: Some(InputMethod::Disabled), ..base }, "option+space", true),
    ("late", Access { input_method: Some(InputMethod::Disabled), ..base }, "option+space", true),
    (
      "had-accessibility",
      Access { accessibility: true, microphone: Grant::Granted, ..base },
      "option+space",
      false,
    ),
    ("lone-key", Access { input_method: ready, microphone: Grant::Granted, ..base }, "fn", false),
    (
      "unseen",
      Access { asked: true, input_method: ready, microphone: Grant::Granted, ..base },
      "fn",
      false,
    ),
    (
      "no-admin",
      Access { input_method: ready, needs_admin: true, microphone: Grant::Granted, ..base },
      "fn",
      false,
    ),
  ];
  for (look, appearance) in [("light", Appearance::LIGHT), ("dark", Appearance::DARK)] {
    for (name, access, hotkey, asked) in states {
      let fake = Fake::default();
      fake.log().access = Some(access);
      let running = Download::Running { done: 311_000_000, total: 740_363_168, rate: Some(4e6) };
      fake.log().states.insert("parakeet-ultra", running);
      let settings = Settings {
        model: Some("parakeet-ultra".into()),
        hotkey: hotkey.into(),
        ..Settings::default()
      };
      let mut h = home.harness(&fake, settings);
      h.resize(nimbo::Size::new(SIDE_MIN + DETAIL_MIN, HEIGHT), 2.0);
      h.event(Event::Appearance(appearance));
      h.app_mut().show(Page::Settings(Tab::Permissions));
      let now = Duration::ZERO;
      let sheet = if name == "late" { Sheet::Late } else { Sheet::Waits(now) };
      h.app_mut().sheet = if asked { sheet } else { Sheet::NotAsked };
      h.frame();
      h.leave();
      h.wait(Duration::from_millis(400));
      sized(&mut h);
      if cfg!(target_os = "macos") {
        let done = access.input_method == ready;
        assert!(done || h.rect(Id::of("enable-typing")).is_some(), "{name}: {}", h.a11y());
      }

      if let Some(dir) = &dir {
        std::fs::create_dir_all(dir).unwrap();
        h.shot(&dir.join(format!("window-typing-{name}-{look}.png"))).unwrap();
      }
    }
  }
}

/// The pages and their states; with `WAVO_SHOTS` set (`make shots`), written there as
/// `window-*.png`.
#[test]
fn every_page_renders() {
  let home = Home::new("window-shots", &["parakeet-v3", "gigaam-v3"]);
  home.dictations(&[
    ("Draft the onboarding email for the new accounts and send it to Lena.", 1500),
    (
      "Ship the simple renderer first and keep the fast one behind a flag until we measure it.",
      1410,
    ),
    ("Remind me to check the model download on the Linux box tonight.", 60),
    (
      "Отдельно хочу, чтобы импорт истории был своим действием: сначала архив, потом настройки.",
      30,
    ),
    ("Export: split totals per currency. Conversion goes to a follow-up.", 20),
    (
      "Can you move the review to Thursday? Marco is out tomorrow, and I’d rather we go through \
       the export numbers together.",
      2,
    ),
  ]);
  home.meeting(26 * 60, &CALL[..3]);
  home.meeting(45, CALL);
  let first_run = Home::new("window-shots-first", &[]);
  let dir = std::env::var_os("WAVO_SHOTS").map(PathBuf::from);
  let shot = |h: &mut Harness<Wavo>, name: &str| {
    h.leave();
    h.wait(Duration::from_millis(400));
    sized(h);
    assert!(h.rect(Id::of("split")).is_some(), "{name}");
    if let Some(dir) = &dir {
      std::fs::create_dir_all(dir).unwrap();
      h.shot(&dir.join(format!("window-{name}.png"))).unwrap();
    }
  };

  for (look, appearance) in [("light", Appearance::LIGHT), ("dark", Appearance::DARK)] {
    let fake = Fake::default();
    fake.log().update = Some(updater::State::UpToDate);
    let running = Download::Running { done: 311_000_000, total: 740_363_168, rate: Some(4e6) };
    fake.log().states.insert("parakeet-ultra", running);
    let settings = Settings { language: "en".into(), ..Settings::default() };
    let mut h = home.harness(&fake, settings);
    h.event(Event::Appearance(appearance));
    shot(&mut h, &format!("dictations-{look}"));
    h.app_mut().show(Page::Meetings);
    h.frame();
    shot(&mut h, &format!("meeting-{look}"));
    click(&mut h, Id::of(("voice", 1)));
    h.frame();
    shot(&mut h, &format!("voice-{look}"));
    h.key(NamedKey::Escape, Modifiers::empty());
    h.frame();
    for tab in [Tab::General, Tab::Models, Tab::Permissions, Tab::Advanced] {
      h.app_mut().show(Page::Settings(tab));
      h.frame();
      shot(&mut h, &format!("{}-{look}", format!("{tab:?}").to_lowercase()));
    }

    let fake = Fake::default();
    fake.log().access = Some(Access {
      accessibility: false,
      asked: false,
      input_method: None,
      needs_admin: false,
      microphone: Grant::Granted,
      system_audio: Grant::NotDetermined,
      secure_input: false,
      clipboard_unread: false,
    });
    let running = Download::Running { done: 311_000_000, total: 740_363_168, rate: Some(4e6) };
    fake.log().states.insert("parakeet-ultra", running);
    let settings = Settings { model: Some("parakeet-ultra".into()), ..Settings::default() };
    let mut h = first_run.harness(&fake, settings);
    h.event(Event::Appearance(appearance));
    h.app_mut().show(Page::Settings(Tab::Permissions));
    h.frame();
    shot(&mut h, &format!("first-run-{look}"));
    h.app_mut().show(Page::Meetings);
    h.frame();
    shot(&mut h, &format!("no-meetings-{look}"));

    // Not an administrator, the microphone said no to, a single key, no tray icon, no updater.
    let fake = Fake::default();
    fake.log().access = Some(Access {
      accessibility: false,
      asked: false,
      input_method: None,
      needs_admin: true,
      microphone: Grant::Denied,
      system_audio: Grant::Granted,
      secure_input: false,
      clipboard_unread: false,
    });
    fake.log().no_tray = Some("no StatusNotifierItem host".into());
    let settings = Settings { hotkey: "fn".into(), ..Settings::default() };
    let mut h = home.harness(&fake, settings);
    h.event(Event::Appearance(appearance));
    h.app_mut().show(Page::Settings(Tab::Permissions));
    h.frame();
    shot(&mut h, &format!("permissions-blocked-{look}"));
    h.app_mut().show(Page::Settings(Tab::General));
    h.frame();
    shot(&mut h, &format!("general-no-updates-{look}"));
    // An update to install: its plate, the gear's dot.
    let mut r = Release::test("1.2.0");
    r.notes = Some("https://github.com/vladkens/wavo-app/releases/tag/v1.2.0".into());
    fake.log().update = Some(updater::State::Available(r));
    h.redraw();
    h.frame();
    shot(&mut h, &format!("general-update-{look}"));

    // Calls asked about each time, two apps never.
    let fake = Fake::default();
    let ignored = vec!["/Applications/zoom.us.app".to_string(), "com.apple.avconferenced".into()];
    let settings = Settings { meetings_ignored_apps: ignored, ..Settings::default() };
    let mut h = home.harness(&fake, settings);
    h.event(Event::Appearance(appearance));
    h.app_mut().show(Page::Settings(Tab::General));
    h.frame();
    shot(&mut h, &format!("general-ignored-calls-{look}"));

    // The insert shortcut off; another one refused; the narrowest window.
    click(&mut h, Id::of("insert-on"));
    shot(&mut h, &format!("general-insert-off-{look}"));
    click(&mut h, Id::of("insert-on"));
    click(&mut h, Id::of("insert-hotkey"));
    let ctrl = if cfg!(target_os = "macos") { Modifiers::empty() } else { Modifiers::CONTROL };
    h.key(' ', Modifiers::ALT | ctrl);
    h.frame();
    shot(&mut h, &format!("general-insert-same-{look}"));
    h.resize(nimbo::Size::new(SIDE_MIN + DETAIL_MIN, 700.0), 2.0);
    h.frame();
    shot(&mut h, &format!("general-narrow-{look}"));
  }
}

/// A meeting's states: few voices and many (long names, 20 voices under "+N more" and its
/// popover), named, a turn's popover and a line's menu, a search's line, a narrow window, one
/// recording, one waiting for a download; with `WAVO_SHOTS` set (`make shots`), written there as
/// `window-meeting-*.png`.
#[test]
fn every_page_renders_meetings() {
  let home = Home::new("window-shots-meetings", &["parakeet-v3", "gigaam-v3", "whisper-turbo"]);
  let named = home.meeting(30, CALL);
  for (v, name) in [(0, "Anna"), (1, "Marco")] {
    crate::meeting::name_voice(&named, v, name).unwrap();
  }

  let me = home.meeting(40, &[(None, 3, "Notes for Monday the export splits totals per currency")]);
  // With a dictation and a pause of the microphone.
  let few = home.meeting(50, CALL);
  let mut manifest = Manifest::load(&few).unwrap();
  manifest.mic_paused = vec![[29_000, 33_000]];
  manifest.dictations = vec![crate::meeting::Dictation {
    from_ms: 44_000,
    to_ms: 48_000,
    at: manifest.started_at + 44_000,
    app: Some("Linear".into()),
    text: "Export: split totals per currency. Conversion goes to a follow-up.".into(),
  }];
  manifest.save(&few).unwrap();
  let mut lines = long_call(1600, 8);
  lines[1234].2 = "the invoice of Wolfgang goes out on Friday after the review".into();
  let many = home.meeting(150, &borrowed(&lines));
  let names = [
    (0, "Hans-Joachim Müller-Lüdenscheidt"),
    (1, "Екатерина Владимировна Соколова"),
    (2, "Lena"),
    (3, "Marco"),
    (5, "Jürgen"),
  ];
  for (v, name) in names {
    crate::meeting::name_voice(&many, v, name).unwrap();
  }

  let crowd = home.meeting(200, &borrowed(&long_call(400, 19)));
  let waiting = home.meeting(260, &CALL[..2]);
  let manifest = Manifest { state: State::Stopped, ..Manifest::load(&waiting).unwrap() };
  manifest.save(&waiting).unwrap();
  let dir = std::env::var_os("WAVO_SHOTS").map(PathBuf::from);
  let shot = |h: &mut Harness<Wavo>, name: &str| {
    h.wait(Duration::from_millis(400));
    sized(h);
    if let Some(dir) = &dir {
      std::fs::create_dir_all(dir).unwrap();
      h.shot(&dir.join(format!("window-meeting-{name}.png"))).unwrap();
    }
  };
  let open = |h: &mut Harness<Wavo>, dir: &Path| {
    h.app_mut().meetings.search.clear();
    h.frame();
    click(h, Id::of(meetings::LIST).key(("row", meetings::key(dir))));
    h.leave();
    h.frame();
  };

  for (look, appearance) in [("light", Appearance::LIGHT), ("dark", Appearance::DARK)] {
    let fake = Fake::default();
    let vad = engine::detector();
    let running = Download::Running { done: vad.size * 42 / 100, total: vad.size, rate: None };
    fake.log().states.insert(vad.name, running);
    let mut h = home.harness(&fake, Settings::default());
    h.event(Event::Appearance(appearance));
    h.app_mut().show(Page::Meetings);
    h.frame();
    for (dir, name) in [(&me, "one"), (&few, "few"), (&named, "named"), (&many, "many")] {
      open(&mut h, dir);
      shot(&mut h, &format!("{name}-{look}"));
    }

    // Halfway through, the mouse on a turn's name.
    let area = Id::of(("transcript", meetings::key(&many)));
    let r = h.rect(area).unwrap();
    let pos = nimbo::Point::new(r.x + r.w / 2.0, r.y + r.h / 2.0);
    for _ in 0..60 {
      let (delta, mods) = (nimbo::Point::new(0.0, -480.0), Modifiers::empty());
      let (phase, momentum) = (nimbo::Phase::Changed, nimbo::Phase::None);
      h.event(Event::Scroll { pos, delta, precise: true, phase, momentum, mods });
      h.frame();
    }

    // A name of "Them" over a turn in view: a button in the transcript.
    let strip = h.rect(Id::of(meetings::VOICES)).unwrap();
    let them = h.find_all(nimbo::a11y::Role::Button).into_iter().find(|e| {
      let under = h.rect(e.id).is_some_and(|r| r.x > strip.x && r.y > strip.y + strip.h + 40.0);
      under && e.name != "Me"
    });
    let them = them.expect("a turn of Them in view").id;
    let r = h.rect(them).unwrap();
    h.move_to(r.x + r.w / 2.0, r.y + r.h / 2.0);
    h.frame();
    shot(&mut h, &format!("many-scrolled-{look}"));
    click(&mut h, them);
    shot(&mut h, &format!("many-name-{look}"));
    h.key(NamedKey::Escape, Modifiers::empty());
    h.frame();

    // A line's menu.
    open(&mut h, &named);
    let r = h.rect(meetings::part_id(meetings::key(&named), 3)).unwrap();
    h.right_click(r.x + 40.0, r.y + r.h / 2.0);
    h.frame();
    shot(&mut h, &format!("line-menu-{look}"));
    h.key(NamedKey::Escape, Modifiers::empty());
    h.frame();

    // A voice's popover from the strip at its last line, the line marked, › disabled.
    click(&mut h, Id::of(("voice", 0u32)));
    click(&mut h, Id::of(meetings::NEXT_LINE));
    click(&mut h, Id::of(meetings::NEXT_LINE));
    h.leave();
    shot(&mut h, &format!("named-voice-{look}"));
    h.key(NamedKey::Escape, Modifiers::empty());
    h.frame();

    // Transcribe Again in the meeting's ⋯, and as several's pull-down.
    click(&mut h, Id::of("more"));
    shot(&mut h, &format!("again-menu-{look}"));
    h.key(NamedKey::Escape, Modifiers::empty());
    h.frame();
    click_with(&mut h, Id::of(meetings::LIST).key(("row", meetings::key(&few))), CMD, false);
    click(&mut h, Id::of(meetings::AGAIN_SEVERAL));
    shot(&mut h, &format!("several-again-{look}"));
    h.key(NamedKey::Escape, Modifiers::empty());
    h.frame();

    // The search's line deep in the long one.
    h.app_mut().meetings.search = "wolfgang".into();
    h.frame();
    click(&mut h, Id::of(meetings::LIST).key(("row", meetings::key(&many))));
    for _ in 0..6 {
      h.frame();
    }

    shot(&mut h, &format!("search-{look}"));
    open(&mut h, &crowd);
    shot(&mut h, &format!("crowd-{look}"));
    click(&mut h, Id::of(meetings::MORE_VOICES));
    shot(&mut h, &format!("crowd-more-{look}"));
    h.key(NamedKey::Escape, Modifiers::empty());
    h.frame();

    // The narrowest window.
    let size = h.size();
    h.resize(nimbo::Size::new(SIDE_MIN + DETAIL_MIN, size.h), 2.0);
    open(&mut h, &many);
    shot(&mut h, &format!("narrow-{look}"));
    h.resize(size, 2.0);

    let meetings = session::Meetings { waits_for: Some(vad), ..session::Meetings::default() };
    let status = Status { meetings, ..Status::default() };
    h.app_mut().update(&Settings::default(), &status, 0);
    h.app_mut().show_waiting();
    h.frame();
    shot(&mut h, &format!("waiting-{look}"));
    fake.log().states.insert(vad.name, Download::Failed("the network is down".into()));
    h.frame();
    h.redraw();
    shot(&mut h, &format!("waiting-failed-{look}"));
  }
}

/// The names a pseudo-locale leaves as they are: models, devices, the dictations and the
/// meetings' words, the projects, the app's and the keys'.
fn not_translated(dictations: &[(&str, i64)]) -> Vec<String> {
  let mut names: Vec<String> = hub::MODELS.iter().map(|m| m.name.to_owned()).collect();
  names.extend(hub::MODELS.iter().map(models::pretty));
  names.extend(["MacBook Pro Microphone", "USB Mic", "Slack", "GitHub", "Zoom"].map(Into::into));
  names.extend(wavo::hub::MODELS.iter().map(super::models::pretty));
  names.extend(dictations.iter().map(|d| d.0.to_owned()));
  names.extend(CALL.iter().map(|l| l.2.to_owned()));
  names.extend(crate::LANGUAGES.map(|l| l.1.to_owned()));
  names.push(crate::VERSION.to_owned());
  names.extend(
    ["Wavo", "Finder", "fn", "Space", "Ctrl", "Alt", "Shift", "Option", "ANE"].map(Into::into),
  );
  names
}

/// Every page in the pseudo-locale: each text the window shows is marked, but for
/// [not_translated]'s names.
#[test]
fn every_text_on_every_page_is_marked() {
  let home = Home::new("window-pseudo", &["parakeet-v3", "gigaam-v3"]);
  let dictations = [("Draft a reply to Anna.", 1500), ("Купить кофе.", 1)];
  home.dictations(&dictations);
  home.meeting(30, CALL);
  let fake = Fake::default();
  let mut allowed = not_translated(&dictations);
  allowed.push(nimbo::paths::display(home.hub.root()));
  let allowed: Vec<&str> = allowed.iter().map(String::as_str).collect();
  let mut found = Vec::new();
  let mut h = home.harness(&fake, Settings::default());
  h.set_locale(Locale::Tag("pseudo"), crate::LOCALES);
  h.frame();
  let pages = [
    Page::Meetings,
    Page::Settings(Tab::General),
    Page::Settings(Tab::Models),
    Page::Settings(Tab::Permissions),
    Page::Settings(Tab::Advanced),
  ];
  for text in crate::testing::unmarked(&h.a11y(), &allowed) {
    found.push(format!("dictations: {text:?}"));
  }

  for page in pages {
    h.app_mut().show(page);
    h.frame();
    h.frame();
    for text in crate::testing::unmarked(&h.a11y(), &allowed) {
      found.push(format!("{page:?}: {text:?}"));
    }
  }

  assert!(found.is_empty(), "not marked:\n{}", found.join("\n"));
}

// MARK: Lists

fn dictation_row(id: i64) -> Id {
  Id::of(dictations::LIST).key(("row", id as u64))
}

fn meeting_row(dir: &Path) -> Id {
  Id::of(meetings::LIST).key(("row", meetings::key(dir)))
}

/// Clicks `id` with `mods` held, or right-clicks it, and lets the frames after it settle.
fn click_with(h: &mut Harness<Wavo>, id: Id, mods: Modifiers, right: bool) {
  let r = h.rect(id).unwrap_or_else(|| panic!("{id:?} is not shown"));
  let (x, y) = (r.x + r.w / 2.0, r.y + r.h / 2.0);
  match right {
    true => h.modifiers(mods).right_click(x, y),
    false => h.modifiers(mods).click(x, y),
  };
  h.frame();
  h.frame();
}

/// The drawn menu's items.
fn menu_items(h: &Harness<Wavo>) -> Vec<String> {
  h.find_all(nimbo::a11y::Role::MenuItem).into_iter().map(|e| e.name).collect()
}

const SPOKEN: &[(&str, i64)] = &[
  ("Draft the onboarding email for the new accounts and send it to Lena.", 1500),
  ("Ship the simple renderer first and keep the fast one behind a flag until we measure it.", 1410),
  ("Remind me to check the model download on the Linux box tonight.", 60),
  ("Отдельно хочу, чтобы импорт истории был своим действием: сначала архив, потом настройки.", 30),
  ("Export: split totals per currency. Conversion goes to a follow-up.", 20),
  (
    "Can you move the review to Thursday? Marco is out tomorrow, and I’d rather we go through the \
     export numbers together.",
    2,
  ),
];

/// The dictation's bar says its length with its unit right after the number and its model as
/// Models names it; Copy copies, its icon a check for a moment.
#[test]
fn a_dictation_says_its_length_and_model_and_copies() {
  let home = Home::new("window-dictation", &["parakeet-v3"]);
  home.dictations(&[("Short one.", 3), ("Buy coffee.", 1)]);
  let fake = Fake::default();
  let mut h = home.harness(&fake, Settings::default());
  let tree = h.a11y();
  assert!(tree.contains("\"Parakeet v3 · 2.3s\""), "{tree}");
  // Each to the second, as a day adds them up: 2.3 s and 2.2 s.
  assert!(tree.contains("\"2 · 4s\""), "the day's count and length: {tree}");
  click(&mut h, Id::of("copy"));
  assert_eq!(h.clipboard().read().as_deref(), Some("Buy coffee."));
  assert!(h.find(nimbo::a11y::Role::Button, "Copied").is_some(), "{}", h.a11y());
  h.wait(Duration::from_millis(1600));
  assert!(h.find(nimbo::a11y::Role::Button, "Copied").is_none(), "the icon back");
}

/// A dictation's ⋯ and its row's right-click have its own items, the ⋯ not the bar's buttons
/// beside it; Copy Recording Path copies it.
#[test]
fn a_dictation_menu_holds_its_actions() {
  let home = Home::new("window-dictation-menu", &["parakeet-v3"]);
  let ids = home.dictations(&[("One.", 3), ("Two.", 1)]);
  let fake = Fake::default();
  let mut h = home.harness(&fake, Settings::default());
  let show = format!("Show in {}", nimbo::open::file_manager());
  // Transcribe Again's submenu: its items under its name.
  let bar = ["Copy Recording Path", show.as_str(), "Parakeet v3", "Delete…"];
  let items = [&["Copy Text", "Play the Recording"], &bar[..]].concat();
  click(&mut h, Id::of("more"));
  assert_eq!(menu_items(&h), bar);
  h.click_menu_item("Copy Recording Path");
  h.frame();
  let path = h.clipboard().read().unwrap();
  assert!(path.ends_with(".wav") && Path::new(&path).is_file(), "{path}");

  // A right-click outside the selection is that row's alone, the selection as it was.
  click_with(&mut h, dictation_row(ids[0]), Modifiers::empty(), true);
  assert_eq!(menu_items(&h), items);
  assert_eq!(h.app().dictations.selected.selected(), Some(&ids[1]));
  h.click_menu_item(&show);
  h.frame();
  // Its own recording, not the shown one's.
  let revealed = fake.log().revealed.clone();
  assert!(revealed.len() == 1 && revealed[0] != Path::new(&path), "{revealed:?} {path}");
  click_with(&mut h, dictation_row(ids[1]), Modifiers::empty(), true);
  h.click_menu_item("Delete…");
  h.frame();
  confirm(&mut h);
  assert_eq!(fake.log().requests, [Request::Delete(vec![ids[1]])]);
}

/// The selected row stays in the accent with the focus on the sidebar, its search typed in too;
/// it greys with the focus in the item's pane, or the window in the back.
#[test]
fn the_selection_keeps_the_accent_on_the_sidebar() {
  let home = Home::new("window-lit", &["parakeet-v3"]);
  let ids = home.dictations(&[("One thing.", 3), ("Two things.", 1)]);
  let fake = Fake::default();
  let mut h = home.harness(&fake, Settings::default());
  let fill = |h: &mut Harness<Wavo>| {
    h.leave();
    h.frame();
    let r = h.rect(dictation_row(ids[1])).expect("the row");
    h.render().pixel(r.x + 4.0, r.y + r.h / 2.0)
  };
  h.set_focus(Some(Id::of(dictations::LIST)));
  let lit = fill(&mut h);
  click(&mut h, Id::of(dictations::SEARCH));
  h.type_text("thing");
  h.wait(Duration::from_millis(300));
  assert!(h.a11y().contains("2 found"), "{}", h.a11y());
  assert_eq!(fill(&mut h), lit, "typing a search");

  click(&mut h, Id::of(("text", ids[1])));
  assert_ne!(fill(&mut h), lit, "the focus in the item's pane");
  h.set_focus(Some(Id::of(dictations::LIST)));
  assert_eq!(fill(&mut h), lit);
  h.event(Event::Focus(false));
  assert_ne!(fill(&mut h), lit, "the window in the back");
}

/// The meetings' and the models' searches say how many they found while they have text.
#[test]
fn every_search_says_how_many_it_found() {
  let home = Home::new("window-found", &["parakeet-v3"]);
  home.meeting(30, CALL);
  home.meeting(90, &CALL[..2]);
  let fake = Fake::default();
  let mut h = home.harness(&fake, Settings::default());
  h.app_mut().show(Page::Meetings);
  h.frame();
  assert!(!h.a11y().contains(" found\""), "{}", h.a11y());
  click(&mut h, Id::of(meetings::SEARCH));
  h.type_text("rounding");
  h.frame();
  assert!(h.a11y().contains("\"1 found\""), "{}", h.a11y());
  h.type_text(" nowhere");
  h.frame();
  assert!(h.a11y().contains("\"None found\""), "{}", h.a11y());

  h.app_mut().show(Page::Settings(Tab::Models));
  h.frame();
  click(&mut h, Id::of(models::SEARCH));
  h.type_text("parakeet");
  h.frame();
  let tree = h.a11y();
  let rows = tree.lines().filter(|l| l.trim_start().starts_with("row ")).count();
  assert!(rows > 0 && tree.contains(&format!("\"{rows} found\"")), "{tree}");
}

/// Shift-click and Cmd-click select several: the page says how many, Copy joins their texts the
/// oldest first, a right-click acts on all of them, Delete asks for all of them; Cmd-A selects
/// all, Shift-Up adds the one above.
#[test]
fn several_dictations_are_selected_and_acted_on() {
  let home = Home::new("window-several", &["parakeet-v3"]);
  let ids = home.dictations(&[("One.", 4), ("Two.", 3), ("Three.", 2), ("Four.", 1)]);
  let fake = Fake::default();
  let mut h = home.harness(&fake, Settings::default());
  click_with(&mut h, dictation_row(ids[1]), Modifiers::SHIFT, false);
  assert_eq!(h.app().dictations.selected.len(), 3, "Four to Two");
  assert!(h.a11y().contains("\"3 dictations\""), "{}", h.a11y());
  click(&mut h, Id::of("copy-several"));
  assert_eq!(h.clipboard().read().as_deref(), Some("Two.\n\nThree.\n\nFour."));
  click_with(&mut h, dictation_row(ids[2]), Modifiers::empty(), true);
  assert_eq!(menu_items(&h), ["Copy Text", "Parakeet v3", "Delete…"]);
  h.click_menu_item("Parakeet v3");
  h.frame();
  let newest_first = [ids[3], ids[2], ids[1]];
  let again = newest_first.map(|id| Request::Retranscribe(id, Some("parakeet-v3".into())));
  assert_eq!(fake.log().requests, again);
  fake.log().requests.clear();
  h.key(NamedKey::Backspace, Modifiers::empty());
  h.frame();
  confirm(&mut h);
  assert_eq!(fake.log().requests, [Request::Delete(newest_first.to_vec())]);

  click_with(&mut h, dictation_row(ids[0]), CMD, false);
  assert_eq!(h.app().dictations.selected.len(), 4, "Cmd-click adds");
  click_with(&mut h, dictation_row(ids[0]), Modifiers::empty(), false);
  h.key('a', CMD);
  h.frame();
  assert_eq!(h.app().dictations.selected.len(), 4, "Cmd-A");
  click_with(&mut h, dictation_row(ids[0]), Modifiers::empty(), false);
  h.key(NamedKey::ArrowUp, Modifiers::SHIFT);
  h.frame();
  assert_eq!(h.app().dictations.selected.len(), 2, "Shift-Up");
}

/// The list's keys: Cmd-C copies the selection, Space plays (here it can't: said at the right),
/// Return goes to the text; Cmd-, opens the settings.
#[test]
fn the_list_keys_copy_play_and_read() {
  let home = Home::new("window-keys", &["parakeet-v3"]);
  let ids = home.dictations(&[("One.", 3), ("Two.", 1)]);
  let fake = Fake::default();
  let mut h = home.harness(&fake, Settings::default());
  assert_eq!(h.focus_id(), Some(Id::of(dictations::LIST)));
  h.key('c', CMD);
  h.frame();
  assert_eq!(h.clipboard().read().as_deref(), Some("Two."));
  h.key(' ', Modifiers::empty());
  h.frame();
  assert!(h.a11y().contains("Could not play the recording: no speakers"), "{}", h.a11y());
  assert!(h.rect(Id::of("dictation-error")).is_some());
  h.key(NamedKey::Enter, Modifiers::empty());
  h.frame();
  assert_eq!(h.focus_id(), Some(Id::of(("text", ids[1]))));
  h.key(',', CMD);
  h.frame();
  assert_eq!(h.app().tab, Some(Tab::General));
}

/// Transcribe Again, in a dictation's ⋯ and its row's menu, is a submenu of the models on disk,
/// as Models lists them, a ✓ by the one that transcribed it; the one picked transcribes it, and
/// its page says so after. Several selected, their page's pull-down has the same, no ✓.
#[test]
fn transcribe_again_picks_its_model() {
  let home = Home::new("window-again", &["parakeet-v3", "gigaam-v3"]);
  let ids = home.dictations(&[("One.", 3), ("Two.", 1)]);
  let fake = Fake::default();
  let mut h = home.harness(&fake, Settings::default());
  let names = ["GigaAM v3", "Parakeet v3"];
  let order: Vec<String> = h.app().again_models().iter().map(|m| models::pretty(m)).collect();
  assert_eq!(order, names, "as Models lists them");
  click(&mut h, Id::of("more"));
  let items = menu_items(&h);
  assert_eq!(items[2..4], names, "{items:?}");
  let tree = h.a11y();
  let on =
    |name: &str| tree.lines().any(|l| l.contains(&format!("\"{name}\"")) && l.contains("selected"));
  assert!(on("Parakeet v3") && !on("GigaAM v3"), "the ✓ by the one it was: {tree}");
  h.click_menu_item("GigaAM v3");
  h.frame();
  assert_eq!(fake.log().requests, [Request::Retranscribe(ids[1], Some("gigaam-v3".into()))]);

  // The session transcribed it so: its page says by which.
  let file = hub::lookup("gigaam-v3").unwrap().file().trim_end_matches(".gguf").to_owned();
  let db = History::open(home.dir.path()).unwrap();
  db.db.update_text(ids[1], "Two.", Some(&file), None).unwrap();
  h.app_mut().update(&Settings::default(), &Status::default(), 1);
  h.frame();
  assert!(h.a11y().contains("\"GigaAM v3 · 1.8s\""), "{}", h.a11y());
  click_with(&mut h, dictation_row(ids[1]), Modifiers::empty(), true);
  let tree = h.a11y();
  let on =
    |name: &str| tree.lines().any(|l| l.contains(&format!("\"{name}\"")) && l.contains("selected"));
  assert!(on("GigaAM v3") && !on("Parakeet v3"), "its row's menu: {tree}");
  h.key(NamedKey::Escape, Modifiers::empty());
  h.frame();

  // Both selected: the page's pull-down, no ✓.
  fake.log().requests.clear();
  click_with(&mut h, dictation_row(ids[0]), Modifiers::SHIFT, false);
  click(&mut h, Id::of("retranscribe-several"));
  assert_eq!(menu_items(&h), names);
  assert!(
    !h.a11y().lines().any(|l| l.contains("menu item") && l.contains("selected")),
    "{}",
    h.a11y()
  );
  h.click_menu_item("Parakeet v3");
  h.frame();
  let again = [ids[1], ids[0]].map(|id| Request::Retranscribe(id, Some("parakeet-v3".into())));
  assert_eq!(fake.log().requests, again);
}

/// Play and Transcribe Again of a dictation without its recording say why they are off.
#[test]
fn a_dictation_without_its_recording_says_why_it_cant_play() {
  let home = Home::new("window-no-recording", &["parakeet-v3"]);
  let h = History::open(home.dir.path()).unwrap();
  let e =
    Entry { created_at: now_ms(), duration_ms: 2_000, text: "Kept.".into(), ..Entry::default() };
  let ids = h.db.insert(&[e]).unwrap();
  let fake = Fake::default();
  let mut h = home.harness(&fake, Settings::default());
  assert!(h.a11y().contains("desc \"Its recording isn’t kept\""), "{}", h.a11y());
  click_with(&mut h, dictation_row(ids[0]), Modifiers::empty(), true);
  assert!(menu_items(&h).iter().any(|i| i == "Play the Recording"), "{:?}", menu_items(&h));
  h.click_menu_item("Play the Recording");
  h.frame();
  assert!(!h.a11y().contains("no speakers"), "the menu's item is off: {}", h.a11y());
}

/// A drag that starts under the text, right of its lines, selects from its nearest character.
#[test]
fn a_drag_anywhere_in_the_page_selects_the_text() {
  let home = Home::new("window-select", &["parakeet-v3"]);
  let ids = home.dictations(&[("Pick the words from here to there.", 1)]);
  let fake = Fake::default();
  let mut h = home.harness(&fake, Settings::default());
  let text = Id::of(("text", ids[0]));
  let r = h.rect(text).unwrap();
  h.press(r.x + r.w + 40.0, r.y + r.h + 120.0);
  h.move_to(r.x + 2.0, r.y + r.h / 2.0);
  h.release(r.x + 2.0, r.y + r.h / 2.0);
  h.frame();
  let (a, b) = h.selection(text).expect("a selection");
  assert_eq!((a.min(b), a.max(b)), (0, "Pick the words from here to there.".len()));
}

/// Scrolls the list `id` down to its end.
fn scroll_to_end(h: &mut Harness<Wavo>, id: Id) {
  let r = h.rect(id).unwrap();
  let pos = nimbo::Point::new(r.x + r.w / 2.0, r.y + r.h / 3.0);
  let (delta, mods) = (nimbo::Point::new(0.0, -5_000.0), Modifiers::empty());
  let momentum = nimbo::Phase::None;
  for phase in [nimbo::Phase::Began, nimbo::Phase::Ended] {
    h.event(Event::Scroll { pos, delta, precise: true, phase, momentum, mods });
    h.frame();
  }

  h.frame();
}

/// The lists' foot: across the sidebar at its bottom, under the list, its text centred in the
/// sidebar; the last row scrolls whole above it. The totals are two lines however wide.
#[test]
fn the_foot_sits_under_the_list_its_text_centred() {
  let home = Home::new("window-foot-flat", &["parakeet-v3"]);
  let ids = home.dictations(SPOKEN);
  let dirs: Vec<PathBuf> = (0..8).map(|i| home.meeting(30 + i * 20, CALL)).collect();
  let fake = Fake::default();
  let mut h = home.harness(&fake, Settings::default());
  let size = h.size();
  h.resize(nimbo::Size::new(size.w, 360.0), 2.0);
  let lists = [
    (dictations::LIST, "dictations-more", dictation_row(ids[0])),
    (meetings::LIST, "meetings-more", meeting_row(&dirs[7])),
  ];
  for (i, (list, more, last)) in lists.into_iter().enumerate() {
    // The totals' size read: the foot's text as it stays.
    click(&mut h, segment(TOPICS, i));
    sized(&mut h);
    let side = h.rect(Id::of(TOPICS)).unwrap().w + 2.0 * INSET;
    let (rows, foot) = (h.rect(Id::of(list)).unwrap(), h.rect(dictations::foot_id(more)).unwrap());
    assert!((foot.y + foot.h - 360.0).abs() < 0.5, "{more}: at the bottom: {foot:?}");
    assert!(rows.y + rows.h <= foot.y, "{more}: under the list: {rows:?} {foot:?}");
    assert!(foot.x == 0.0 && (foot.w - side).abs() < 0.5, "{more}: across: {foot:?} {side}");
    let line = h.rect(Id::of((more, "line", 0))).unwrap();
    let mid = line.x + line.w / 2.0;
    assert!((mid - side / 2.0).abs() <= 1.0, "{more}: centred: {line:?} {side}");
    assert!(h.rect(last).is_none_or(|r| r.y + r.h > rows.y + rows.h), "{more}: rows below");
    scroll_to_end(&mut h, Id::of(list));
    let row = h.rect(last).unwrap();
    assert!(row.y + row.h <= foot.y, "{more}: the last row above it: {row:?} {foot:?}");
  }

  // A big history in the narrowest sidebar and the widest: two lines, as high, the second with
  // the date short where it doesn't fit whole; neither cut short.
  click(&mut h, segment(TOPICS, 0));
  // November 2, 2026, at noon UTC.
  let first = 1_793_620_800_000;
  h.app_mut().set_totals(18_323, (45 * 60 + 29) * 60_000, first, 5_300_000_000);
  let narrow = [(680.0, 0.0, "5.3 GB · since Nov 2, 2026")];
  for (w, side, under) in
    narrow.into_iter().chain([(1000.0, 400.0, "5.3 GB · since November 2, 2026")])
  {
    h.app_mut().side = side / w;
    h.resize(nimbo::Size::new(w, 360.0), 2.0);
    h.frame();
    h.frame();
    let foot = h.rect(dictations::foot_id("dictations-more")).unwrap();
    let more = h.rect(Id::of("dictations-more")).unwrap();
    let room = foot.w - 2.0 * (dictations::FOOT_X + more.w + dictations::FOOT_GAP);
    let lines: Vec<_> =
      (0..3).map_while(|i| h.rect(Id::of(("dictations-more", "line", i)))).collect();
    assert!(lines.len() == 2 && lines.iter().all(|r| r.w < room), "{w}: {room} {lines:?}");
    assert_eq!(foot.h, dictations::FOOT_H, "{w}: {foot:?}");
    let tree = h.a11y();
    let said = |s: &str| tree.contains(&format!("\"{s}\""));
    assert!(said("18,323 dictations · 45h 29m") && said(under), "{w}: {tree}");
  }
}

/// Under the list: how many, how long, their size and since when; its ⋯ has Export, Import and
/// Delete All, the panels in Downloads; an export's progress and end take the totals' place, the
/// archive shown in the file manager from there.
#[test]
fn the_list_foot_has_the_totals_and_the_lists_actions() {
  let home = Home::new("window-foot", &["parakeet-v3"]);
  home.dictations(&[("One.", 3), ("Two.", 1)]);
  let fake = Fake::default();
  let mut h = home.harness(&fake, Settings::default());
  sized(&mut h);
  let tree = h.a11y();
  assert!(tree.contains("\"2 dictations · 4s\""), "{tree}");
  assert!(tree.contains(" KB · since "), "{tree}");
  click(&mut h, Id::of("dictations-more"));
  let show = dictations::show_in();
  let items = ["Export All Dictations…", "Import Dictations…", &show, "Delete All Dictations…"];
  assert_eq!(menu_items(&h), items);
  h.click_menu_item("Export All Dictations…");
  h.frame();
  let panel = h.file_dialog(&[home.dir.path().join("out.zip")]).expect("the save panel");
  // Downloads, where there is one: a CI runner has none.
  assert_eq!(panel.get_dir(), nimbo::paths::downloads().as_deref());
  h.frame();
  assert_eq!(fake.log().exported, [home.dir.path().join("out.zip")]);

  fake.log().export = Some(Transfer::Running { done: 42, total: 100 });
  h.frame();
  assert!(h.a11y().contains("Exporting… 42%"), "{}", h.a11y());
  let archive = home.dir.path().join("out.zip");
  std::fs::write(&archive, [0; 2048]).unwrap();
  fake.log().export = Some(Transfer::Done((archive.clone(), 2048)));
  h.frame();
  assert!(h.a11y().contains("Exported 3 KB"), "{}", h.a11y());
  click(&mut h, Id::of(("dictations-more", "link")));
  assert_eq!(fake.log().revealed, std::slice::from_ref(&archive));
  h.wait(Duration::from_secs(13));
  assert!(h.a11y().contains("\"2 dictations · 4s\""), "the totals back: {}", h.a11y());

  // The recordings' folder in the file manager.
  click(&mut h, Id::of("dictations-more"));
  h.click_menu_item(&show);
  h.frame();
  let recordings = home.dir.path().join(crate::history::RECORDINGS_DIR);
  assert_eq!(fake.log().revealed, [archive, recordings]);

  click(&mut h, Id::of("dictations-more"));
  h.click_menu_item("Delete All Dictations…");
  h.frame();
  confirm(&mut h);
  assert_eq!(fake.log().requests, [Request::DeleteSaved]);
}

/// Export suggests its archive by the local time to the second, in ISO 8601's basic form.
#[test]
fn the_export_is_named_by_the_second() {
  let ms = 1_797_480_322_000;
  let t = local_time(ms).unwrap();
  let (date, time) = (
    format!("{:04}{:02}{:02}", t.year, t.month, t.day),
    format!("{:02}{:02}{:02}", t.hour, t.minute, ms / 1000 % 60),
  );
  assert_eq!(dictations::export_name(ms), format!("wavo-export-{date}T{time}.zip"));
  assert_eq!(dictations::export_name(ms).len(), "wavo-export-20261217T040257.zip".len());
}

/// A history kept until Wavo quits can't be exported or imported, and says why; Delete All
/// waits while a dictation runs, and says so under the list.
#[test]
fn the_list_foot_says_what_waits() {
  let home = Home::new("window-foot-memory", &["parakeet-v3"]);
  home.dictations(&[("One.", 3), ("Two.", 1)]);
  let fake = Fake::default();
  let settings =
    Settings { history_retention: crate::history::Retention::UntilQuit, ..Settings::default() };
  let mut h = home.harness(&fake, settings);
  click(&mut h, Id::of("dictations-more"));
  let off = "Not available while dictations are kept until Wavo quits";
  let show = dictations::show_in();
  let items = ["Export All Dictations…", "Import Dictations…", &show, "Delete 2 Saved Dictations…"];
  assert_eq!(menu_items(&h), items);
  assert!(h.a11y().contains(off), "{}", h.a11y());
  h.click_menu_item("Export All Dictations…");
  h.frame();
  assert!(h.file_dialog(&[]).is_none(), "off");
  h.key(NamedKey::Escape, Modifiers::empty());
  let status = Status {
    warnings: vec![crate::session::DELETE_WAITS.to_string()],
    in_memory: true,
    ..Status::default()
  };
  h.app_mut().update(&Settings::default(), &status, 1);
  h.frame();
  assert!(h.a11y().contains(crate::session::DELETE_WAITS.as_str()), "{}", h.a11y());
}

/// A meeting's ⋯ and its row's right-click: Copy Text, Open Transcript, its folder, Delete,
/// which asks; several selected are deleted at once.
#[test]
fn a_meeting_menu_opens_its_transcript_and_deletes_it() {
  let home = Home::new("window-meeting-menu", &["parakeet-v3"]);
  let older = home.meeting(90, &CALL[..2]);
  let newer = home.meeting(30, CALL);
  let fake = Fake::default();
  let mut h = home.harness(&fake, Settings::default());
  h.app_mut().show(Page::Meetings);
  h.frame();
  h.frame();
  let show = format!("Show in {}", nimbo::open::file_manager());
  // A drawn menu has Transcribe Again's models under its title.
  let bar = ["Open Transcript", show.as_str(), "Parakeet v3", "Delete…"];
  let items = [&["Copy Text"], &bar[..]].concat();
  click(&mut h, Id::of("more"));
  assert_eq!(menu_items(&h), bar);
  h.click_menu_item("Open Transcript");
  h.frame();
  assert_eq!(fake.log().opened, [newer.join(crate::meeting::TRANSCRIPT)]);
  click(&mut h, Id::of("copy"));
  let text = h.clipboard().read().unwrap();
  assert!(text.contains("Fine with me ship the split totals on Monday"), "{text}");

  // Outside the selection: that meeting's menu, the selection as it was.
  click_with(&mut h, meeting_row(&older), Modifiers::empty(), true);
  assert_eq!(menu_items(&h), items);
  h.click_menu_item("Delete…");
  h.frame();
  confirm(&mut h);
  assert_eq!(fake.log().requests, [Request::DeleteMeeting(older.clone())]);
  assert_eq!(h.app().meetings.selected.len(), 1);

  click_with(&mut h, meeting_row(&older), CMD, false);
  assert!(h.a11y().contains("\"2 meetings\""), "{}", h.a11y());
  h.key(NamedKey::Delete, Modifiers::empty());
  h.frame();
  confirm(&mut h);
  let both = [Request::DeleteMeeting(newer), Request::DeleteMeeting(older)];
  assert_eq!(fake.log().requests[1..], both);
}

/// A menu's Transcribe Again: its models, each with whether it is checked.
fn again_items(menu: &Menu<usize>) -> Vec<(String, bool)> {
  let again = menu.items().iter().find_map(|i| match i {
    nimbo::Item::Submenu { label, menu, .. } if label == "Transcribe Again" => Some(menu),
    _ => None,
  });
  let again = again.unwrap_or_else(|| panic!("no Transcribe Again in {menu:?}"));
  again.items().iter().map(|i| (i.label().to_owned(), i.is_on())).collect()
}

/// A meeting's ⋯ and its row's right-click have Transcribe Again: the models on disk as the
/// Models tab ranks them, the one it was transcribed by checked. A pick transcribes it again by
/// that one, which its subtitle then says. Several selected: none checked, in their menu and as a
/// pull-down on their page; those that can't be (recording) are left out.
#[test]
fn a_meeting_is_transcribed_again_by_a_chosen_model() {
  let home = Home::new("window-meeting-again", &["parakeet-v3", "gigaam-v3"]);
  let older = home.meeting(90, &CALL[..2]);
  let newer = home.meeting(30, CALL);
  let fake = Fake::default();
  let mut h = home.harness(&fake, Settings::default());
  h.set_native_menus(true);
  h.app_mut().show(Page::Meetings);
  h.frame();
  h.frame();
  let mut ranked = ["parakeet-v3", "gigaam-v3"].map(|m| hub::lookup(m).unwrap());
  ranked.sort_by_key(|m| super::models::rank("", None, m));
  let names = ranked.map(super::models::pretty);
  let checked = |on: &str| names.iter().map(|n| (n.clone(), n == on)).collect::<Vec<_>>();
  let none = names.iter().map(|n| (n.clone(), false)).collect::<Vec<_>>();

  click(&mut h, Id::of("more"));
  let (_, menu) = h.context_menu(None).expect("the ⋯ menu");
  assert_eq!(again_items(&menu), checked("Parakeet v3"));
  h.frame();
  click_with(&mut h, meeting_row(&newer), Modifiers::empty(), true);
  let (_, menu) = h.context_menu(Some("GigaAM v3")).expect("the row's menu");
  assert_eq!(again_items(&menu), checked("Parakeet v3"));
  h.frame();
  let req = Request::RetryMeeting(newer.clone(), Some("gigaam-v3".into()));
  assert_eq!(fake.log().requests, std::slice::from_ref(&req));

  // The session transcribed it again by that model.
  let mut manifest = Manifest::load(&newer).unwrap();
  manifest.model = Some("gigaam-v3".into());
  manifest.save(&newer).unwrap();
  h.app_mut().history_done(&req);
  h.frame();
  h.frame();
  assert!(h.a11y().contains("· GigaAM v3 · "), "the model before the length: {}", h.a11y());
  click(&mut h, Id::of("more"));
  let (_, menu) = h.context_menu(None).expect("the ⋯ menu");
  assert_eq!(again_items(&menu), checked("GigaAM v3"));
  h.frame();

  // Several: no check, in their menu and on their page.
  fake.log().requests.clear();
  click_with(&mut h, meeting_row(&older), CMD, false);
  click_with(&mut h, meeting_row(&older), Modifiers::empty(), true);
  let (_, menu) = h.context_menu(None).expect("the rows' menu");
  assert_eq!(again_items(&menu), none);
  h.frame();
  click(&mut h, Id::of(meetings::AGAIN_SEVERAL));
  let (_, menu) = h.context_menu(Some("Parakeet v3")).expect("the pull-down");
  let items: Vec<(String, bool)> =
    menu.items().iter().map(|i| (i.label().to_owned(), i.is_on())).collect();
  assert_eq!(items, none);
  h.frame();
  let again = |dir: &PathBuf| Request::RetryMeeting(dir.clone(), Some("parakeet-v3".into()));
  assert_eq!(fake.log().requests, [again(&newer), again(&older)]);
}

/// The session's meeting recording, its microphone paused or not.
fn recording(dir: &Path, mic_paused: bool) -> Status {
  let meeting = MeetingStatus {
    began: Instant::now(),
    dir: dir.to_owned(),
    mic: "MacBook Pro Microphone".into(),
    system: "Zoom".into(),
    mic_paused,
    warnings: Vec::new(),
    live: None,
    hearing: false,
  };
  Status { meeting: Some(meeting), ..Status::default() }
}

/// Record Meeting in the empty list and in its ⋯ starts one, which shows once it records; its
/// page pauses the microphone and stops it.
#[test]
fn a_meeting_starts_and_stops_in_the_window() {
  let home = Home::new("window-record", &["parakeet-v3"]);
  let fake = Fake::default();
  let mut h = home.harness(&fake, Settings::default());
  h.app_mut().show(Page::Meetings);
  h.frame();
  click(&mut h, Id::of("record-meeting"));
  assert_eq!(fake.log().requests, [Request::StartMeeting]);

  let live = home.meeting(0, &[]);
  let manifest = Manifest { state: State::Recording, started_at: now_ms(), ..Manifest::default() };
  manifest.save(&live).unwrap();
  h.app_mut().update(&Settings::default(), &recording(&live, false), 0);
  h.frame();
  h.frame();
  assert!(h.app().meetings.selected.contains(&meetings::key(&live)), "the new one shown");
  let tree = h.a11y();
  assert!(tree.contains("button \"Pause My Microphone\""), "{tree}");
  assert!(!tree.contains("static text \":\""), "the clock one text: {tree}");
  click(&mut h, Id::of("pause-mic"));
  h.app_mut().update(&Settings::default(), &recording(&live, true), 0);
  h.frame();
  assert!(h.a11y().contains("Resume My Microphone"), "{}", h.a11y());
  click(&mut h, Id::of("stop-recording"));
  assert_eq!(fake.log().requests[1..], [Request::PauseMic(true), Request::StopMeeting]);

  // The list's ⋯ starts the next one once this one is done.
  h.app_mut().update(&Settings::default(), &Status::default(), 0);
  h.frame();
  click(&mut h, Id::of("meetings-more"));
  h.click_menu_item("Record Meeting");
  h.frame();
  assert_eq!(fake.log().requests.last(), Some(&Request::StartMeeting));
}

/// Record Meeting under a search that hides the recording keeps the selection, then and after
/// the search.
#[test]
fn a_recording_a_search_hides_takes_no_selection() {
  let home = Home::new("window-record-hidden", &["parakeet-v3"]);
  let call = home.meeting(30, CALL);
  let fake = Fake::default();
  let mut h = home.harness(&fake, Settings::default());
  h.app_mut().show(Page::Meetings);
  h.frame();
  click(&mut h, Id::of(meetings::SEARCH));
  h.type_text("rounding");
  h.frame();
  click(&mut h, Id::of("meetings-more"));
  h.click_menu_item("Record Meeting");
  h.frame();
  assert_eq!(fake.log().requests, [Request::StartMeeting]);

  let live = home.meeting(0, &[]);
  let manifest = Manifest { state: State::Recording, started_at: now_ms(), ..Manifest::default() };
  manifest.save(&live).unwrap();
  let key = meetings::key(&call);
  for mic_paused in [false, true] {
    h.app_mut().update(&Settings::default(), &recording(&live, mic_paused), 0);
    h.frame();
    assert_eq!(h.app().meetings.selected.selected(), Some(&key));
    h.app_mut().meetings.search.clear();
    h.frame();
  }
}

/// What a meeting recording says so far, as the session has it: `lines` as [CALL]'s, "Them"
/// one voice.
fn live_parts(lines: &[(Option<u32>, u64, &str)]) -> std::sync::Arc<Vec<Part>> {
  let part = |&(voice, at, text): &(Option<u32>, u64, &str)| {
    let side = if voice.is_some() { Side::Them } else { Side::Me };
    let words = text.split(' ').count() as u64;
    let (start_ms, text) = (at * 1000, text.to_owned());
    let end_ms = start_ms + (words - 1) * 300 + 250;
    Part::Said { side, speaker: None, start_ms, end_ms, text, dictation: None }
  };
  std::sync::Arc::new(lines.iter().map(part).collect())
}

/// A meeting recording shows what is said as it is transcribed, by turn, "Them" one voice, under
/// its clock and buttons; until a line, what will come there; under them "Transcribing…" while
/// speech waits for its text, nothing moving as it comes and goes. Its end stays in view as lines
/// come, unless scrolled up, and again once scrolled back down.
#[test]
fn a_recording_shows_its_text_as_it_comes() {
  let home = Home::new("window-live", &["parakeet-v3"]);
  let live = home.meeting(0, &[]);
  let manifest = Manifest { state: State::Recording, started_at: now_ms(), ..Manifest::default() };
  manifest.save(&live).unwrap();
  let (key, fake) = (meetings::key(&live), Fake::default());
  let mut h = home.harness(&fake, Settings::default());
  h.app_mut().show(Page::Meetings);
  let hears = |h: &mut Harness<Wavo>, lines: &[(Option<u32>, u64, &str)], hearing: bool| {
    let mut status = recording(&live, false);
    let m = status.meeting.as_mut().unwrap();
    (m.live, m.hearing) = (Some(live_parts(lines)), hearing);
    h.app_mut().update(&Settings::default(), &status, 0);
    h.frame();
    h.frame();
  };
  let show = |h: &mut Harness<Wavo>, lines: &[(Option<u32>, u64, &str)]| hears(h, lines, false);
  show(&mut h, &[]);
  let (area, tree) = (Id::of((meetings::LIVE, key)), h.a11y());
  assert!(tree.contains("What is said appears here as it is transcribed."), "{tree}");
  assert!(!tree.contains("Transcribing…"), "{tree}");
  assert!(h.rect(area).is_none(), "no lines yet");
  let quiet = h.rect(Id::of("stop-recording")).unwrap();
  hears(&mut h, &[], true);
  assert!(h.a11y().contains("Transcribing…"), "{}", h.a11y());
  assert_eq!(h.rect(Id::of("stop-recording")), Some(quiet), "nothing moves");

  hears(&mut h, &CALL[..3], true);
  let (hearing, last) = (h.rect(Id::of("hearing")).unwrap(), h.rect(meetings::part_id(key, 2)));
  assert!(h.a11y().contains("Transcribing…"), "{}", h.a11y());
  assert!(hearing.y > last.unwrap().y, "under the lines: {hearing:?} {last:?}");
  let heard = h.rect(area);
  show(&mut h, &CALL[..3]);
  assert_eq!(h.rect(area), heard, "nothing moves");
  let tree = h.a11y();
  assert!(tree.contains("\"Me\"") && tree.contains("\"Them\""), "{tree}");
  assert!(tree.contains("Off how much") && tree.contains("rounding happens per line"), "{tree}");
  assert!(tree.contains("Voices on the other side are told apart once"), "{tree}");
  assert!(!tree.contains("What is said appears here"), "{tree}");
  // The lines right under the buttons, the area no higher than they are.
  let (stop, r) = (h.rect(Id::of("stop-recording")).unwrap(), h.rect(area).unwrap());
  let last = h.rect(meetings::part_id(key, 2)).unwrap();
  assert!(r.y > stop.y + stop.h && r.y - stop.y < 120.0, "{stop:?} {r:?}");
  assert!(r.y + r.h - (last.y + last.h) < 40.0, "as high as its lines: {r:?} {last:?}");

  // Lines past the page: the area to the line under it at the window's bottom, the buttons as
  // they were, the end in view as more come.
  let call = long_call(80, 2);
  show(&mut h, &borrowed(&call[..60]));
  let (r, size, under) = (h.rect(area).unwrap(), h.size(), h.rect(Id::of("hearing")).unwrap());
  assert!((r.y + r.h - under.y).abs() < 1.0, "to the line under it: {r:?} {under:?}");
  assert!(size.h - (under.y + under.h) < 20.0, "at the bottom: {under:?} {size:?}");
  assert_eq!(h.rect(Id::of("stop-recording")), Some(stop), "the buttons stay");
  let at_end = |h: &Harness<Wavo>| {
    let sc = h.scroll(area).unwrap();
    sc.max().y > 0.0 && sc.offset.y >= sc.max().y - 1.0
  };
  assert!(at_end(&h), "{:?}", h.scroll(area));
  show(&mut h, &borrowed(&call[..65]));
  assert!(at_end(&h), "{:?}", h.scroll(area));
  assert!(h.rect(meetings::part_id(key, 64)).is_some(), "the last line shown");

  let swipe = |h: &mut Harness<Wavo>, dy: f32| {
    let pos = nimbo::Point::new(r.x + r.w / 2.0, r.y + r.h / 2.0);
    let (delta, mods) = (nimbo::Point::new(0.0, dy), Modifiers::empty());
    let (phase, momentum) = (nimbo::Phase::Changed, nimbo::Phase::None);
    h.event(Event::Scroll { pos, delta, precise: true, phase, momentum, mods });
    h.frame();
  };
  swipe(&mut h, 300.0);
  let up = h.scroll(area).unwrap().offset.y;
  show(&mut h, &borrowed(&call[..70]));
  assert_eq!(h.scroll(area).unwrap().offset.y, up, "scrolled up, it stays");
  for _ in 0..10 {
    swipe(&mut h, -400.0);
  }

  show(&mut h, &borrowed(&call));
  assert!(at_end(&h), "back at the end: {:?}", h.scroll(area));
}

/// A failed meeting says why: the session's error, the one its manifest kept, or what to do.
#[test]
fn a_failed_meeting_says_why() {
  let home = Home::new("window-failed", &["parakeet-v3"]);
  let plain = home.meeting(30, &CALL[..2]);
  let kept = home.meeting(20, &CALL[..2]);
  for (dir, error) in [(&plain, None), (&kept, Some("the model is gone".to_owned()))] {
    let manifest = Manifest { state: State::Failed, error, ..Manifest::load(dir).unwrap() };
    manifest.save(dir).unwrap();
  }

  let fake = Fake::default();
  let mut h = home.harness(&fake, Settings::default());
  h.app_mut().show(Page::Meetings);
  h.frame();
  click_with(&mut h, meeting_row(&plain), Modifiers::empty(), false);
  let tree = h.a11y();
  assert!(tree.contains("The transcript failed. Try Again to transcribe it once more."), "{tree}");
  click_with(&mut h, meeting_row(&kept), Modifiers::empty(), false);
  assert!(h.a11y().contains("the model is gone"), "{}", h.a11y());
}

/// A meeting that can't be read says so, not the one shown before it.
#[test]
fn an_unreadable_meeting_shows_no_other_text() {
  let home = Home::new("window-unreadable", &["parakeet-v3"]);
  let broken = home.meeting(30, &CALL[3..5]);
  let read = home.meeting(20, &CALL[..2]);
  std::fs::write(broken.join(crate::meeting::TURNS), "{").unwrap();
  let fake = Fake::default();
  let mut h = home.harness(&fake, Settings::default());
  h.app_mut().show(Page::Meetings);
  h.frame();
  click_with(&mut h, meeting_row(&read), Modifiers::empty(), false);
  assert!(h.a11y().contains("Off how much"), "{}", h.a11y());
  click_with(&mut h, meeting_row(&broken), Modifiers::empty(), false);
  let tree = h.a11y();
  assert!(tree.contains("Could not read the meeting"), "{tree}");
  assert!(!tree.contains("Off how much"), "{tree}");
}

/// A name the meeting can't take keeps the popover open and says why.
#[cfg(unix)]
#[test]
fn a_failed_rename_says_why() {
  use std::os::unix::fs::PermissionsExt;

  let home = Home::new("window-rename", &["parakeet-v3"]);
  let dir = home.meeting(30, CALL);
  let key = meetings::key(&dir);
  let fake = Fake::default();
  let mut h = home.harness(&fake, Settings::default());
  h.app_mut().show(Page::Meetings);
  h.frame();
  h.frame();
  let who = Id::of(("who", key, 0usize));
  click(&mut h, who);
  h.type_text("Anna");
  let mode = |m| std::fs::set_permissions(&dir, std::fs::Permissions::from_mode(m)).unwrap();
  mode(0o555);
  h.key(NamedKey::Enter, Modifiers::empty());
  h.frame();
  h.frame();
  mode(0o755);
  assert!(h.rect(meetings::part_id(key, 0).key("popover")).is_some(), "still open");
  assert!(h.a11y().contains("Could not rename: "), "{}", h.a11y());
  h.key(NamedKey::Enter, Modifiers::empty());
  h.frame();
  h.frame();
  assert!(h.rect(meetings::part_id(key, 0).key("popover")).is_none(), "named once it can be");
  assert!(!h.a11y().contains("Could not rename: "), "{}", h.a11y());
}

/// A press anywhere on a meeting's line, past its words too, selects from the nearest character.
#[test]
fn a_meeting_line_selects_from_anywhere_on_it() {
  let home = Home::new("window-line-select", &["parakeet-v3"]);
  let dir = home.meeting(30, CALL);
  let fake = Fake::default();
  let mut h = home.harness(&fake, Settings::default());
  h.app_mut().show(Page::Meetings);
  h.frame();
  h.frame();
  let r = h.rect(meetings::part_id(meetings::key(&dir), 1)).expect("Me's line");
  let y = r.y + r.h / 2.0;
  h.press(r.x + r.w - 4.0, y);
  h.move_to(r.x + 1.0, y);
  h.release(r.x + 1.0, y);
  h.frame();
  h.key('c', CMD);
  h.frame();
  assert_eq!(h.clipboard().read().as_deref(), Some("Off how much"));
}

/// Cmd-F goes to the shown list's search; Escape leaves the settings for the list.
#[test]
fn cmd_f_searches_and_escape_leaves_the_settings() {
  let home = Home::new("window-find", &["parakeet-v3"]);
  home.dictations(&[("One.", 3)]);
  home.meeting(30, CALL);
  let fake = Fake::default();
  let mut h = home.harness(&fake, Settings::default());
  for (i, search) in [dictations::SEARCH, meetings::SEARCH].into_iter().enumerate() {
    click(&mut h, segment(TOPICS, i));
    h.set_focus(None);
    h.key('f', CMD);
    h.frame();
    h.frame();
    assert_eq!(h.focus_id(), Some(Id::of(search)));
  }

  for focus in [None, Some(Id::of(meetings::LIST))] {
    click(&mut h, Id::of(GEAR));
    assert!(h.app().tab.is_some());
    h.set_focus(focus);
    h.key(NamedKey::Escape, Modifiers::empty());
    h.frame();
    assert_eq!(h.app().tab, None, "focus on {focus:?}");
  }
}

/// The dictations' size under the list is the database's too, recordings or not.
#[test]
fn the_list_foot_counts_the_database() {
  let home = Home::new("window-foot-db", &["parakeet-v3"]);
  let history = History::open(home.dir.path()).unwrap();
  let entry =
    Entry { created_at: now_ms(), duration_ms: 2_000, text: "One.".into(), ..Entry::default() };
  history.db.insert(&[entry]).unwrap();
  drop(history);
  let fake = Fake::default();
  let mut h = home.harness(&fake, Settings::default());
  sized(&mut h);
  assert!(h.a11y().contains("\"1 dictation · 2s\""), "{}", h.a11y());
  assert!(h.a11y().contains(" KB · since "), "{}", h.a11y());
}

/// No dictations yet: the hotkey as the keyboard shows it.
#[test]
fn no_dictations_show_the_hotkey_as_keys() {
  let home = Home::new("window-no-dictations", &["parakeet-v3"]);
  let fake = Fake::default();
  let h = home.harness(&fake, Settings::default());
  let key = nimbo::Hotkey::parse(&Settings::default().hotkey).unwrap().label();
  let tree = h.a11y();
  assert!(tree.contains(&format!("Hold {key} anywhere")), "{key}: {tree}");
}

/// The lists' states: a dictation and its menus, several selected, the copy's check, an error at
/// the right, the list's menu, an export under the list; a meeting's menu, several, one failed
/// and one recording. With `WAVO_SHOTS` set (`make shots`), written there as `window-*.png`.
#[test]
fn every_state_renders_in_the_lists() {
  let home = Home::new("window-list-shots", &["parakeet-v3", "gigaam-v3", "whisper-turbo"]);
  let ids = home.dictations(SPOKEN);
  let older = home.meeting(26 * 60, &CALL[..3]);
  let done = home.meeting(45, CALL);
  let failed = home.meeting(20, &CALL[..2]);
  let manifest = Manifest { state: State::Failed, ..Manifest::load(&failed).unwrap() };
  manifest.save(&failed).unwrap();
  let live = home.meeting(0, &[]);
  let manifest =
    Manifest { state: State::Recording, started_at: now_ms() - 754_000, ..Manifest::default() };
  manifest.save(&live).unwrap();
  let meeting = MeetingStatus {
    began: Instant::now() - Duration::from_secs(754),
    dir: live.clone(),
    mic: "MacBook Pro Microphone".into(),
    system: "Zoom".into(),
    mic_paused: false,
    warnings: Vec::new(),
    live: None,
    hearing: false,
  };
  let recording = Status { meeting: Some(meeting), ..Status::default() };
  let dir = std::env::var_os("WAVO_SHOTS").map(PathBuf::from);
  let shot = |h: &mut Harness<Wavo>, name: &str| {
    h.leave();
    h.wait(Duration::from_millis(300));
    sized(h);
    if let Some(dir) = &dir {
      std::fs::create_dir_all(dir).unwrap();
      h.shot(&dir.join(format!("window-{name}.png"))).unwrap();
    }
  };
  let escape = |h: &mut Harness<Wavo>| {
    h.key(NamedKey::Escape, Modifiers::empty());
    h.frame();
  };

  for (look, appearance) in [("light", Appearance::LIGHT), ("dark", Appearance::DARK)] {
    let fake = Fake::default();
    let mut h = home.harness(&fake, Settings { language: "en".into(), ..Settings::default() });
    h.event(Event::Appearance(appearance));
    click(&mut h, Id::of("copy"));
    h.leave();
    shot(&mut h, &format!("dictation-copied-{look}"));
    h.wait(Duration::from_millis(1500));
    click(&mut h, Id::of("more"));
    shot(&mut h, &format!("dictation-menu-{look}"));
    escape(&mut h);
    click_with(&mut h, dictation_row(ids[2]), Modifiers::empty(), true);
    shot(&mut h, &format!("dictation-row-menu-{look}"));
    escape(&mut h);
    h.key(' ', Modifiers::empty());
    h.leave();
    shot(&mut h, &format!("dictation-error-{look}"));
    h.key(NamedKey::Enter, Modifiers::empty());
    h.key(NamedKey::Tab, Modifiers::empty());
    shot(&mut h, &format!("dictation-tab-{look}"));
    h.set_focus(Some(Id::of(dictations::LIST)));
    click_with(&mut h, dictation_row(ids[4]), Modifiers::empty(), false);
    click_with(&mut h, dictation_row(ids[2]), Modifiers::SHIFT, false);
    click_with(&mut h, dictation_row(ids[0]), CMD, false);
    h.leave();
    shot(&mut h, &format!("dictations-several-{look}"));
    click_with(&mut h, dictation_row(ids[3]), Modifiers::empty(), true);
    shot(&mut h, &format!("dictations-several-menu-{look}"));
    escape(&mut h);
    click(&mut h, Id::of("retranscribe-several"));
    shot(&mut h, &format!("dictations-several-again-{look}"));
    escape(&mut h);
    click(&mut h, Id::of("dictations-more"));
    shot(&mut h, &format!("dictations-list-menu-{look}"));
    escape(&mut h);
    fake.log().export = Some(Transfer::Running { done: 1_900_000_000, total: 4_900_000_000 });
    h.frame();
    shot(&mut h, &format!("dictations-exporting-{look}"));
    let archive = home.dir.path().join("wavo-export-20261217T011522.zip");
    std::fs::write(&archive, [0; 4096]).unwrap();
    fake.log().export = Some(Transfer::Done((archive, 4_912_000_000)));
    h.frame();
    shot(&mut h, &format!("dictations-exported-{look}"));
    // A search being typed: the selection in the accent all the same, how many in the field;
    // its matches marked in the rows, from a little before one past a row's start, and in the
    // page.
    click_with(&mut h, dictation_row(ids[5]), Modifiers::empty(), false);
    click(&mut h, Id::of(dictations::SEARCH));
    h.type_text("export");
    shot(&mut h, &format!("dictations-search-{look}"));
    h.app_mut().dictations.search.clear();
    h.set_focus(Some(Id::of(dictations::LIST)));
    h.frame();

    h.app_mut().show(Page::Meetings);
    h.frame();
    h.frame();
    click_with(&mut h, meeting_row(&done), Modifiers::empty(), false);
    click(&mut h, Id::of("more"));
    shot(&mut h, &format!("meeting-menu-{look}"));
    escape(&mut h);
    click_with(&mut h, meeting_row(&older), CMD, false);
    h.leave();
    shot(&mut h, &format!("meetings-several-{look}"));
    click_with(&mut h, meeting_row(&failed), Modifiers::empty(), true);
    shot(&mut h, &format!("meeting-row-menu-{look}"));
    escape(&mut h);
    click_with(&mut h, meeting_row(&failed), Modifiers::empty(), false);
    h.leave();
    shot(&mut h, &format!("meeting-failed-{look}"));
    h.app_mut().update(&Settings::default(), &recording, 0);
    h.frame();
    click_with(&mut h, meeting_row(&live), Modifiers::empty(), false);
    h.leave();
    shot(&mut h, &format!("meeting-recording-{look}"));
    let mut said = recording.clone();
    said.meeting.as_mut().unwrap().live = Some(live_parts(CALL));
    h.app_mut().update(&Settings::default(), &said, 0);
    h.frame();
    shot(&mut h, &format!("meeting-recording-live-{look}"));
    said.meeting.as_mut().unwrap().hearing = true;
    h.app_mut().update(&Settings::default(), &said, 0);
    h.frame();
    shot(&mut h, &format!("meeting-recording-hearing-{look}"));
    let m = said.meeting.as_mut().unwrap();
    m.live = Some(live_parts(&[]));
    h.app_mut().update(&Settings::default(), &said, 0);
    h.frame();
    shot(&mut h, &format!("meeting-recording-hearing-first-{look}"));
    // A search's matches past a row's first line: where they are said, marked as in the page.
    click_with(&mut h, meeting_row(&done), Modifiers::empty(), false);
    click(&mut h, Id::of(meetings::SEARCH));
    h.type_text("rounding");
    shot(&mut h, &format!("meetings-search-{look}"));

    let fake = Fake::default();
    let in_memory = crate::history::Retention::UntilQuit;
    let mut h =
      home.harness(&fake, Settings { history_retention: in_memory, ..Settings::default() });
    h.event(Event::Appearance(appearance));
    click(&mut h, Id::of("dictations-more"));
    shot(&mut h, &format!("dictations-in-memory-menu-{look}"));
    escape(&mut h);

    // Tab to the gear: ringed round the gear.
    for _ in 0..20 {
      if h.focus_id() == Some(Id::of(GEAR)) {
        break;
      }

      h.key(NamedKey::Tab, Modifiers::empty());
      h.frame();
    }

    assert_eq!(h.focus_id(), Some(Id::of(GEAR)));
    shot(&mut h, &format!("gear-focus-{look}"));
  }
}

// MARK: Many

/// How long the list takes, as the person feels it: a scroll step's frame (the slowest of 60
/// down the list), a search from the typing's pause to its rows, Cmd-A's frame.
fn feel(h: &mut Harness<Wavo>, query: &str) -> (Duration, Duration, Duration) {
  let r = h.rect(Id::of(dictations::LIST)).unwrap();
  let pos = nimbo::Point::new(r.x + r.w / 2.0, r.y + r.h / 2.0);
  let mut step = Duration::ZERO;
  for i in 0..60 {
    let phase = if i == 0 { nimbo::Phase::Began } else { nimbo::Phase::Changed };
    let delta = nimbo::Point::new(0.0, -400.0);
    let mods = Modifiers::empty();
    let scroll =
      Event::Scroll { pos, delta, precise: true, phase, momentum: nimbo::Phase::None, mods };
    let t = Instant::now();
    h.event(scroll);
    h.frame();
    step = step.max(t.elapsed());
  }

  assert!(h.scroll(Id::of(dictations::LIST)).unwrap().offset.y > 10_000.0, "scrolled");
  click(h, Id::of("dictation-search"));
  h.type_text(query);
  h.frame();
  h.advance(Duration::from_millis(200));
  let t = Instant::now();
  h.frame();
  let search = t.elapsed();
  h.key(NamedKey::Escape, Modifiers::empty());
  h.frame();
  h.set_focus(Some(Id::of(dictations::LIST)));
  let t = Instant::now();
  h.key('a', CMD);
  h.frame();
  (step, search, t.elapsed())
}

/// Twenty thousand dictations over two years: the window builds only the rows in view, and opens,
/// scrolls, searches and selects all at once (printed: within a frame or two each on a laptop;
/// asserted only far past that, as a loaded runner can be slow).
#[test]
fn twenty_thousand_dictations_stay_fast() {
  let home = Home::new("window-many", &["parakeet-v3"]);
  let words = ["export", "totals", "review", "the", "currency", "renderer", "Thursday", "flag"];
  let now = now_ms();
  let entries: Vec<Entry> = (0..20_000i64)
    .map(|i| {
      let text = (0..12).map(|k| words[((i * 7 + k * 3) % 8) as usize]).collect::<Vec<_>>();
      Entry {
        created_at: now - (20_000 - i) * 3_000_000,
        duration_ms: 1_000 + (i % 90) * 400,
        text: format!("{} {i}.", text.join(" ")),
        model: Some("parakeet-tdt-0.6b-v3-Q8_0".to_owned()),
        pasted: true,
        ..Entry::default()
      }
    })
    .collect();
  History::open(home.dir.path()).unwrap().db.insert(&entries).unwrap();
  let fake = Fake::default();
  let t = Instant::now();
  let mut h = home.harness(&fake, Settings::default());
  let open = t.elapsed();
  assert!(h.a11y().contains("\"20,000 dictations · "), "{}", h.a11y());
  let rows = |h: &Harness<Wavo>| h.a11y().lines().filter(|l| l.starts_with("  row ")).count();
  assert!((10..100).contains(&rows(&h)), "only the rows in view are built: {}", rows(&h));
  let (step, search, all) = feel(&mut h, "currency flag");
  println!(
    "20,000 dictations: open {open:?}, scroll step {step:?}, search {search:?}, Cmd-A {all:?}"
  );
  assert!(h.a11y().contains("\"20,000 dictations\""), "Cmd-A: {}", h.a11y());
  assert!((10..100).contains(&rows(&h)), "only the rows in view, all selected: {}", rows(&h));
  let limit = |d: Duration, s| d < Duration::from_secs(s);
  assert!(limit(open, 20) && limit(step, 2) && limit(search, 5) && limit(all, 2));
}

/// The person's own history, read from a copy (`WAVO_OWN_HISTORY`, the folder with its
/// `history.db`; the recordings stay where they are): how it feels, and its shots in
/// `WAVO_SHOTS` as `window-own-*.png`. `cargo test -- --ignored own_history`.
#[test]
#[ignore = "reads the person's history: WAVO_OWN_HISTORY"]
fn own_history_stays_fast() {
  let Some(own) = std::env::var_os("WAVO_OWN_HISTORY").map(PathBuf::from) else { return };
  let home = Home::new("window-own", &["parakeet-v3"]);
  for file in ["history.db", "history.db-wal", "history.db-shm"] {
    if own.join(file).is_file() {
      std::fs::copy(own.join(file), home.dir.path().join(file)).unwrap();
    }
  }

  let dir = std::env::var_os("WAVO_SHOTS").map(PathBuf::from);
  let shot = |h: &mut Harness<Wavo>, name: &str| {
    h.leave();
    h.wait(Duration::from_millis(300));
    sized(h);
    if let Some(dir) = &dir {
      std::fs::create_dir_all(dir).unwrap();
      h.shot(&dir.join(format!("window-own-{name}.png"))).unwrap();
    }
  };
  let fake = Fake::default();
  let t = Instant::now();
  let mut h = home.harness(&fake, Settings::default());
  let open = t.elapsed();
  shot(&mut h, "list");
  let (step, search, all) = feel(&mut h, "the");
  println!("own history: open {open:?}, scroll step {step:?}, search {search:?}, Cmd-A {all:?}");
  shot(&mut h, "all");
  h.event(Event::Appearance(Appearance::DARK));
  click(&mut h, Id::of("dictation-search"));
  h.type_text("архив");
  h.wait(Duration::from_millis(300));
  h.set_focus(Some(Id::of(dictations::LIST)));
  h.frame();
  shot(&mut h, "search-dark");
}

/// Settings › Models in each state, light and dark; with `WAVO_SHOTS` set (`make shots`), written
/// there as `window-models-*.png`.
#[test]
fn models_every_state_renders() {
  let dir = std::env::var_os("WAVO_SHOTS").map(PathBuf::from);
  let shot = |h: &mut Harness<Wavo>, name: &str| {
    h.leave();
    h.wait(Duration::from_millis(400));
    sized(h);
    assert!(h.rect(Id::of("split")).is_some(), "{name}");
    if let Some(dir) = &dir {
      std::fs::create_dir_all(dir).unwrap();
      h.shot(&dir.join(format!("window-models-{name}.png"))).unwrap();
    }
  };
  let none = Home::new("window-models-none", &[]);
  let three = Home::new("window-models-three", &["parakeet-v3", "gigaam-v3", "whisper-tiny"]);
  let large = Home::new("window-models-large", &["whisper-large-v3"]);
  let two = Home::new("window-models-two", &["whisper-large-v3", "whisper-turbo"]);
  let running = Download::Running { done: 311_000_000, total: 740_363_168, rate: Some(4.2e6) };
  for (look, appearance) in [("light", Appearance::LIGHT), ("dark", Appearance::DARK)] {
    let open = |home: &Home, fake: &Fake, settings: Settings| {
      let mut h = home.harness(fake, settings);
      h.event(Event::Appearance(appearance));
      h.app_mut().show(Page::Settings(Tab::Models));
      h.frame();
      h.frame();
      h
    };
    let english = Settings { language: "en".into(), ..Settings::default() };
    let mut h = open(&none, &Fake::default(), english.clone());
    shot(&mut h, &format!("none-{look}"));

    let settings = Settings { model: Some("parakeet-v3".into()), ..Settings::default() };
    let mut h = open(&three, &Fake::default(), settings.clone());
    shot(&mut h, &format!("in-use-{look}"));

    let russian = Settings { language: "ru".into(), ..settings.clone() };
    let mut h = open(&three, &Fake::default(), russian.clone());
    shot(&mut h, &format!("language-{look}"));
    let select = |h: &mut Harness<Wavo>| {
      click_model(h, "gigaam-v3", Modifiers::empty());
      click_model(h, "parakeet-v3", nimbo::CMD);
      click_model(h, "parakeet-ultra", nimbo::CMD);
    };
    select(&mut h);
    shot(&mut h, &format!("selected-{look}"));
    h.set_focus(Some(Id::of(models::LIST)));
    h.key(NamedKey::Delete, Modifiers::empty());
    h.frame();
    h.frame();
    shot(&mut h, &format!("delete-{look}"));

    let mut h = open(&three, &Fake::default(), russian.clone());
    select(&mut h);
    let r = h.rect(model_row("parakeet-ultra")).unwrap();
    h.right_click(r.x + 40.0, r.y + r.h / 2.0);
    h.frame();
    h.frame();
    shot(&mut h, &format!("selected-menu-{look}"));

    let mut h = open(&three, &Fake::default(), russian.clone());
    select(&mut h);
    click(&mut h, Id::of(models::SEARCH));
    h.type_text("parakeet");
    shot(&mut h, &format!("search-{look}"));

    let mut h = open(&three, &Fake::default(), russian.clone());
    click(&mut h, Id::of(("more", "parakeet-v3")));
    h.frame();
    shot(&mut h, &format!("menu-{look}"));

    // Every icon: in use, on disk, downloading, not downloaded; then in the narrowest window.
    let fake = Fake::default();
    fake.log().states.insert("parakeet-ultra", running.clone());
    let model = Some("whisper-large-v3".into());
    let mut h = open(&two, &fake, Settings { model, language: "en".into(), ..settings.clone() });
    shot(&mut h, &format!("icons-{look}"));
    let size = h.size();
    h.resize(nimbo::Size::new(SIDE_MIN + DETAIL_MIN, size.h), 2.0);
    h.frame();
    shot(&mut h, &format!("narrow-{look}"));

    // The triangle of a model without punctuation, its tip under the resting pointer.
    let mut h = open(&three, &Fake::default(), russian.clone());
    h.app_mut().models.search = "gigaam".into();
    h.frame();
    h.frame();
    sized(&mut h);
    let r = h.rect(model_row("gigaam-v3-rnnt").key("plain")).expect("the triangle");
    h.move_to(r.x + r.w / 2.0, r.y + r.h / 2.0);
    h.wait(Duration::from_millis(600));
    h.frame();
    if let Some(dir) = &dir {
      h.shot(&dir.join(format!("window-models-plain-tip-{look}.png"))).unwrap();
    }

    let fake = Fake::default();
    fake.log().states.insert("parakeet-ultra", running.clone());
    fake.log().states.insert("whisper-turbo", Download::Preparing);
    let error = "the connection was reset by the server after 3 tries; check the network".into();
    fake.log().states.insert("parakeet-v2", Download::Failed(error));
    let mut h = open(&large, &fake, Settings { model: Some("parakeet-ultra".into()), ..english });
    shot(&mut h, &format!("downloading-{look}"));

    let mut h = open(&three, &Fake::default(), russian);
    h.app_mut().models.lang = Some("el");
    h.frame();
    h.frame();
    shot(&mut h, &format!("folds-{look}"));

    let mut h = open(&three, &Fake::default(), settings.clone());
    h.app_mut().models.search = "nothing like it".into();
    h.frame();
    shot(&mut h, &format!("no-match-{look}"));

    // Add Model: what to paste, the check, the files found, one downloading, a file Wavo can't
    // run, a link that doesn't check; then in the narrowest window.
    let fake = Fake::default();
    let mut h = open(&three, &fake, settings.clone());
    click(&mut h, Id::of(models::ADD));
    shot(&mut h, &format!("add-{look}"));
    h.type_text(DEV_LINK);
    h.key(NamedKey::Enter, Modifiers::empty());
    shot(&mut h, &format!("add-checking-{look}"));
    let Check::Found(link, mut files) = dev_found() else { unreachable!() };
    files.iter_mut().for_each(|c| c.size = 255_076_352);
    fake.log().check = Some(Check::Found(link.clone(), files));
    shot(&mut h, &format!("add-found-{look}"));
    click(&mut h, Id::of(("found", DEV_FILES[1])).key("act"));
    let got = Download::Running { done: 98_000_000, total: 255_076_352, rate: Some(6.1e6) };
    fake.log().states.insert(dev_model(DEV_FILES[1]).name, got);
    shot(&mut h, &format!("add-downloading-{look}"));
    fake.log().check = Some(Check::Found(link.clone(), vec![aligner()]));
    shot(&mut h, &format!("add-unsupported-{look}"));
    let private = "someone/private-model: no such model repository, or a private or gated one: \
                   set HF_TOKEN to a token of an account with access (the Hub: Invalid username \
                   or password.)";
    let why = format!("Could not check the link: {private}");
    fake.log().check = Some(Check::Failed(link, why));
    shot(&mut h, &format!("add-error-{look}"));
    let size = h.size();
    h.resize(nimbo::Size::new(SIDE_MIN + DETAIL_MIN, size.h), 2.0);
    h.frame();
    shot(&mut h, &format!("add-narrow-{look}"));

    // A custom model in use, first in the list, its menu open.
    let custom = Home::new("window-models-custom", &["parakeet-v3", "gigaam-v3"]);
    let m = custom.custom(DEV_FILES[1]);
    let used = Settings { model: Some(m.name.into()), ..settings };
    let mut h = open(&custom, &Fake::default(), used);
    shot(&mut h, &format!("custom-{look}"));
    click(&mut h, Id::of(("more", m.name)));
    h.frame();
    shot(&mut h, &format!("custom-menu-{look}"));

    let keyboard = Settings { language: crate::settings::KEYBOARD.into(), ..Settings::default() };
    let mut h = open(&three, &Fake::default(), keyboard);
    h.app_mut().layouts = vec![("ru".into(), "Russian – PC".into()), ("en".into(), "ABC".into())];
    h.app_mut().show(Page::Settings(Tab::General));
    h.frame();
    h.frame();
    shot(&mut h, &format!("keyboard-{look}"));
    click(&mut h, Id::of("keyboard-ru"));
    h.frame();
    shot(&mut h, &format!("keyboard-menu-{look}"));
  }
}

/// Check for Updates opens a popover at the link with the check and its answer.
#[test]
fn check_for_updates_is_a_popover() {
  use updater::State as U;
  let home = Home::new("window-updates-pop", &["parakeet-v3"]);
  let fake = Fake::default();
  fake.log().update = Some(U::Idle);
  let mut h = home.harness(&fake, Settings::default());
  h.app_mut().show(Page::Settings(Tab::General));
  h.frame();
  click(&mut h, Id::of("updates"));
  assert_eq!(fake.log().checks, 1);
  let dir = std::env::var_os("WAVO_SHOTS").map(PathBuf::from);
  let r = || Release::test("0.5.2");
  for (name, state) in [
    ("checking", U::Checking),
    ("current", U::UpToDate),
    ("found", U::Available(r())),
    ("failed", U::Failed(None, "The server could not be reached.".into())),
    ("downloading", U::Downloading(r(), 40)),
    ("restarting", U::Restarting(r())),
  ] {
    fake.log().update = Some(state);
    h.move_to(10.0, 10.0);
    h.frame();
    h.leave();
    h.wait(Duration::from_millis(300));
    assert!(h.rect(Id::of("updates-slot").key("popover")).is_some(), "{name}");
    if let Some(dir) = &dir {
      std::fs::create_dir_all(dir).unwrap();
      h.shot(&dir.join(format!("window-updates-{name}.png"))).unwrap();
    }
  }
  h.key(NamedKey::Escape, Modifiers::empty());
  for (name, state) in [
    ("link-found", U::Available(r())),
    ("link-downloading", U::Downloading(r(), 60)),
    ("link-failed", U::Failed(Some(r()), "no disk".into())),
  ] {
    fake.log().update = Some(state);
    h.redraw();
    h.frame();
    h.leave();
    h.wait(Duration::from_millis(300));
    if let Some(dir) = &dir {
      h.shot(&dir.join(format!("window-updates-{name}.png"))).unwrap();
    }
  }
}
