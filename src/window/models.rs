// Copyright (c) vladkens | MIT License | https://github.com/vladkens/wavo-app

//! Settings › Models: every model wavo has in one list, searched and filtered by language,
//! ranked for that language as wavo measured them, those without punctuation last, the ones not
//! measured and those with too many errors folded under rows of their own. A row ends in an icon
//! that does what it offers, as System Settings' voices (download, the download's ring to stop
//! it, use, in use), and its ⋯ menu, which a right-click opens too; a click only selects,
//! several with ⌘ or ⇧, to delete together. Also the downloads themselves, and which model
//! transcribes ([Pick]).

use std::collections::HashMap;
use std::f32::consts::TAU;
use std::ops::ControlFlow;
use std::path::PathBuf;
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{Arc, LazyLock, Mutex};
use std::time::{Duration, Instant};

use nimbo::a11y::Role;
use nimbo::{
  Align, ButtonRole, Color, ControlSize, FormStyle, Frame, Icon, Id, Item, LinePattern, List,
  Localized, Menu, Picker, PlainButtonStyle, Point, Quad, Rect, Selection, Style, TextStyle, Tone,
  Ui, alpha, grow, open, paths, px, t, tn,
};
use tracing::{info, warn};
use wavo::hub::{self, Hub, ModelInfo};

use super::dictations::{GREY_ROWS, ROWS, inks, lit, search_box};
use super::{Ask, Delete, PAGE_X, Tab, Wavo, icons};
use crate::history::fold;
use crate::session::label;
use crate::settings::{english_name, language_name};
use crate::transfer::Imported;
use crate::{engine, tiny};

/// The model recommended with all languages.
pub(super) const RECOMMENDED: &str = "parakeet-ultra";
/// The model wavo measures speeds against.
const BASELINE: &str = "whisper-turbo";
pub(super) const LIST: &str = "models";
pub(super) const SEARCH: &str = "model-search";
const LANG: &str = "model-lang";
/// Add Model's link in the foot, its popover's anchor; the popover's field and Check.
pub(super) const ADD: &str = "add-model";
pub(super) const LINK: &str = "model-link";
pub(super) const CHECK: &str = "model-check";
/// Add Model's width, and its room under the field: two files of three lines, more scroll.
const ADD_W: f32 = 380.0;
const FOUND_H: f32 = 136.0;
/// A fold's key in the list, past every model's ([model_key]).
const FOLD: u64 = 1 << 32;
/// The plate's room around its rows, where a selected row's corners round as the sidebar's; a
/// row's sides inside it.
const INSET: f32 = 6.0;
const ROW_X: f32 = 10.0;
/// The box a row's icon is a button in, theirs and ⋯'s, its glyph the window's one size
/// ([icons::ICON]) in the middle.
const GLYPH: f32 = 24.0;
/// A bolt, as SF Symbols' bolt.fill, after a speed.
const BOLT: Icon = Icon::filled("M14.24 1.78 6.68 13.26H12.14L10.46 22.22 18.02 10.74H12.56Z");
pub(super) const CHEVRON_DOWN: Icon = Icon::new("m6 9 6 6 6-6").symbol("chevron.down");

/// A downloaded model: wavo's, and its file.
pub type Found = (&'static ModelInfo, PathBuf);

/// `Parakeet v3`, `Whisper Large v3`, `GigaAM v3 CTC`, `Breeze ASR 25`, `Qwen3-ASR 1.7B`: a
/// model's name to read, its family's as the family spells it unless the name starts with
/// another; a custom model's file, `GigaAM-Tuned-Q8_0`; TinyASR's by its languages,
/// `TinyASR EN-RU-UK`.
pub fn pretty(m: &ModelInfo) -> String {
  if m.custom() {
    return file_title(&m.file());
  }

  if tiny::is(m) {
    return format!("{} {}", m.family, tiny::code(m).to_uppercase());
  }

  let words: Vec<&str> = m.name.split('-').collect();
  let family: Vec<&str> = m.family.split('-').collect();
  let theirs =
    words.len() > family.len() && words.iter().zip(&family).all(|(w, f)| w.eq_ignore_ascii_case(f));
  let (first, rest) = match theirs {
    true => (m.family.to_owned(), &words[family.len()..]),
    false => (capital(words[0]), &words[1..]),
  };
  let rest = rest.iter().map(|&w| match w {
    "ctc" | "rnnt" | "e2e" | "he" | "uk" | "en" | "asr" => w.to_uppercase(),
    // A size in billions: `0.6B`.
    w if w.starts_with(|c: char| c.is_ascii_digit()) && w.ends_with('b') => w.to_uppercase(),
    w if w.starts_with(|c: char| c.is_alphabetic()) && !w.starts_with('v') => capital(w),
    w => w.to_owned(),
  });
  let words: Vec<String> = std::iter::once(first).chain(rest).collect();
  words.join(" ")
}

/// A file's name without its folder and `.gguf`: `GigaAM-Tuned-Q8_0`.
fn file_title(file: &str) -> String {
  let name = file.rsplit(['/', '\\']).next().unwrap_or(file);
  let gguf = name.len() > 5 && name[name.len() - 5..].eq_ignore_ascii_case(".gguf");
  if gguf { name[..name.len() - 5].to_owned() } else { name.to_owned() }
}

/// `word` with its first letter in capitals: `Tiny.en`.
fn capital(word: &str) -> String {
  let mut c = word.chars();
  c.next().map_or_else(String::new, |f| f.to_uppercase().chain(c).collect())
}

/// A chosen model's name to read: [pretty] where wavo knows it, else its file's ([label]), a
/// custom model's as [pretty] says it.
pub(super) fn shown(name: &str) -> String {
  crate::session::shown(name)
}

/// Whether `choice`, a name the settings keep, names `m`: its name, or any name wavo has for it.
/// Never reads the cache: a custom model is chosen by its own name.
pub(super) fn names(choice: &str, m: &ModelInfo) -> bool {
  choice == m.name || hub::lookup(choice).is_ok_and(|x| x.name == m.name)
}

/// `740 MB`, `16.0 GB`; `48 KB` under a megabyte (an empty history's archive).
pub fn size_text(bytes: u64) -> String {
  let mb = bytes as f64 / 1e6;
  match mb {
    _ if mb >= 1000.0 => t!("{size} GB", size = format!("{:.1}", mb / 1000.0)),
    _ if mb >= 1.0 => t!("{size} MB", size = format!("{mb:.0}")),
    _ => t!("{size} KB", size = bytes.div_ceil(1000)),
  }
}

/// `42% · 311 MB / 740 MB · 4.0 MB/s`, the speed once it is known.
fn progress_text(done: u64, total: u64, rate: Option<f64>) -> String {
  let k = done as f64 / total.max(1) as f64;
  let mut s = format!("{:.0}% · {} / {}", k * 100.0, size_text(done), size_text(total));
  if let Some(rate) = rate {
    s += &t!(" · {rate} MB/s", rate = format!("{:.1}", rate / 1e6));
  }

  s
}

/// The models `found` on disk that are ready: not those still downloading or being prepared for
/// the Neural Engine, whose file is there already.
pub fn ready(mut found: Vec<Found>, state: impl Fn(&str) -> Option<Download>) -> Vec<Found> {
  found
    .retain(|f| !matches!(state(f.0.name), Some(Download::Running { .. } | Download::Preparing)));
  found
}

/// Which model transcribes, as the session picks it: the chosen one when it is on disk, else the
/// first downloaded.
#[derive(Clone, Debug, Default, PartialEq)]
pub struct Pick {
  /// Its index among the downloaded; `None` for a file of its own outside the cache, or none.
  pub active: Option<usize>,
  /// The chosen model when it is none of the downloaded: its name, and whether its file is there
  /// (outside the cache) or gone.
  pub other: Option<(String, bool)>,
}

impl Pick {
  pub fn new(hub: &Hub, query: Option<&str>, found: &[Found]) -> Self {
    let first = (!found.is_empty()).then_some(0);
    let Some(query) = query else { return Self { active: first, other: None } };
    match engine::resolve(hub, query) {
      Ok(path) => match found.iter().position(|f| f.1 == path) {
        Some(i) => Self { active: Some(i), other: None },
        None => Self { active: None, other: Some((label(query), true)) },
      },
      Err(_) => Self { active: first, other: Some((label(query), false)) },
    }
  }

  /// The chosen model when it is not on disk.
  pub fn gone(&self) -> Option<&str> {
    self.other.as_ref().filter(|(_, there)| !there).map(|(name, _)| name.as_str())
  }
}

// MARK: Ranks

/// The codes of every language of wavo's models.
fn codes() -> &'static [&'static str] {
  static CODES: LazyLock<Vec<&str>> = LazyLock::new(|| {
    let mut codes: Vec<&str> = engine::models().flat_map(|m| m.langs.iter().copied()).collect();
    codes.sort_unstable();
    codes.dedup();
    codes
  });
  &CODES
}

/// Every language of wavo's models by its name in the app's language, after "All languages":
/// `(label, code)`.
fn languages() -> Vec<(String, &'static str)> {
  let mut all: Vec<(String, &str)> = codes().iter().map(|&c| (language_name(c), c)).collect();
  all.sort();
  all.insert(0, (t!("All languages").to_string(), ""));
  all
}

/// Every word of `search` is in the model's names, maker or languages, in any case.
fn finds(search: &str, m: &ModelInfo) -> bool {
  let search = fold(search);
  if search.trim().is_empty() {
    return true;
  }

  // In the app's language and in English, as the models' own descriptions are.
  let names = |c: &&str| [language_name(c), english_name(c)];
  let mut langs: Vec<String> = m.langs.iter().flat_map(names).collect();
  if m.custom() {
    langs.extend([t!("Custom").to_string(), "custom".into()]);
  }

  let text = [&pretty(m), m.full_name, m.name, m.family, m.maker, m.languages].join(" ");
  let text = fold(&(text + " " + &langs.join(" ")));
  search.split_whitespace().all(|w| text.contains(w))
}

/// Where a model goes in a list, the least first: `best`, then the measured ones by [measure],
/// then the rest, with a language chosen those made for it alone first.
pub(super) fn rank(lang: &str, best: Option<&str>, m: &ModelInfo) -> (bool, bool, i32, bool) {
  let by = measure(lang, m);
  let at = by.map_or(0, |x| (x * 100.0).round() as i32);
  (Some(m.name) != best, by.is_none(), at, !lang.is_empty() && m.langs != [lang])
}

/// What orders a measured model, the least first: its errors in `lang`, or with all languages
/// its speed, the fastest first. `None` when not measured.
fn measure(lang: &str, m: &ModelInfo) -> Option<f32> {
  if lang.is_empty() { m.speed().map(|x| -x) } else { m.wer(lang) }
}

/// A model at least this many times faster than whisper-turbo is fast.
const FAST: f32 = 3.0;

/// The most errors in 100 words (characters where wavo counts those) a model may make in a
/// language and still be usable in it: with more, a person fixes about every fourth word and
/// would rather type. Never recommended above it, and folded away.
const USABLE: f32 = 25.0;

/// Whether `m` was measured in `lang` and makes too many errors there to be usable ([USABLE]).
fn unusable(lang: &str, m: &ModelInfo) -> bool {
  m.wer(lang).is_some_and(|x| x > USABLE)
}

/// Whether `m`, which writes lowercase without punctuation, counts in `lang`: it is usable there
/// and no model with punctuation is, or the best of those makes twice its errors.
fn plain_fits(lang: &str, m: &ModelInfo) -> bool {
  let Some(wer) = m.wer(lang).filter(|&x| x <= USABLE) else { return false };
  let punctuated = hub::MODELS.iter().filter(|m| m.punctuated).filter_map(|m| m.wer(lang));
  punctuated.min_by(f32::total_cmp).is_none_or(|best| best > USABLE || best >= wer * 2.0)
}

/// Whether models were measured in `lang` but none of them is usable there ([USABLE]).
fn none_usable(lang: &str) -> bool {
  let measured = hub::MODELS.iter().any(|m| m.wer(lang).is_some());
  measured && recommended(lang).is_none()
}

/// The model to recommend for `lang` by wavo's measures: the fast one with the fewest errors, or
/// the fastest within 10% of it, or one within 20% that runs 1.5 times as fast; a slow one only
/// with 1.5 times fewer errors. `None` when none was measured on it, or none is usable in it.
pub(super) fn recommended(lang: &str) -> Option<&'static ModelInfo> {
  let measured: Vec<(&'static ModelInfo, f32, f32)> = (hub::MODELS.iter())
    .filter(|m| m.punctuated || plain_fits(lang, m))
    .filter_map(|m| Some((m, m.wer(lang).filter(|&x| x <= USABLE)?, m.speed().unwrap_or(0.0))))
    .collect();
  let least = |fast: bool| {
    let them = measured.iter().filter(move |x| (x.2 >= FAST) == fast);
    them.min_by(|a, b| a.1.total_cmp(&b.1))
  };
  let Some(&(_, wer, _)) = least(true) else {
    return least(false).map(|x| x.0);
  };

  if let Some(slow) = least(false).filter(|x| x.1 * 1.5 <= wer) {
    return Some(slow.0);
  }

  let fastest = |near: f32, speed: f32| {
    let them = measured.iter().filter(move |x| x.2 >= FAST.max(speed) && x.1 <= wer * near);
    them.max_by(|a, b| a.2.total_cmp(&b.2))
  };
  let pick = fastest(1.1, 0.0)?;
  Some(fastest(1.2, pick.2 * 1.5).unwrap_or(pick).0)
}

/// The model recommended for `lang` and why: [recommended], else whisper-turbo where it takes the
/// language and wasn't measured on it, the best general model; [RECOMMENDED] for all languages.
pub(super) fn best_for(lang: &str) -> Option<(&'static str, String)> {
  let name = language_name(lang);
  match (lang, recommended(lang)) {
    ("", _) => Some((RECOMMENDED, t!("The default model").to_string())),
    (_, Some(m)) if !m.punctuated => {
      let why = t!("The fewest errors in {lang}, but lowercase without punctuation", lang = name);
      Some((m.name, why))
    }
    (_, Some(m)) => Some((m.name, t!("Best balance of accuracy and speed in {lang}", lang = name))),
    _ => {
      (hub::lookup(BASELINE).ok()).filter(|m| m.langs.contains(&lang) && m.wer(lang).is_none()).map(
        |m| (m.name, t!("No accuracy data for {lang} yet: the best general model", lang = name)),
      )
    }
  }
}

/// `WER 4.5%` of `m` in `lang`, a decimal under 10 (`WER 32%`); `None` when not measured.
fn wer_text(lang: &str, m: &ModelInfo) -> Option<String> {
  Some(t!("WER {wer}%", wer = figure(m.wer(lang)?)))
}

/// Languages written without spaces, whose WER wavo counts in characters: `BY_CHARACTER` in
/// wavo's `scripts/wer.py`, which makes `src/hub/scores.rs` (the crate doesn't say it).
const BY_CHARACTER: [&str; 7] = ["zh", "yue", "ja", "th", "lo", "my", "km"];

/// What a WER in `lang` counts, on its hover.
fn errors_per(lang: &str) -> Localized {
  match BY_CHARACTER.contains(&lang) {
    true => t!("Errors per 100 characters"),
    false => t!("Errors per 100 words"),
  }
}

/// A WER or a speed as shown: a decimal under 10 (`4.5`), whole from it (`32`; 9.96 is `10`).
fn figure(x: f32) -> String {
  let tenths = (x * 10.0).round() / 10.0;
  if tenths < 10.0 { format!("{tenths:.1}") } else { format!("{:.0}", x.round()) }
}

/// A speed as times whisper-turbo's: `22×`, a decimal under 10 (`8.5×`, `0.9×`).
fn times(x: f32) -> String {
  format!("{}×", figure(x))
}

/// What [times] says on hover: `22× faster than Whisper Turbo`, `As fast as Whisper Turbo` when
/// it shows `1.0×`; `None` when not measured.
fn speed_text(m: &ModelInfo) -> Option<String> {
  let x = m.speed()?;
  let (times, model) = (times(x), hub::lookup(BASELINE).map(pretty).unwrap_or_default());
  Some(match m.name {
    BASELINE => t!("The speed baseline ({times})", times),
    _ if times == "1.0×" => t!("As fast as {model}", model),
    _ if x < 1.0 => t!("{times} the speed of {model}", times, model),
    _ => t!("{times} faster than {model}", times, model),
  })
}

/// What wavo says of the languages of its models, to translate: [model_languages].
const MODEL_LANGUAGES: [Localized; 13] = [
  // Translators: the languages a speech model knows.
  t!("100 languages"),
  t!("14 languages"),
  t!("21 languages"),
  t!("25 European languages"),
  t!("30 languages"),
  t!("99 languages"),
  t!("English"),
  t!("Hebrew"),
  t!("Russian"),
  t!("Russian and English"),
  t!("Russian, English, Kazakh, Kyrgyz and Uzbek"),
  t!("Taiwanese Mandarin and English"),
  t!("Ukrainian and English"),
];

/// The languages `m` knows as wavo says them, in the app's language; a custom model's that are
/// none of those and TinyASR's, by their names up to three, else how many.
pub(super) fn model_languages(m: &ModelInfo) -> String {
  if let Some(l) = MODEL_LANGUAGES.iter().find(|l| l.key() == m.languages) {
    return l.as_str().to_owned();
  }

  match m.langs.len() {
    _ if !m.custom() && !tiny::is(m) => m.languages.to_owned(),
    // Translators: a custom model's file names no language.
    0 => t!("Languages not listed").to_string(),
    1..=3 => m.langs.iter().map(|c| language_name(c)).collect::<Vec<_>>().join(", "),
    n => tn!("{n} language", "{n} languages", n),
  }
}

/// A custom model's key in the list: past every model's of wavo and every fold's.
const CUSTOM: u64 = 1 << 33;

/// A model's key in the list: its place in wavo's, then TinyASR's; a custom model's from its name.
pub(super) fn model_key(m: &ModelInfo) -> u64 {
  if m.custom() {
    // FNV-1a: the same key for the same name in every run.
    let hash = m
      .name
      .bytes()
      .fold(0xcbf2_9ce4_8422_2325_u64, |h, b| (h ^ u64::from(b)).wrapping_mul(0x0100_0000_01b3));
    return CUSTOM | hash & 0xffff_ffff;
  }

  hub::MODELS.iter().chain(tiny::models()).position(|x| x.name == m.name).unwrap_or_default() as u64
}

/// What a custom model is: the model of wavo's it is a version of, else its family.
fn custom_kind(m: &ModelInfo) -> String {
  match m.base() {
    // Translators: a custom model, a fine-tune or another quantization of wavo's model.
    Some(base) => t!("Based on {model}", model = pretty(base)),
    None => m.family.to_owned(),
  }
}

// MARK: Page

/// Settings › Models' search, language and selection, kept while the window lives.
#[derive(Default)]
pub(super) struct Models {
  pub(super) search: String,
  /// The language picked, `""` for all; `None` follows the dictation language.
  pub(super) lang: Option<&'static str>,
  pub(super) sel: Selection<u64>,
  /// Whether a language's fold shows its models: the person's click, else at first whether it
  /// holds one on disk, downloading or chosen.
  open: HashMap<(Fold, &'static str), bool>,
  /// Add Model's popover shows.
  pub(super) adding: bool,
  /// The link typed in it.
  pub(super) link: String,
  /// The custom models downloaded from it: listed while the window lives, also once stopped.
  added: Vec<&'static ModelInfo>,
  /// The row to scroll into view in the next frame: a custom model just added, at the top.
  reveal: Option<&'static str>,
}

impl Models {
  /// The models of `lang` (General's Download More… of a keyboard language), not searched.
  pub(super) fn show(&mut self, lang: &str) {
    self.lang = Some(codes().iter().find(|&&c| c == lang).copied().unwrap_or(""));
    self.search.clear();
  }

  /// The selection's gone: its models were deleted.
  pub(super) fn deselect(&mut self) {
    self.sel.clear();
  }
}

/// What a fold holds, while the person doesn't search.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash)]
enum Fold {
  /// Not measured in the language while others are.
  Other,
  /// Too many errors in it ([USABLE]).
  Poor,
  /// TinyASR's with all languages: a model for each few of them.
  Tiny,
}

/// A row of the list.
enum Line {
  Model(&'static ModelInfo),
  /// A fold, its models, and whether they show under it.
  Fold(Fold, Vec<&'static ModelInfo>, bool),
}

impl Line {
  fn key(&self) -> u64 {
    match self {
      Line::Model(m) => model_key(m),
      Line::Fold(f, ..) => FOLD + *f as u64,
    }
  }

  fn model(&self) -> Option<&'static ModelInfo> {
    match self {
      Line::Model(m) => Some(m),
      Line::Fold(..) => None,
    }
  }
}

/// What the person did on the page.
#[derive(Clone)]
enum Act {
  Use(&'static ModelInfo),
  /// Add Model's Check of the link typed.
  Check,
  Download(Vec<&'static ModelInfo>),
  Stop(Vec<&'static ModelInfo>),
  Reveal(&'static ModelInfo),
  Card(&'static ModelInfo),
  Delete(Vec<&'static ModelInfo>),
  Fold(Fold),
}

/// The width of a row's speed in this theme's fonts, so the bolts line up from row to row.
fn speed_w(ui: &mut Ui) -> f32 {
  let t = ui.theme();
  let small = TextStyle::new(t.small(), t.secondary()).nowrap();
  let w = ["8.8×", "88×"].map(|x| ui.measure(x, small)).into_iter().fold(0.0, f32::max);
  (w + 11.0).ceil()
}

/// How a row shows: its name's and caption's styles, white on the accent while it is selected in
/// the focused list ([inks], as the sidebar's), and its speed's width.
#[derive(Clone, Copy)]
struct Look {
  label: TextStyle,
  caption: TextStyle,
  ink: Color,
  dim: Color,
  lit: bool,
  speed: f32,
}

/// A row: the padding, a name and a caption, and nimbo's 2 points between.
fn row_h(ui: &mut Ui, fs: &FormStyle) -> f32 {
  2.0 * fs.pad_y() + ui.line_height(fs.label()) + 2.0 + ui.line_height(fs.caption())
}

impl Wavo {
  /// The language listed: the one picked, else the dictation language when a model knows it,
  /// else all.
  pub(super) fn model_lang(&self) -> &'static str {
    if let Some(lang) = self.models.lang {
      return lang;
    }

    let set = self.settings.engine_language().filter(|_| !self.settings.follows_keyboard());
    let known = set.and_then(|l| codes().iter().find(|c| c.eq_ignore_ascii_case(&l)).copied());
    known.unwrap_or("")
  }

  fn on_disk(&self, m: &ModelInfo) -> bool {
    self.found.iter().any(|f| f.0.name == m.name)
  }

  /// The custom models: on disk, downloading, or downloaded from Add Model while the window
  /// lives; each once, by name.
  pub(super) fn customs(&self) -> Vec<&'static ModelInfo> {
    let here = self.found.iter().map(|f| f.0);
    let mut all: Vec<&'static ModelInfo> = (here.chain(self.shell.downloading()))
      .chain(self.models.added.iter().copied())
      .filter(|m| m.custom())
      .collect();
    all.sort_by_key(|m| m.name);
    all.dedup_by_key(|m| m.name);
    all
  }

  /// The search and the language, the notes, the list and the models on disk under it.
  pub(super) fn models(&mut self, ui: &mut Ui) {
    let t = ui.theme();
    let fs = FormStyle::plates(&t);
    let lang = self.model_lang();
    let pick = best_for(lang);
    let lines = self.lines(lang, pick.as_ref().map(|p| p.0));
    let mut act = None;
    ui.id(("page", Tab::Models as u8)).col(Style::new().w(grow()).h(grow()), |ui| {
      let head = Style::new().w(grow()).pads([6.0, PAGE_X, 10.0, PAGE_X]).gap(8.0);
      ui.col(head, |ui| {
        self.models_head(ui, lang, lines.len());
        let note = fs.caption().line_limit(3);
        let x = INSET + ROW_X;
        let side = Style::new().w(grow()).pads([0.0, x, 0.0, x]);
        if let Some(text) = self.model_note() {
          ui.col(side, |ui| ui.id("model-note").text(text, note.color(t.warning())));
        }

        if self.found.is_empty() && self.pick.other.is_none() {
          let text = t!("No model yet. Download the recommended one to start dictating.");
          ui.col(side, |ui| ui.id("no-model").text(text, note));
        }

        if none_usable(lang) {
          let text = t!("No model recognizes {lang} well yet.", lang = language_name(lang));
          ui.col(side, |ui| ui.id("no-usable-model").text(text, note));
        }
      });

      match lines.is_empty() {
        true => {
          let s = Style::new().w(grow()).h(grow()).pads([0.0, PAGE_X, 40.0, PAGE_X]).center();
          let text = t.label().color(t.secondary());
          ui.col(s, |ui| ui.id("no-model-matches").text(t!("No model matches"), text));
        }
        false => act = self.model_list(ui, &fs, lang, pick.as_ref(), &lines),
      }

      let added = self.models_foot(ui);
      act = act.take().or(added);
    });
    self.model_act(act, lang);
  }

  /// The search, how many it `found`, across the page but for the language picker after it,
  /// as wide as the language picked: All languages, then every one.
  fn models_head(&mut self, ui: &mut Ui, lang: &'static str, found: usize) {
    let langs = languages();
    let mut cur = lang;
    let row = Style::new().w(grow()).gap(8.0).align(Align::Start, Align::Center);
    let picked = ui.row(row, |ui| {
      ui.col(Style::new().w(grow()).min_w(0.0), |ui| {
        let prompt = t!("Search models");
        search_box(ui, SEARCH, &mut self.models.search, prompt.as_str(), Some(found));
      });
      let mut p = Picker::new(&mut cur);
      for (i, (label, code)) in langs.iter().enumerate() {
        p = p.option(*code, label);
        if i == 0 {
          p = p.divider();
        }
      }

      p.show(ui.a11y_label(&t!("Language")).id(LANG)).changed
    });
    if picked.inner {
      self.models.lang = Some(cur);
    }
  }

  /// The models of `lang` that the search finds: the custom ones first, by name, those that list
  /// no language with every language; then wavo's by [rank] with `best` first and those without
  /// punctuation after the rest; while it finds all, the ones of a [Fold] under its row. Where a
  /// model goes doesn't hang on whether it is on disk, downloading or used, but in TinyASR's closed
  /// fold: the list never moves under the person.
  fn lines(&mut self, lang: &'static str, best: Option<&str>) -> Vec<Line> {
    let search = self.models.search.trim().to_owned();
    let of = |m: &&'static ModelInfo| lang.is_empty() || m.langs.contains(&lang);
    let customs = self.customs().into_iter().filter(|m| of(m) || m.langs.is_empty());
    let customs: Vec<Line> = customs.filter(|m| finds(&search, m)).map(Line::Model).collect();
    let mut shown: Vec<&'static ModelInfo> =
      engine::models().filter(of).filter(|m| finds(&search, m)).collect();
    shown.sort_by_key(|m| (Some(m.name) != best, !m.punctuated, rank(lang, best, m)));
    if !search.is_empty() {
      return customs.into_iter().chain(shown.into_iter().map(Line::Model)).collect();
    }

    let measured = shown.iter().any(|m| measure(lang, m).is_some());
    let fold = |m: &ModelInfo| match () {
      _ if tiny::is(m) => lang.is_empty().then_some(Fold::Tiny),
      _ if unusable(lang, m) => Some(Fold::Poor),
      _ if measured && measure(lang, m).is_none() => Some(Fold::Other),
      _ => None,
    };
    let mut lines = customs;
    lines.extend(shown.iter().filter(|m| fold(m).is_none()).map(|&m| Line::Model(m)));
    for f in [Fold::Tiny, Fold::Other, Fold::Poor] {
      let them: Vec<&'static ModelInfo> =
        shown.iter().copied().filter(|m| fold(m) == Some(f)).collect();
      if them.is_empty() {
        continue;
      }

      let held = |m: &&ModelInfo| {
        self.on_disk(m)
          || self.chosen() == Some(m.name)
          || self.shell.download_state(m.name).is_some()
      };
      // TinyASR's are many: closed at first, with the held ones under it all the same.
      let tiny = f == Fold::Tiny;
      let kept: Vec<&'static ModelInfo> = them.iter().copied().filter(held).collect();
      let open = *self.models.open.entry((f, lang)).or_insert(!tiny && !kept.is_empty());
      lines.push(Line::Fold(f, them.clone(), open));
      if open || tiny {
        lines.extend(if open { them } else { kept }.into_iter().map(Line::Model));
      }
    }

    lines
  }

  /// The list in a plate, selecting several; a right-click on the selection opens its menu, as a
  /// selected row's ⋯ does, Delete asks to delete its models on disk. Opened, it shows the model
  /// in use.
  fn model_list(
    &mut self,
    ui: &mut Ui,
    fs: &FormStyle,
    lang: &'static str,
    pick: Option<&(&'static str, String)>,
    lines: &[Line],
  ) -> Option<Act> {
    let keys: Vec<u64> = lines.iter().map(Line::key).collect();
    let key = |i: usize| keys[i];
    let (h, speed) = (row_h(ui, fs), speed_w(ui));
    let mut sel = std::mem::take(&mut self.models.sel);
    let picked = |sel: &Selection<u64>| -> Vec<&'static ModelInfo> {
      lines.iter().filter(|l| sel.contains(&l.key())).filter_map(Line::model).collect()
    };
    let several = Some(picked(&sel)).filter(|them| them.len() > 1).unwrap_or_default();
    let used = self.active().map(|f| f.0.name);
    let at = lines.iter().position(|l| l.model().is_some_and(|m| Some(m.name) == used));
    if let Some(i) = at.filter(|_| ui.scroll(Id::of(LIST)).is_none()) {
      ui.reveal_row(Id::of(LIST), i, None);
    }

    let added = self.models.reveal.take();
    if let Some(i) = lines.iter().position(|l| l.model().is_some_and(|m| Some(m.name) == added)) {
      ui.reveal_row(Id::of(LIST), i, None);
    }

    let mut act = None;
    let this = &*self;
    // As tall as its rows, the page's room at most, where it scrolls.
    let plate = fs.group().w(grow()).pads([INSET; 4]);
    let list = List::new(lines.len(), h).key(&key).multi().selection(&mut sel).style(plate);
    let list = list.row_style(Style::new().w(grow()));
    let room = Style::new().w(grow()).h(grow()).pads([0.0, PAGE_X, 6.0, PAGE_X]);
    let r = ui.col(room, |ui| {
      // In the accent while the focus is on the list or its search.
      let on = lit(ui, &[LIST, SEARCH], false);
      let ui =
        ui.list_style(if on { &ROWS } else { &GREY_ROWS }).a11y_label(&t!("Models")).id(LIST);
      list.show(ui, |ui, row| {
        let (ink, dim) = inks(ui, row, !on);
        let (label, caption) = (fs.label().color(ink), fs.caption().color(dim));
        let lit = row.selected && on;
        let look = Look { label, caption, ink, dim, lit, speed };
        // The controls in the row's inks too: the badge.
        if lit {
          ui.environment(ui.theme().with_text(ink).with_secondary(dim));
        }

        let did = match &lines[row.index] {
          Line::Model(m) => {
            let why = pick.filter(|p| p.0 == m.name).map(|p| p.1.as_str());
            this.model_line(ui, look, m, lang, why, &several)
          }
          Line::Fold(f, them, open) => this.fold_line(ui, look, *f, them, *open, lang),
        };
        act = did.or(act.take());
      })
    });

    let (r, chosen) = (r.inner, picked(&sel));
    self.models.sel = sel;
    let here: Vec<&'static ModelInfo> =
      chosen.iter().copied().filter(|m| self.on_disk(m)).collect();
    if r.delete && !here.is_empty() {
      act = Some(Act::Delete(here));
    } else if !chosen.is_empty() {
      let menu = || match &chosen[..] {
        [m] => self.model_menu(m),
        them => self.models_menu(them),
      };
      act = ui.context_menu(r.id, menu).or(act);
    }

    act
  }

  /// A model's row: its name with Recommended (`why` on its hover) and a triangle when it writes
  /// without punctuation, the caption or the download's progress, its speed, the icon of what it
  /// offers and ⋯: the model's menu, or the menu of `several` selected when it is one of them.
  fn model_line(
    &self,
    ui: &mut Ui,
    look: Look,
    m: &'static ModelInfo,
    lang: &str,
    why: Option<&str>,
    several: &[&'static ModelInfo],
  ) -> Option<Act> {
    let id = Id::of(("model", m.name));
    let state = if self.on_disk(m) { None } else { self.shell.download_state(m.name) };
    let mut act = None;
    let line = Style::new().w(grow()).h(grow()).pads([0.0, ROW_X, 0.0, ROW_X]).gap(8.0);
    ui.with_id(id).row(line.align(Align::Start, Align::Center), |ui| {
      ui.col(Style::new().w(grow()).gap(2.0).clip(), |ui| {
        ui.row(Style::new().w(grow()).gap(6.0).align(Align::Start, Align::Center), |ui| {
          ui.text(pretty(m), look.label.line_limit(1));
          if !m.punctuated {
            plain_mark(ui, id.key("plain"), look.dim);
          }

          if let Some(why) = why {
            ui.help(why).with_id(id.key("best")).row(Style::new().hit(), |ui| {
              ui.control_size(ControlSize::Small).badge(t!("Recommended"), Tone::Neutral);
            });
          }

          // Where it comes from on its hover.
          if m.custom() {
            let repo = t!("From {repo} on Hugging Face", repo = m.repo());
            ui.help(&repo).with_id(id.key("custom")).row(Style::new().hit(), |ui| {
              ui.control_size(ControlSize::Small).badge(t!("Custom"), Tone::Neutral);
            });
          }
        });
        self.model_caption(ui, look, id, m, lang, state.as_ref());
      });
      speed(ui, m, look);
      act = self.model_end(ui, look, m, state.as_ref());
      let more = Id::of(("more", m.name));
      let clicked = glyph(ui, more, Icon::MORE, look.dim, None);
      let at = clicked.then(|| ui.rect(more)).flatten();
      let at = at.map(|b| Point::new(b.x, b.y + b.h + 4.0));
      let menu = || match several.iter().any(|x| x.name == m.name) {
        true => self.models_menu(several),
        false => self.model_menu(m),
      };
      act = ui.context_menu_at(more, at, menu).or(act.take());
    });
    act
  }

  /// One line: the model's WER in `lang` (what it counts on hover), else its languages; its
  /// size; ANE where it runs on the Neural Engine. While it downloads its
  /// progress; after a failure the error in red on two lines, whole on hover.
  fn model_caption(
    &self,
    ui: &mut Ui,
    look: Look,
    id: Id,
    m: &ModelInfo,
    lang: &str,
    state: Option<&Download>,
  ) {
    let t = ui.theme();
    let s = look.caption.line_limit(1);
    let when = |text: String| match self.chosen() == Some(m.name) {
      true => t!("{text} · in use when done", text),
      false => text,
    };
    let text = match state {
      Some(Download::Running { done, total, rate }) => when(progress_text(*done, *total, *rate)),
      Some(Download::Preparing) => when(t!("Preparing for the Neural Engine…").to_string()),
      Some(Download::Failed(e)) => {
        let text = t!("Could not download: {e}", e);
        let red = if look.lit { look.label } else { look.caption.color(t.danger()) };
        ui.help(&text).with_id(id.key("error")).text(&text, red.line_limit(2));
        return;
      }
      None => String::new(),
    };
    if !text.is_empty() {
      ui.text(text, s);
      return;
    }

    let ane = self.shell.has_neural_engine() && m.neural_engine();
    ui.row(Style::new().w(grow()).clip(), |ui| {
      if m.custom() {
        ui.text(format!("{} · ", custom_kind(m)), s);
      }

      match wer_text(lang, m) {
        Some(wer) => {
          let ui = ui.with_id(id.key("wer")).help(errors_per(lang).as_str());
          ui.text(wer, s.underline(LinePattern::Dot));
        }
        None => ui.text(model_languages(m), s),
      }

      ui.text(format!(" · {}{}", size_text(m.size), if ane { " · " } else { "" }), s);
      if ane {
        let ui = ui.with_id(id.key("ane")).help(t!("Runs on the Apple Neural Engine").as_str());
        ui.text("ANE", s.underline(LinePattern::Dot));
      }
    });
  }

  /// The icon of what a model's row offers, one column of them: the accent cloud to download
  /// it (again after a failure), the download's ring to stop it, a circle to use it, the
  /// accent's check while in use.
  fn model_end(
    &self,
    ui: &mut Ui,
    look: Look,
    m: &'static ModelInfo,
    state: Option<&Download>,
  ) -> Option<Act> {
    let t = ui.theme();
    // White on the accent of a selected row.
    let accent = if look.lit { look.ink } else { t.accent() };
    match state {
      Some(Download::Running { done, total, .. }) => {
        let k = *done as f32 / (*total).max(1) as f32;
        stop_ring(ui, look, m, Some(k))
      }
      Some(Download::Preparing) => stop_ring(ui, look, m, None),
      Some(Download::Failed(_)) => {
        let tip = t!("Retry Download");
        let get = glyph(ui, Id::of(("download", m.name)), Icon::CLOUD_DOWNLOAD, accent, Some(&tip));
        get.then(|| Act::Download(vec![m]))
      }
      None if !self.on_disk(m) => {
        let tip = t!("Download");
        let get = glyph(ui, Id::of(("download", m.name)), Icon::CLOUD_DOWNLOAD, accent, Some(&tip));
        get.then(|| Act::Download(vec![m]))
      }
      None if self.chosen_in_use(m) => {
        let (id, tip) = (Id::of(("in-use", m.name)), t!("In Use"));
        let draw = move |f: &mut Frame, r: Rect| icons::draw(f, r, Icon::CHECK_CIRCLE, accent);
        let s = Style::new().w(px(GLYPH)).h(px(GLYPH)).center().hit();
        ui.help(tip.as_str()).with_id(id).row(s, |ui| icons::glyph(ui, id, draw));
        ui.a11y_label(&tip).a11y(id, Role::StaticText);
        None
      }
      None => {
        let (id, tip) = (Id::of(("use", m.name)), t!("Use"));
        let used = glyph(ui, id, Icon::CIRCLE, look.dim, Some(&tip));
        used.then_some(Act::Use(m))
      }
    }
  }

  /// A fold's row: what it holds and how many, a chevron where the rows have ⋯; a click opens or
  /// closes it, and selects nothing.
  fn fold_line(
    &self,
    ui: &mut Ui,
    look: Look,
    fold: Fold,
    them: &[&'static ModelInfo],
    open: bool,
    lang: &str,
  ) -> Option<Act> {
    let (n, name) = (them.len(), language_name(lang));
    let (title, mut caption) = match fold {
      Fold::Tiny => {
        ("TinyASR".to_owned(), tn!("{n} more, not measured yet", "{n} more, not measured yet", n))
      }
      Fold::Other if lang.is_empty() => (
        t!("Other models").to_string(),
        tn!("{n} more, not measured yet", "{n} more, not measured yet", n),
      ),
      Fold::Other => (
        t!("Other models").to_string(),
        tn!("{n} more, not measured in {lang}", "{n} more, not measured in {lang}", n, lang = name),
      ),
      Fold::Poor => (t!("Too many errors in {lang}", lang = name), tn!("{n} more", "{n} more", n)),
    };
    let here = them.iter().filter(|m| self.on_disk(m)).count();
    if here > 0 {
      caption = format!("{caption} · {}", tn!("{n} on disk", "{n} on disk", here));
    }

    let id = Id::of(("fold", fold as u8));
    let mut shown = open;
    let b = ui.disclosure_behavior(id, &mut shown);
    let line = Style::new().w(grow()).h(grow()).pads([0.0, ROW_X, 0.0, ROW_X]).gap(8.0).hit();
    ui.control(&b).row(line.align(Align::Start, Align::Center), |ui| {
      ui.col(Style::new().w(grow()).gap(2.0).clip(), |ui| {
        ui.text(&title, look.label.line_limit(1));
        ui.text(&caption, look.caption.line_limit(1));
      });
      let icon = if open { CHEVRON_DOWN } else { Icon::CHEVRON_RIGHT };
      let slot = Style::new().w(px(GLYPH)).center();
      ui.col(slot, |ui| ui.icon(icon.stroke(2.0), 13.0, look.dim));
    });
    b.clicked.then_some(Act::Fold(fold))
  }

  /// `5 models on disk · 4.2 GB`, Add Model…, and the cache's folder in the file manager; Add
  /// Model's popover over its link.
  fn models_foot(&mut self, ui: &mut Ui) -> Option<Act> {
    let t = ui.theme();
    let small = TextStyle::new(t.font().size(12.0), t.secondary()).line_limit(1);
    let size: u64 = self.found.iter().map(|f| f.0.size).sum();
    let line = match self.found.len() {
      0 => t!("No models on disk").to_string(),
      n => format!("{} · {}", tn!("{n} model on disk", "{n} models on disk", n), size_text(size)),
    };
    let dir = self.hub.root().to_owned();
    let foot = Style::new().w(grow()).pads([6.0, PAGE_X + 2.0, 6.0, PAGE_X + 2.0]).gap(14.0);
    ui.row(foot.align(Align::Start, Align::Center), |ui| {
      // Cut short in a narrow window: whole on hover.
      let count = Style::new().w(grow()).min_w(0.0);
      ui.row(count, |ui| ui.help(&line).id("models-on-disk").text(&line, small));
      if ui.id(ADD).link(t!("Add Model…").as_str()).clicked {
        self.models.adding = !self.models.adding;
      }

      let show = t!("Show in {app}", app = open::file_manager());
      let ui = ui.help(&paths::display(&dir)).disabled(!dir.is_dir());
      if ui.id("models-folder").link(show.as_str()).clicked {
        self.shell.reveal(&dir);
      }
    });
    self.add_model(ui)
  }

  /// Add Model's popover over its link: a field for a Hugging Face link and Check, which says
  /// "Checking…" while wavo reads the link; under them, in a room of its own height, what to
  /// paste until the link typed is checked, then each file it holds, or why it could not be
  /// checked.
  fn add_model(&mut self, ui: &mut Ui) -> Option<Act> {
    let t = ui.theme();
    let typed = self.models.link.trim().to_owned();
    // The check of the link typed: one of another link isn't its.
    let check = self.shell.check_state().filter(|c| c.link() == typed);
    let checking = matches!(check, Some(Check::Running(_)));
    let (mut open, mut cancelled, mut act) = (self.models.adding, false, None);
    let mut field = std::mem::take(&mut self.models.link);
    let this = &*self;
    ui.popover(Id::of(ADD), &mut open, |ui| {
      ui.col(Style::new().w(px(ADD_W)).gap(10.0), |ui| {
        ui.text(t!("Add a Model from Hugging Face"), TextStyle::new(t.bold(), t.text()));
        let row = Style::new().w(grow()).gap(8.0).align(Align::Start, Align::Center);
        ui.row(row, |ui| {
          let link = ui.col(Style::new().w(grow()).min_w(0.0), |ui| {
            ui.autofocus().id(LINK).text_field(&mut field, "huggingface.co/owner/repo")
          });
          cancelled = link.inner.cancelled;
          // As wide as its longest label: the field stays as it is while it checks.
          let labels = [t!("Check"), t!("Checking…")];
          let font = TextStyle::new(t.font(), t.text());
          let w = labels.iter().map(|l| ui.measure(l.as_str(), font)).fold(0.0, f32::max);
          let slot = Style::new().w(px((w + 2.0 * t.button_padding(ControlSize::Regular)).ceil()));
          let off = checking || field.trim().is_empty();
          ui.row(slot.align(Align::End, Align::Center), |ui| {
            let label = labels[usize::from(checking)].as_str();
            let clicked = ui.disabled(off).id(CHECK).button(label).clicked;
            if (clicked || link.inner.submitted) && !off {
              act = Some(Act::Check);
            }
          });
        });
        let room = Style::new().w(grow()).h(px(FOUND_H));
        ui.id("found-files").scroll_area(room, |ui| {
          ui.col(Style::new().w(grow()).gap(10.0), |ui| {
            act = this.found_files(ui, check.as_ref()).or(act.take());
          });
        });
      });
    });
    self.models.link = field;
    // Escape in the field: the popover leaves it to the field.
    self.models.adding = open && !cancelled;
    act
  }

  /// Add Model's room under the field: what to paste until the link typed is checked; then each
  /// file the link holds, or why it could not be checked.
  fn found_files(&self, ui: &mut Ui, check: Option<&Check>) -> Option<Act> {
    let t = ui.theme();
    let note = TextStyle::new(t.font().size(12.0), t.secondary());
    match check {
      Some(Check::Found(_, files)) => {
        // The buttons' slot as wide as its longest label: the text beside it never moves.
        let labels = [t!("Download"), t!("Stop"), t!("Retry"), t!("Use"), t!("In Use")];
        let font = TextStyle::new(t.small(), t.text());
        let w = labels.iter().map(|l| ui.measure(l.as_str(), font)).fold(0.0, f32::max);
        let slot = (w + 2.0 * t.button_padding(ControlSize::Small)).ceil();
        let mut act = None;
        for c in files {
          act = self.found_file(ui, c, slot).or(act);
        }

        act
      }
      Some(Check::Failed(_, why)) => {
        let s = note.color(t.danger()).line_limit(5);
        ui.help(why).id("model-check-error").text(why, s);
        None
      }
      _ => {
        let tip = t!(
          "Paste a link to a model on Hugging Face, or to one of its files: a fine-tune of a model \
           Wavo runs, for one."
        );
        ui.id("add-model-tip").text(tip, note);
        ui.text(
          t!("Wavo reads each file’s header first, and downloads only the one you pick."),
          note,
        );
        None
      }
    }
  }

  /// A file Add Model found: its name; what it is and its size, or why Wavo can't run it, or how
  /// its download goes; and its button in a slot `slot` wide: Download, Stop while it downloads,
  /// Retry after a failure, Use once on disk, In Use. The speech detector and the speaker model
  /// say they are meetings', which download them, and have none.
  fn found_file(&self, ui: &mut Ui, c: &Candidate, slot: f32) -> Option<Act> {
    let t = ui.theme();
    let id = Id::of(("found", c.file.as_str()));
    let model = c.model.as_ref().ok().copied();
    let meetings = model.is_some_and(|m| m.vad() || m.diarization());
    let state = model.filter(|m| !self.on_disk(m)).and_then(|m| self.shell.download_state(m.name));
    let (what, red) = match (&c.model, &state) {
      (Err(e), _) => (t!("Wavo can’t run it: {e}", e), false),
      (Ok(_), _) if meetings => {
        (t!("For meetings: Wavo downloads it when a meeting needs it.").to_string(), false)
      }
      (Ok(_), Some(Download::Running { done, total, rate })) => {
        (progress_text(*done, *total, *rate), false)
      }
      (Ok(_), Some(Download::Preparing)) => {
        (t!("Preparing for the Neural Engine…").to_string(), false)
      }
      (Ok(_), Some(Download::Failed(e))) => (t!("Could not download: {e}", e), true),
      (Ok(m), None) => (self.found_what(m, c.size), false),
    };
    let small = TextStyle::new(t.font().size(12.0), if red { t.danger() } else { t.secondary() });
    let mut act = None;
    let row = Style::new().w(grow()).gap(10.0).align(Align::Start, Align::Center);
    ui.with_id(id).row(row, |ui| {
      ui.col(Style::new().w(grow()).min_w(0.0).gap(2.0), |ui| {
        ui.with_id(id.key("file")).text(&c.file, TextStyle::new(t.font(), t.text()).line_limit(1));
        ui.help(&what).with_id(id.key("what")).text(&what, small.line_limit(3));
      });
      let Some(m) = model.filter(|_| !meetings) else { return };
      let (label, does) = match &state {
        _ if self.on_disk(m) && self.chosen_in_use(m) => (t!("In Use"), None),
        _ if self.on_disk(m) => (t!("Use"), Some(Act::Use(m))),
        Some(Download::Running { .. } | Download::Preparing) => {
          (t!("Stop"), Some(Act::Stop(vec![m])))
        }
        Some(Download::Failed(_)) => (t!("Retry"), Some(Act::Download(vec![m]))),
        None => (t!("Download"), Some(Act::Download(vec![m]))),
      };
      let s = Style::new().w(px(slot)).align(Align::End, Align::Center);
      ui.row(s, |ui| {
        let ui = ui.control_size(ControlSize::Small).disabled(does.is_none());
        if ui.with_id(id.key("act")).button(label.as_str()).clicked {
          act = does;
        }
      });
    });
    act
  }

  /// What a model Add Model found is, and its `size`: the model of Wavo's it is based on (a
  /// custom one's), its languages, and what it does beyond text: `Based on GigaAM v4 · Russian
  /// and English · 255 MB · word times, hotwords, ANE`.
  fn found_what(&self, m: &ModelInfo, size: u64) -> String {
    let kind = if m.custom() { custom_kind(m) } else { pretty(m) };
    let mut does = Vec::new();
    if !m.punctuated {
      does.push(t!("lowercase, no punctuation").to_string());
    }

    if m.word_times() {
      // Translators: what a speech model does beyond text: a time for each word.
      does.push(t!("word times").to_string());
    }

    if m.hotwords() {
      // Translators: what a speech model does beyond text: words it is told to listen for.
      does.push(t!("hotwords").to_string());
    }

    if self.shell.has_neural_engine() && m.neural_engine() {
      does.push("ANE".into());
    }

    let mut parts = vec![kind, model_languages(m), size_text(size)];
    if !does.is_empty() {
      parts.push(does.join(", "));
    }

    // A wrapped line ends with the dot rather than starting with it.
    parts.join("\u{a0}· ")
  }

  /// Why the model on disk can't go: it dictates, or a dictation still runs on it.
  fn kept(&self, m: &ModelInfo) -> Option<Localized> {
    match () {
      _ if self.dictates(m) => Some(t!("In use: choose another model first")),
      _ if self.busy(m) => Some(t!("In use until the dictation ends")),
      _ => None,
    }
  }

  /// A model's menu, its ⋯'s and its row's: what its icon doesn't do. Show in Finder, Model
  /// Page (a custom model's Show on Hugging Face, its repository); Delete…, off with the reason
  /// over it while in use; not on disk, Model Page alone.
  fn model_menu(&self, m: &'static ModelInfo) -> Menu<Act> {
    let page = if m.custom() { t!("Show on Hugging Face") } else { t!("Model Page") };
    let card = Item::button(Act::Card(m), page.as_str());
    if !self.on_disk(m) {
      return Menu::new(vec![card]);
    }

    let show = t!("Show in {app}", app = open::file_manager());
    let mut items = vec![Item::button(Act::Reveal(m), &show), card, Item::Divider];
    let kept = self.kept(m);
    if let Some(why) = &kept {
      items.push(Item::section(why.as_str()));
    }

    let delete = Item::button(Act::Delete(vec![m]), t!("Delete…").as_str());
    items.push(delete.role(ButtonRole::Destructive).enabled(kept.is_none()));
    Menu::new(items)
  }

  /// The menu of several selected: download those not on disk, stop those downloading, delete
  /// those on disk but the ones in use.
  fn models_menu(&self, them: &[&'static ModelInfo]) -> Menu<Act> {
    let state = |m: &ModelInfo| self.shell.download_state(m.name);
    let (here, away): (Vec<&'static ModelInfo>, Vec<_>) =
      them.iter().copied().partition(|m| self.on_disk(m));
    let (get, stop): (Vec<&'static ModelInfo>, Vec<_>) =
      away.into_iter().partition(|m| matches!(state(m), None | Some(Download::Failed(_))));
    let mut items = Vec::new();
    if !get.is_empty() {
      let label = tn!("Download {n} Model", "Download {n} Models", get.len());
      items.push(Item::button(Act::Download(get), &label));
    }

    if !stop.is_empty() {
      let label = tn!("Stop {n} Download", "Stop {n} Downloads", stop.len());
      items.push(Item::button(Act::Stop(stop), &label));
    }

    if here.is_empty() {
      return Menu::new(items);
    }

    if !items.is_empty() {
      items.push(Item::Divider);
    }

    let gone = here.iter().filter(|m| self.kept(m).is_none()).count();
    let delete = match gone {
      0 => {
        items.push(Item::section(t!("In use: choose another model first").as_str()));
        Item::button(Act::Delete(here), t!("Delete…").as_str()).enabled(false)
      }
      n => Item::button(Act::Delete(here), &tn!("Delete {n} Model…", "Delete {n} Models…", n)),
    };
    items.push(delete.role(ButtonRole::Destructive));
    Menu::new(items)
  }

  fn model_act(&mut self, act: Option<Act>, lang: &'static str) {
    match act {
      Some(Act::Use(m)) => self.use_model(m.name),
      Some(Act::Check) => {
        let link = self.models.link.trim().to_owned();
        info!("settings: check {link}");
        self.shell.check(link);
      }
      Some(Act::Download(them)) => {
        for m in them {
          info!("settings: download {}", m.name);
          self.shell.download(m);
          if m.custom() && !self.models.added.iter().any(|x| x.name == m.name) {
            self.models.added.push(m);
            self.models.reveal = Some(m.name);
          }
        }
      }
      Some(Act::Stop(them)) => {
        for m in them {
          self.shell.cancel_download(m.name);
        }
      }
      Some(Act::Reveal(m)) => {
        if let Some(f) = self.found.iter().find(|f| f.0.name == m.name) {
          self.shell.reveal(&f.1);
        }
      }
      Some(Act::Card(m)) => self.shell.open_url(m.card),
      Some(Act::Delete(them)) => self.ask_delete_models(them),
      Some(Act::Fold(f)) => {
        let open = self.models.open.entry((f, lang)).or_default();
        *open = !*open;
      }
      None => {}
    }
  }

  /// Asks about deleting `models`, but those [in use](Self::in_use), which stay and are named.
  fn ask_delete_models(&mut self, models: Vec<&'static ModelInfo>) {
    let (kept, models): (Vec<&ModelInfo>, Vec<_>) =
      models.into_iter().partition(|m| self.in_use(m));
    let size = size_text(models.iter().map(|m| m.size).sum());
    let (title, mut message) = match &models[..] {
      [] => return,
      [m] => (
        t!("Delete {model}?", model = pretty(m)),
        t!("It frees {size} on this computer. You can download it again.", size),
      ),
      _ => (
        tn!("Delete {n} model?", "Delete {n} models?", models.len()),
        t!("They free {size} on this computer. You can download them again.", size),
      ),
    };
    let kept = match &kept[..] {
      [] => None,
      [m] => Some(t!("{model} is in use and stays.", model = pretty(m))),
      [rest @ .., last] => {
        let names: Vec<String> = rest.iter().map(|m| pretty(m)).collect();
        let (models, last) = (names.join(", "), pretty(last));
        Some(t!("{models} and {last} are in use and stay.", models, last))
      }
    };
    if let Some(kept) = kept {
      message = format!("{message} {kept}");
    }

    self.ask = Some(Ask { title, message, delete: Delete::Models(models) });
  }
}

/// A small triangle after a model's name, in `ink`, that it writes lowercase without
/// punctuation: said on its hover and to assistive technology.
fn plain_mark(ui: &mut Ui, id: Id, ink: Color) {
  let tip = t!("Writes in lowercase, without punctuation");
  let draw = move |f: &mut Frame, r: Rect| Icon::WARNING.draw(f, r, ink);
  ui.help(tip.as_str()).with_id(id).canvas(Style::new().w(px(13.0)).h(px(13.0)).hit(), draw);
  ui.a11y_label(&tip).a11y(id, Role::StaticText);
}

/// The model's speed, [times] and a bolt, in the secondary colour at the right of a slot
/// [Look::speed] wide, so the bolts line up from row to row; empty for a model not measured;
/// what it means on hover and for assistive technology.
fn speed(ui: &mut Ui, m: &ModelInfo, look: Look) {
  let (t, ink) = (ui.theme(), look.dim);
  let s = TextStyle::new(t.small(), ink).nowrap();
  let slot = Style::new().w(px(look.speed)).h(px(16.0)).gap(4.0).align(Align::End, Align::Center);
  let (Some(x), Some(text)) = (m.speed(), speed_text(m)) else {
    ui.row(slot, |_| {});
    return;
  };

  let (id, times) = (Id::of(("speed", m.name)), times(x));
  ui.help(&text).with_id(id).row(slot.hit(), |ui| {
    ui.text(&times, s);
    // Its view box 13 square, the bolt 3.6 in from the left.
    let draw =
      move |f: &mut Frame, r: Rect| BOLT.draw(f, Rect::new(r.x - 3.6, r.y, 13.0, 13.0), ink);
    ui.with_id(id.key("bolt")).canvas(Style::new().w(px(7.0)).h(px(13.0)), draw);
  });
  ui.a11y_label(&times).a11y(id, Role::StaticText);
}

/// A download's ring with its stop square, a button: the share done, none while it prepares; in
/// the row's ink on the accent.
fn stop_ring(ui: &mut Ui, look: Look, m: &'static ModelInfo, k: Option<f32>) -> Option<Act> {
  let t = ui.theme();
  let inks = match look.lit {
    true => (look.ink, alpha(look.ink, 0.3)),
    false => (t.accent(), t.line()),
  };
  let tip = t!("Stop the Download");
  let draw = move |f: &mut Frame, r: Rect| ring(f, r, icons::STROKE, k, inks, true);
  let stop = button(ui, Id::of(("stop", m.name)), Some(&tip), draw);
  stop.then(|| Act::Stop(vec![m]))
}

/// A row's icon button: `icon` in the window's one size ([icons::draw]) in `ink`; `tip` its name
/// and its hover, none for the ⋯, named "More": what it is shows.
fn glyph(ui: &mut Ui, id: Id, icon: Icon, ink: Color, tip: Option<&str>) -> bool {
  button(ui, id, tip, move |f: &mut Frame, r: Rect| icons::draw(f, r, icon, ink))
}

/// A button in a box [GLYPH] square, `draw` drawing its glyph ([icons::glyph]) in the middle,
/// fainter while pressed; `tip` its name and its hover, or named "More" with none.
fn button(
  ui: &mut Ui,
  id: Id,
  tip: Option<&str>,
  draw: impl Fn(&mut Frame, Rect) + 'static,
) -> bool {
  let down = ui.pressed(id);
  let label = move |ui: &mut Ui, _: TextStyle| {
    let s = Style::new().w(px(GLYPH)).h(px(GLYPH)).center();
    ui.row(s.opacity(if down { 0.5 } else { 1.0 }), |ui| icons::glyph(ui, id, draw));
  };
  let ui = ui.button_style(&PlainButtonStyle);
  let ui = match tip {
    Some(tip) => ui.help(tip).a11y_label(tip),
    None => ui.a11y_label(&t!("More")),
  };
  ui.with_id(id).button(label).clicked
}

/// A download's ring filling `r`, `width` wide inside it: the track, the share `k` done from the
/// top clockwise (a quarter turning while it has none), and with `stop` a stop square in the
/// middle.
pub(super) fn ring(
  f: &mut Frame,
  r: Rect,
  width: f32,
  k: Option<f32>,
  (ink, track): (Color, Color),
  stop: bool,
) {
  let (cx, cy, rad) = (r.x + r.w / 2.0, r.y + r.h / 2.0, (r.w - width) / 2.0);
  let arc = |from: f32, to: f32| -> Vec<Point> {
    let n = ((to - from) * 40.0).ceil().max(2.0) as usize;
    let at = |i: usize| from + (to - from) * i as f32 / n as f32;
    let point = |a: f32| Point::new(cx + rad * (a * TAU).sin(), cy - rad * (a * TAU).cos());
    (0..=n).map(at).map(point).collect()
  };
  f.quad(Quad::new(r, [0.0; 4]).radius(r.w / 2.0).border(width, track));
  let (from, to) = match k {
    Some(k) => (0.0, k.clamp(0.02, 1.0)),
    None => {
      f.animate();
      let turn = (f.now().as_millis() % 1000) as f32 / 1000.0;
      (turn, turn + 0.25)
    }
  };
  f.polyline(&arc(from, to), width, ink);
  if stop {
    f.rect(Rect::new(cx - 3.0, cy - 3.0, 6.0, 6.0), ink, 1.2);
  }
}

// MARK: Downloads

/// How a model's download goes.
#[derive(Debug, Clone, PartialEq)]
pub enum Download {
  /// Bytes on disk of `total` (a part an earlier pull left counts), and bytes a second once it
  /// has run a while.
  Running { done: u64, total: u64, rate: Option<f64> },
  /// Prepared for the Neural Engine after the download.
  Preparing,
  /// Why it stopped; the next one resumes it.
  Failed(String),
}

struct Job {
  model: &'static ModelInfo,
  state: Download,
  cancel: Arc<AtomicBool>,
}

/// The app's downloads by model name, each on a thread of its own through [Hub::pull_model],
/// which resumes a broken download, or [tiny::pull]; they outlive the window. A custom model's
/// download stopped keeps it listed, as a built-in model's row stays, for its part to resume.
#[derive(Clone, Default)]
pub struct Downloads(Arc<Mutex<HashMap<&'static str, Job>>>, Arc<Mutex<Vec<&'static ModelInfo>>>);

impl Downloads {
  pub fn get(&self, name: &str) -> Option<Download> {
    self.0.lock().unwrap().get(name).map(|j| j.state.clone())
  }

  /// The models downloading, or whose download failed; the custom ones stopped.
  pub fn models(&self) -> Vec<&'static ModelInfo> {
    let stopped = self.1.lock().unwrap().clone();
    self.0.lock().unwrap().values().map(|j| j.model).chain(stopped).collect()
  }

  /// The download whose cancel is `cancel` goes on as `state` (`None` ends it), unless a cancel
  /// forgot it and another may have started.
  fn set(&self, name: &str, cancel: &Arc<AtomicBool>, state: Option<Download>) {
    let mut jobs = self.0.lock().unwrap();
    if !jobs.get(name).is_some_and(|j| Arc::ptr_eq(&j.cancel, cancel)) {
      return;
    }

    match state {
      Some(state) => jobs.get_mut(name).unwrap().state = state,
      None => _ = jobs.remove(name),
    }
  }

  /// Forgets the download or its failure at once; its thread stops before its next chunk and
  /// leaves the part for the next one to resume.
  pub fn cancel(&self, name: &str) {
    let Some(job) = self.0.lock().unwrap().remove(name) else { return };
    job.cancel.store(true, Ordering::Relaxed);
    if job.model.custom() {
      self.1.lock().unwrap().push(job.model);
    }
  }

  /// Downloads `model` into `hub`, unless it downloads already. `changed` runs on its thread as
  /// it goes, at most every 100 ms, and with `true` once it has ended.
  pub fn pull(&self, hub: Hub, model: &'static ModelInfo, changed: impl Fn(bool) + Send + 'static) {
    let cancel = Arc::new(AtomicBool::new(false));
    {
      let mut jobs = self.0.lock().unwrap();
      if jobs.get(model.name).is_some_and(|j| !matches!(j.state, Download::Failed(_))) {
        return;
      }

      let state = Download::Running { done: 0, total: model.size, rate: None };
      jobs.insert(model.name, Job { model, state, cancel: cancel.clone() });
    }

    self.1.lock().unwrap().retain(|m| m.name != model.name);

    let downloads = self.clone();
    let work = move || {
      let (started, mut told, mut from) = (Instant::now(), None::<Instant>, None);
      let mut progress = |done: u64, total: u64, preparing: bool| {
        let state = match preparing {
          true => Download::Preparing,
          false => {
            // This run's speed, once it has run a second: a resumed part does not count.
            let from = *from.get_or_insert(done);
            let secs = started.elapsed().as_secs_f64();
            let rate = (secs >= 1.0 && done > from).then(|| (done - from) as f64 / secs);
            Download::Running { done, total, rate }
          }
        };
        let tell = state == Download::Preparing
          || told.is_none_or(|t: Instant| t.elapsed() >= Duration::from_millis(100));
        downloads.set(model.name, &cancel, Some(state));
        if tell {
          told = Some(Instant::now());
          changed(false);
        }

        match cancel.load(Ordering::Relaxed) {
          true => ControlFlow::Break(()),
          false => ControlFlow::Continue(()),
        }
      };

      // The model as it is, a custom one at the commit Add Model checked.
      let pulled = match tiny::is(model) {
        true => tiny::pull(&hub, model, |done, total| progress(done, total, false)),
        false => {
          let progress = |p: hub::Progress| progress(p.done, p.total, p.preparing.is_some());
          hub.pull_model(model, progress).map_err(anyhow::Error::from)
        }
      };
      match pulled {
        Ok(path) => {
          info!("model {} downloaded: {}", model.name, path.display());
          downloads.set(model.name, &cancel, None);
        }
        Err(_) if cancel.load(Ordering::Relaxed) => {}
        Err(e) => {
          warn!("download {}: {e}", model.name);
          downloads.set(model.name, &cancel, Some(Download::Failed(e.to_string())));
        }
      }

      changed(true);
    };
    std::thread::Builder::new().name("download".into()).spawn(work).expect("spawn a download");
  }
}

// MARK: Add Model

/// A file of a link Add Model checked.
#[derive(Debug, Clone, PartialEq)]
pub struct Candidate {
  /// Its path in the repository: `GigaAM-Tuned-Q8_0.gguf`.
  pub file: String,
  pub size: u64,
  /// The model wavo makes of it, or why wavo doesn't run it.
  pub model: Result<&'static ModelInfo, String>,
}

/// How Add Model's check of a link goes, by the link checked.
#[derive(Debug, Clone, PartialEq)]
pub enum Check {
  Running(String),
  /// The link's GGUF files.
  Found(String, Vec<Candidate>),
  /// Why the link could not be checked, to show.
  Failed(String, String),
}

impl Check {
  pub fn link(&self) -> &str {
    match self {
      Check::Running(link) | Check::Found(link, _) | Check::Failed(link, _) => link,
    }
  }

  /// [Hub::inspect]'s answer for `link`.
  pub fn of(link: String, found: wavo::Result<Vec<hub::Found>>) -> Self {
    match found {
      Ok(found) => {
        let file =
          |f: hub::Found| Candidate { file: f.file, size: f.size, model: f.model.map_err(why) };
        Check::Found(link, found.into_iter().map(file).collect())
      }
      Err(e) => Check::failed(link, e),
    }
  }

  fn failed(link: String, e: wavo::Error) -> Self {
    let why = match e {
      // Not a link, which wavo answers with every model it knows.
      wavo::Error::UnknownModel { .. } => {
        t!("This is not a link to Hugging Face: paste one as huggingface.co/owner/repo.")
          .to_string()
      }
      e => {
        let e = why(e);
        t!("Could not check the link: {e}", e)
      }
    };
    Check::Failed(link, why)
  }
}

/// wavo's message without its kind: `invalid model: ` says less than the line it's on.
pub(super) fn why(e: wavo::Error) -> String {
  match e {
    wavo::Error::Model(why) | wavo::Error::Hub(why) => why,
    e => e.to_string(),
  }
}

// MARK: Transfers

/// How an export or an import goes.
#[derive(Debug, Clone, PartialEq)]
pub enum Transfer<T> {
  /// Bytes done of `total`, 0 while it starts (the history is copied or read first).
  Running {
    done: u64,
    total: u64,
  },
  Done(T),
  Failed(String),
}

/// The archive and its size.
pub type Export = Transfer<(PathBuf, u64)>;
pub type Import = Transfer<Imported>;

#[cfg(test)]
mod tests {
  use super::*;

  /// A custom model's download stopped keeps it listed, its part to resume; a built-in one's row
  /// is there anyway. Downloaded again, it is listed as that download.
  #[test]
  fn a_custom_models_stopped_download_stays_listed() {
    let dir = crate::testing::TempDir::new("models-stopped");
    let hub = Hub::at(dir.path());
    crate::testing::custom(&hub, "org/repo", "a.gguf", &crate::testing::tiny_gguf());
    let custom = hub.lookup("org/repo/a.gguf").unwrap();
    let downloads = Downloads::default();
    for m in [custom, hub::lookup("parakeet-v3").unwrap()] {
      let state = Download::Running { done: 0, total: m.size, rate: None };
      downloads.0.lock().unwrap().insert(m.name, Job { model: m, state, cancel: Arc::default() });
      downloads.cancel(m.name);
    }

    let names = |d: &Downloads| d.models().iter().map(|m| m.name).collect::<Vec<_>>();
    assert_eq!(names(&downloads), [custom.name]);
    assert_eq!(downloads.get(custom.name), None);
    // On disk already: no network.
    downloads.pull(hub.clone().prepare(false), custom, |_| ());
    let t = std::time::Instant::now();
    while downloads.get(custom.name).is_some() && t.elapsed() < Duration::from_secs(10) {
      std::thread::sleep(Duration::from_millis(1));
    }

    assert_eq!(names(&downloads), Vec::<&str>::new(), "on disk now");
  }

  #[test]
  fn names_read_as_words() {
    let name = |n: &str| pretty(hub::lookup(n).unwrap());
    assert_eq!(name("parakeet-v3"), "Parakeet v3");
    assert_eq!(name("whisper-turbo"), "Whisper Turbo");
    assert_eq!(name("gigaam-v3-ctc"), "GigaAM v3 CTC");
    assert_eq!(name("breeze-asr-25"), "Breeze ASR 25");
    assert_eq!(name("whisper-tiny.en"), "Whisper Tiny.en");
    assert_eq!(name("whisper-large-v3"), "Whisper Large v3");
    assert_eq!(name("qwen3-asr-0.6b"), "Qwen3-ASR 0.6B");
    assert_eq!(name("cohere-v2-nano"), "Cohere v2 Nano");
    assert_eq!(
      ["Dev-Q8_0.gguf", "sub/Dev.GGUF", "Dev"].map(file_title),
      ["Dev-Q8_0", "Dev", "Dev"]
    );
  }

  /// The recommended model first, the measured ones by their errors, then the rest, those made
  /// for the language alone first.
  #[test]
  fn a_language_lists_its_pick_then_its_own_models_first() {
    let order = |lang: &str| {
      let best = recommended(lang).map(|m| m.name);
      let mut models: Vec<&ModelInfo> =
        hub::MODELS.iter().filter(|m| m.langs.contains(&lang)).collect();
      models.sort_by_key(|m| rank(lang, best, m));
      models.into_iter().map(|m| m.name).collect::<Vec<_>>()
    };
    assert_eq!(order("he")[..3], ["parakeet-he", "whisper-turbo-he", "whisper-turbo"]);
    let en = ["parakeet-v2", "qwen3-asr-1.7b", "cohere-v2", "cohere-v2-nano", RECOMMENDED];
    assert_eq!(order("en")[..6], [&en[..], &["whisper-large-v3"]].concat());
    let ru =
      ["gigaam-v4", "gigaam-multilingual-v2", "whisper-large-v3", "gigaam-v3", "whisper-turbo"];
    assert_eq!(order("ru")[..5], ru);

    // On a tie, the one made for the language alone first, wherever it is in wavo's table.
    let all = *hub::lookup("whisper-turbo").unwrap();
    let mut he = all;
    he.langs = &["he"];
    let mut tie = [&all, &he];
    tie.sort_by_key(|m| rank("he", None, m));
    assert_eq!(tie.map(|m| m.langs.len() == 1), [true, false]);
  }

  /// The fast model with the fewest errors, the fastest of those near it, or a far faster one a
  /// little further; a slow one only when far better; never one with too many errors.
  #[test]
  fn the_recommended_model_is_fast_and_accurate() {
    let cases = [
      ("ru", "gigaam-v4"),
      ("en", "parakeet-v2"),
      ("sv", "parakeet-ultra"),
      ("el", "cohere-v2"),
      ("he", "parakeet-he"),
    ];
    for (lang, name) in cases {
      assert_eq!(recommended(lang).map(|m| m.name), Some(name), "{lang}");
    }

    assert_eq!(recommended(""), None);

    // With none measured, whisper-turbo where it takes the language.
    let pick = |lang: &str| best_for(lang).map(|p| p.0);
    assert_eq!(
      (pick(""), pick("ru"), pick("sq"), pick("xx")),
      (Some(RECOMMENDED), Some("gigaam-v4"), Some("whisper-turbo"), None)
    );
    let sq = best_for("sq").unwrap().1;
    assert_eq!(sq, "No accuracy data for Albanian yet: the best general model");
    assert_eq!(recommended("sq"), None, "none measured");
    for lang in ["bn", "ta"] {
      assert_eq!(pick(lang), None, "{lang}: none usable");
      assert!(none_usable(lang), "{lang}");
      assert!(hub::lookup("whisper-turbo").unwrap().wer(lang).is_some_and(|x| x > USABLE));
    }

    assert!(!none_usable("sq") && !none_usable("ru") && !none_usable(""));
    for (_, lang) in &languages() {
      assert!(recommended(lang).is_none_or(|m| m.wer(lang).unwrap() <= USABLE), "{lang}");
    }
  }

  /// WER to a decimal under 10 (rounded first), in words or characters; the speed's words, the
  /// baseline by its name; an unpunctuated model recommended nowhere.
  #[test]
  fn models_say_their_errors_and_speed() {
    let m = |name: &str| hub::lookup(name).unwrap();
    assert_eq!(wer_text("ru", m("gigaam-v3")).as_deref(), Some("WER 4.5%"));
    assert_eq!(wer_text("el", m("parakeet-ultra")).as_deref(), Some("WER 32%"));
    assert_eq!(wer_text("", m("parakeet-ultra")), None, "all languages");
    assert_eq!([9.94, 9.96, 31.6].map(figure), ["9.9", "10", "32"]);
    let per = |lang: &str| errors_per(lang).as_str().trim_start_matches("Errors per 100 ");
    assert_eq!(["zh", "yue", "ja", "th"].map(per), ["characters"; 4]);
    assert_eq!(["en", "ru", "ko", ""].map(per), ["words"; 4]);
    for (_, lang) in &languages() {
      let plain = recommended(lang).filter(|m| !m.punctuated).map(|m| m.name);
      assert_eq!(plain, None, "{lang}");
    }

    assert_eq!([22.1, 9.96, 8.5, 0.9].map(times), ["22×", "10×", "8.5×", "0.9×"]);
    let speed = |name| speed_text(m(name)).unwrap();
    assert_eq!(speed("gigaam-v3"), "13× faster than Whisper Turbo");
    assert_eq!(speed("whisper-turbo"), "The speed baseline (1.0×)");
    assert_eq!(speed("whisper-turbo-he"), "As fast as Whisper Turbo");
    assert_eq!(speed("whisper-medium"), "0.9× the speed of Whisper Turbo");
    let mut unmeasured = *m("whisper-tiny");
    unmeasured.name = "unmeasured";
    assert_eq!(speed_text(&unmeasured), None);
  }
}
