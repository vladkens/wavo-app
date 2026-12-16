// Copyright (c) vladkens | MIT License | https://github.com/vladkens/wavo-app

use std::cell::{RefCell, RefMut};
use std::collections::HashMap;
use std::path::{Path, PathBuf};
use std::rc::Rc;
use std::time::{Duration, Instant};

use nimbo::harness::mac_titlebar;
use nimbo::{Appearance, Event, Harness, Locale, Menu, Modifiers, NamedKey};

use super::*;
use crate::audio::Transport;
use crate::engine::{Turn, Word};
use crate::history::{Entry, local_time, now_ms};
use crate::meeting::{Manifest, State};
use crate::session::MeetingStatus;
use crate::testing::TempDir;

#[derive(Default)]
struct Log {
  settings: Settings,
  /// All allowed unless set.
  access: Option<Access>,
  allowed: Vec<Pane>,
  states: HashMap<&'static str, Download>,
  downloads: Vec<&'static str>,
  cancelled: Vec<String>,
  deleted: Vec<&'static str>,
  requests: Vec<Request>,
  autostarts: Vec<bool>,
  update: Option<updater::State>,
  checks: usize,
  urls: Vec<String>,
  revealed: Vec<PathBuf>,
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

  /// It runs 42% through until the test says otherwise.
  fn download(&self, m: &'static ModelInfo) {
    let mut log = self.log();
    log.downloads.push(m.name);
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

  fn export_state(&self) -> Option<Export> {
    None
  }

  fn import_state(&self) -> Option<Import> {
    None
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

  fn has_neural_engine(&self) -> bool {
    true
  }

  fn open_url(&self, url: &str) {
    self.log().urls.push(url.to_owned());
  }

  fn reveal(&self, dir: &Path) {
    self.log().revealed.push(dir.to_owned());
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

/// Clicks `id` and lets the frames after it settle.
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

fn model_row(name: &str) -> Id {
  let m = hub::lookup(name).unwrap();
  Id::of(("model", m.name))
}

#[test]
fn the_gear_puts_the_settings_in_place_of_the_item() {
  let home = Home::new("window-gear", &["parakeet-v3"]);
  let fake = Fake::default();
  let mut h = home.harness(&fake, Settings::default());
  assert_eq!((h.app().topic, h.app().tab), (Topic::Dictations, None));
  click(&mut h, Id::of(GEAR));
  assert_eq!(h.app().tab, Some(Tab::General));
  for (i, tab) in [(1, Tab::Models), (2, Tab::Setup), (0, Tab::General)] {
    click(&mut h, segment(TABS, i));
    assert_eq!(h.app().tab, Some(tab));
  }

  // A topic closes the settings.
  click(&mut h, segment(TOPICS, 1));
  assert_eq!((h.app().topic, h.app().tab), (Topic::Meetings, None));
  click(&mut h, Id::of(GEAR));
  click(&mut h, Id::of(GEAR));
  assert_eq!(h.app().tab, None, "the gear again");
}

/// General has the seven settings, by name, in their order.
#[test]
fn general_has_seven_settings() {
  let home = Home::new("window-general", &["parakeet-v3"]);
  let fake = Fake::default();
  let mut h = home.harness(&fake, Settings::default());
  h.app_mut().show(Page::Settings(Tab::General));
  h.frame();
  let tree = h.a11y();
  let mut names = vec!["Microphone", "Language", "Model", "Dictation shortcut"];
  if cfg!(target_os = "macos") {
    names.push("Record calls automatically");
  }

  names.extend(["Open at login", "Keep dictations"]);
  let at: Vec<usize> =
    names.iter().map(|n| tree.find(&format!("\"{n}\"")).unwrap_or(usize::MAX)).collect();
  assert!(at.iter().all(|&i| i != usize::MAX), "{names:?} in\n{tree}");
  assert!(at.windows(2).all(|w| w[0] < w[1]), "in order: {at:?}");

  click(&mut h, Id::of("login"));
  assert_eq!(fake.log().autostarts, [true]);
  if cfg!(target_os = "macos") {
    click(&mut h, Id::of("record-calls"));
    assert!(fake.log().settings.meetings_record_calls);
  }
}

/// The models listed top to bottom, folds as `›`.
fn listed(h: &Harness<Wavo>) -> Vec<&'static str> {
  let mut rows: Vec<(f32, &str)> =
    (engine::models()).filter_map(|m| Some((h.rect(model_row(m.name))?.y, m.name))).collect();
  for f in 0..3u8 {
    rows.extend(h.rect(Id::of(("fold", f))).map(|r| (r.y, "›")));
  }

  rows.sort_by(|a, b| a.0.total_cmp(&b.0));
  rows.into_iter().map(|r| r.1).collect()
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
  hub::MODELS.iter().filter(|m| sel.contains(models::model_key(m))).map(|m| m.name).collect()
}

/// Settings › Models on `lang` (`""` for all languages).
fn models_tab(h: &mut Harness<Wavo>, lang: &'static str) {
  h.app_mut().show(Page::Settings(Tab::Models));
  h.app_mut().models.lang = Some(lang);
  h.frame();
  h.frame();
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

/// ⋯ and a right-click open the same menu: Use, Show in Finder, Model Page, Delete…; Delete is
/// off for the model in use, with why.
#[test]
fn a_models_menu_uses_shows_and_deletes_it() {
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
  assert_eq!(items[0], ("Use".to_owned(), false), "{items:?}");
  assert_eq!(items[1].0, finder);
  assert_eq!(items[2].0, "Model Page");
  assert!(items.contains(&("In use: choose another model first".to_owned(), false)), "{items:?}");
  assert_eq!(items.last().unwrap(), &("Delete…".to_owned(), false));
  h.frame();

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
  let home = Home::new("window-download", &["parakeet-v3"]);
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

/// Stop Recording in the window stops the meeting.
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
  };
  let status = Status { meeting: Some(meeting), ..Status::default() };
  h.app_mut().update(&Settings::default(), &status, 0);
  h.app_mut().show(Page::Meetings);
  h.frame();
  h.frame();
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
  let r = h.rect(Id::of(("part", long.len() - 1))).expect("the line laid out");
  assert!(r.y > 0.0 && r.y + r.h < h.size().h, "in view: {r:?}");
}

/// At first launch Setup asks for what is missing: a click on Allow… asks the system.
#[test]
fn setup_asks_for_what_is_missing() {
  let home = Home::new("window-setup", &[]);
  let fake = Fake::default();
  fake.log().access = Some(Access {
    accessibility: false,
    needs_admin: false,
    microphone: Grant::NotDetermined,
    system_audio: Grant::NotDetermined,
    secure_input: false,
    clipboard_unread: false,
  });
  let mut h = home.harness(&fake, Settings::default());
  h.app_mut().show(Page::Settings(Tab::Setup));
  h.frame();
  click(&mut h, Id::of("allow-microphone"));
  assert_eq!(fake.log().allowed, [Pane::Microphone]);
  click(&mut h, Id::of("setup-download"));
  assert_eq!(fake.log().downloads.len(), 1, "the recommended model");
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
    for tab in [Tab::General, Tab::Models, Tab::Setup] {
      h.app_mut().show(Page::Settings(tab));
      h.frame();
      shot(&mut h, &format!("{}-{look}", format!("{tab:?}").to_lowercase()));
    }

    let fake = Fake::default();
    fake.log().access = Some(Access {
      accessibility: false,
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
    h.app_mut().show(Page::Settings(Tab::Setup));
    h.frame();
    shot(&mut h, &format!("first-run-{look}"));
    h.app_mut().show(Page::Meetings);
    h.frame();
    shot(&mut h, &format!("no-meetings-{look}"));
  }
}

/// The names a pseudo-locale leaves as they are: models, devices, the dictations and the
/// meetings' words, the projects, the app's and the keys'.
fn not_translated(dictations: &[(&str, i64)]) -> Vec<String> {
  let mut names: Vec<String> = hub::MODELS.iter().map(|m| m.name.to_owned()).collect();
  names.extend(hub::MODELS.iter().map(models::pretty));
  names.extend(["MacBook Pro Microphone", "USB Mic", "Slack", "GitHub"].map(Into::into));
  names.extend(dictations.iter().map(|d| d.0.to_owned()));
  names.extend(CALL.iter().map(|l| l.2.to_owned()));
  names.extend(crate::LANGUAGES.map(|l| l.1.to_owned()));
  names.push(crate::VERSION.to_owned());
  names.extend(["Wavo", "Finder", "fn", "Space", "Ctrl", "Alt", "Option", "ANE"].map(Into::into));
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
    Page::Settings(Tab::Setup),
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

/// Settings › Models in each state, light and dark; with `WAVO_SHOTS` set (`make shots`), written
/// there as `window-models-*.png`.
#[test]
fn models_every_state_renders() {
  let dir = std::env::var_os("WAVO_SHOTS").map(PathBuf::from);
  let shot = |h: &mut Harness<Wavo>, name: &str| {
    h.leave();
    h.wait(Duration::from_millis(400));
    assert!(h.rect(Id::of("split")).is_some(), "{name}");
    if let Some(dir) = &dir {
      std::fs::create_dir_all(dir).unwrap();
      h.shot(&dir.join(format!("window-models-{name}.png"))).unwrap();
    }
  };
  let none = Home::new("window-models-none", &[]);
  let three = Home::new("window-models-three", &["parakeet-v3", "gigaam-v3", "whisper-tiny"]);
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
    click(&mut h, Id::of(("more", "parakeet-v3")));
    h.frame();
    shot(&mut h, &format!("menu-{look}"));

    let fake = Fake::default();
    fake.log().states.insert("parakeet-ultra", running.clone());
    fake.log().states.insert("whisper-turbo", Download::Preparing);
    let error = "the connection was reset by the server after 3 tries; check the network".into();
    fake.log().states.insert("parakeet-v2", Download::Failed(error));
    let mut h = open(&three, &fake, Settings { model: Some("parakeet-ultra".into()), ..english });
    shot(&mut h, &format!("downloading-{look}"));

    let mut h = open(&three, &Fake::default(), russian);
    h.app_mut().models.lang = Some("el");
    h.frame();
    h.frame();
    shot(&mut h, &format!("folds-{look}"));

    let mut h = open(&three, &Fake::default(), settings);
    h.app_mut().models.search = "nothing like it".into();
    h.frame();
    shot(&mut h, &format!("no-match-{look}"));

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
