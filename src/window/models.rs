// Copyright (c) vladkens | MIT License | https://github.com/vladkens/wavo-app

//! Settings › Models, as macOS's Spoken Content voices: the models on this computer, then the ones
//! to download for the language, each row ending in ✓ (in use), a cloud (download) or a ring with
//! a stop square while it downloads. A click uses a model, a right-click deletes it. Also the
//! downloads themselves, and which model transcribes ([Pick]).

use std::collections::HashMap;
use std::f32::consts::TAU;
use std::ops::ControlFlow;
use std::path::PathBuf;
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{Arc, Mutex};
use std::time::{Duration, Instant};

use nimbo::a11y::Role;
use nimbo::{
  Color, ControlSize, FormRow, FormStyle, Frame, Icon, Id, Item, Localized, Menu, Point, Rect,
  Style, TextStyle, Tone, Ui, grow, px, t,
};
use tracing::{info, warn};
use wavo::hub::{self, Hub, ModelInfo};

use super::{Ask, Delete, PAGE_X, Tab, Wavo};
use crate::engine;
use crate::session::label;
use crate::settings::language_name;
use crate::transfer::Imported;

/// The model recommended with all languages.
pub(super) const RECOMMENDED: &str = "parakeet-ultra";
/// A cloud with an arrow down, as SF Symbols' icloud.and.arrow.down.
const CLOUD: Icon = Icon::new(concat!(
  "M8.4 15H6.6a4.2 4.2 0 0 1 0-8.4h.84a5.4 5.4 0 0 1 10.44 1.08 3.6 3.6 0 0 1 .12 7.32H15.6",
  "M12 9.6v10.2M9.12 16.92 12 19.8l2.88-2.88"
))
.symbol("icloud.and.arrow.down");

/// A downloaded model: wavo's, and its file.
pub type Found = (&'static ModelInfo, PathBuf);

/// `Parakeet v3`, `Whisper Large v3`, `GigaAM v3 CTC`: a model's name to read.
pub fn pretty(m: &ModelInfo) -> String {
  let rest = m.name.split('-').skip(1).map(|w| match w {
    "ctc" | "rnnt" | "e2e" | "he" | "uk" | "en" | "asr" => w.to_uppercase(),
    w if w.chars().all(char::is_alphabetic) => {
      let mut c = w.chars();
      c.next().map_or_else(String::new, |f| f.to_uppercase().chain(c).collect())
    }
    w => w.to_owned(),
  });
  let words: Vec<String> = std::iter::once(m.family.to_owned()).chain(rest).collect();
  words.join(" ")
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

/// `311 MB / 740 MB`.
fn done_text(done: u64, total: u64) -> String {
  format!("{} / {}", size_text(done), size_text(total))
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
    match hub.resolve(query) {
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

/// The most errors in 100 words a model may make in a language and still be usable in it: with
/// more, a person fixes about every fourth word and would rather type.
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

/// The model recommended for `lang`, [RECOMMENDED] with all languages.
fn best_for(lang: &str) -> Option<&'static str> {
  match lang {
    "" => Some(RECOMMENDED),
    _ => recommended(lang).map(|m| m.name),
  }
}

/// What wavo says of the languages of its models, to translate: [model_languages].
const MODEL_LANGUAGES: [Localized; 11] = [
  // Translators: the languages a speech model knows.
  t!("100 languages"),
  t!("21 languages"),
  t!("25 European languages"),
  t!("99 languages"),
  t!("English"),
  t!("Hebrew"),
  t!("Russian"),
  t!("Russian and English"),
  t!("Russian, English, Kazakh, Kyrgyz and Uzbek"),
  t!("Taiwanese Mandarin and English"),
  t!("Ukrainian and English"),
];

/// The languages `m` knows as wavo says them, in the app's language.
pub(super) fn model_languages(m: &ModelInfo) -> &'static str {
  let known = MODEL_LANGUAGES.iter().find(|l| l.key() == m.languages);
  known.map_or(m.languages, |l| l.as_str())
}

/// `25 languages · 740 MB · 94.5% accurate · slower`: what the model knows, its size, its
/// accuracy in `lang`, and how slow it is when it is.
fn caption(lang: &str, m: &ModelInfo) -> String {
  let mut parts = vec![model_languages(m).to_owned(), size_text(m.size)];
  if let Some(wer) = m.wer(lang) {
    let accurate = format!("{:.1}", (100.0 - wer).max(0.0));
    parts.push(t!("{accurate}% accurate", accurate));
  }

  if !m.punctuated {
    parts.push(t!("no punctuation").to_string());
  }

  match m.speed() {
    Some(x) if x < 1.0 => parts.push(t!("slow").to_string()),
    Some(x) if x < FAST => parts.push(t!("slower").to_string()),
    _ => {}
  }

  parts.join(" · ")
}

// MARK: Page

/// What a model's row ends in.
enum End {
  None,
  InUse,
  Download,
  /// Downloading, the share done.
  Ring(Option<f32>),
}

impl Wavo {
  /// The language the models are measured in: the one set, else English.
  fn measured_in(&self) -> String {
    let lang = self.settings.engine_language().filter(|_| !self.settings.follows_keyboard());
    lang.unwrap_or_else(|| "en".to_owned())
  }

  pub(super) fn models(&mut self, ui: &mut Ui) {
    let fs = FormStyle::plates(&ui.theme());
    let fs = fs.with_row(fs.row().hit()).with_caption(fs.caption().line_limit(1));
    // A section's title as the mockup's: small, semibold, grey.
    let t = ui.theme();
    let head = TextStyle::new(t.small().weight(nimbo::Weight::Semibold), t.secondary());
    let fs = fs.with_head(head.line_limit(1)).with_head_pad([14.0, 12.0, 6.0, 12.0]);
    let lang = self.measured_in();
    let fit = match self.settings.engine_language() {
      Some(l) if !self.settings.follows_keyboard() => l,
      _ => String::new(),
    };
    let best = best_for(&fit);
    let on_disk = |m: &ModelInfo| self.found.iter().any(|f| f.0.name == m.name);
    let mut here: Vec<&'static ModelInfo> = self.found.iter().map(|f| f.0).collect();
    here.sort_by_key(|m| (!self.dictates(m), rank(&lang, best, m)));
    let chosen = self.chosen();
    let busy = |m: &ModelInfo| self.shell.download_state(m.name).is_some();
    let kept = |m: &ModelInfo| busy(m) || chosen == Some(m.name);
    let takes = |m: &ModelInfo| fit.is_empty() || m.langs.contains(&fit.as_str());
    let plain = |m: &ModelInfo| match fit.as_str() {
      "" => m.langs.iter().any(|l| plain_fits(l, m)),
      l => plain_fits(l, m),
    };
    let offered =
      |m: &ModelInfo| kept(m) || (takes(m) && (m.punctuated || plain(m)) && !unusable(&fit, m));
    let mut there: Vec<&'static ModelInfo> =
      engine::models().filter(|m| !on_disk(m) && offered(m)).collect();
    there.sort_by_key(|m| rank(&fit, best, m));

    let mut act = None;
    let page = Style::new().w(grow()).pads([6.0, PAGE_X, 18.0, PAGE_X]).gap(6.0);
    ui.id(("page", Tab::Models as u8)).form_scroll(&fs, Style::new().grow(), |ui| {
      ui.col(page, |ui| {
        if let Some(note) = self.model_note() {
          ui.text(note, fs.caption().line_limit(3).color(t.warning()));
        }

        if !here.is_empty() {
          ui.form_section(&fs, t!("On this computer"), |ui| {
            for &m in &here {
              let end = if self.dictates(m) { End::InUse } else { End::None };
              let text = caption(&lang, m);
              if let Some(a) = self.model_line(ui, &fs, m, best == Some(m.name), &text, end) {
                act = Some(a);
              }
            }
          });
        }

        if !there.is_empty() {
          ui.form_section(&fs, t!("Available"), |ui| {
            for &m in &there {
              let (end, text) = self.remote(&lang, m);
              if let Some(a) = self.model_line(ui, &fs, m, best == Some(m.name), &text, end) {
                act = Some(a);
              }
            }
          });
        }

        let foot = TextStyle::new(t.font().size(11.5), t.secondary());
        let note = t!(
          "Click a model to use it; right-click to delete. Accuracy is for {lang}.",
          lang = language_name(&lang)
        );
        ui.col(Style::new().w(grow()).pads([6.0, 14.0, 0.0, 14.0]), |ui| ui.text(note, foot));
      });
    });

    match act {
      Some(Act::Use(m)) if on_disk(m) => self.use_model(m.name),
      Some(Act::Use(m)) => {
        info!("settings: download and use {}", m.name);
        self.shell.download(m);
        self.use_model(m.name);
      }
      Some(Act::Cancel(m)) => self.shell.cancel_download(m.name),
      Some(Act::Delete(m)) => self.ask_delete_model(m),
      None => {}
    }
  }

  /// A model not on disk: its download's state and caption.
  fn remote(&self, lang: &str, m: &ModelInfo) -> (End, String) {
    let when = |text: String| match self.chosen() == Some(m.name) {
      true => t!("{text} · in use when done", text),
      false => text,
    };
    match self.shell.download_state(m.name) {
      Some(Download::Running { done, total, .. }) => {
        let k = done as f32 / total.max(1) as f32;
        (End::Ring(Some(k)), when(done_text(done, total)))
      }
      Some(Download::Preparing) => {
        (End::Ring(None), when(t!("Preparing for the Neural Engine…").to_string()))
      }
      Some(Download::Failed(e)) => (End::Download, t!("Could not download: {e}", e)),
      None => (End::Download, caption(lang, m)),
    }
  }

  /// A model's row: its name, Recommended, the caption, and its end; what the person did.
  fn model_line(
    &self,
    ui: &mut Ui,
    fs: &FormStyle,
    m: &'static ModelInfo,
    best: bool,
    text: &str,
    end: End,
  ) -> Option<Act> {
    let t = ui.theme();
    let id = Id::of(("model", m.name));
    let name = pretty(m);
    let label = |ui: &mut Ui, s: TextStyle| {
      ui.text(&name, s.line_limit(1));
      if best {
        ui.control_size(ControlSize::Small).badge(t!("Recommended"), Tone::Neutral);
      }
    };
    let mut act = None;
    let row = FormRow::new(label).caption(text);
    let r = ui.with_id(id).form_row(fs, row, |ui| {
      let slot = Style::new().w(px(24.0)).h(px(24.0)).center();
      match end {
        End::None => _ = ui.el(slot),
        End::InUse => {
          ui.a11y_label(&t!("In use"))
            .col(slot, |ui| ui.icon(Icon::CHECK.stroke(2.2), 17.0, t.accent()));
        }
        End::Download => {
          ui.col(slot, |ui| ui.icon(CLOUD.stroke(1.6), 22.0, t.accent()));
        }
        End::Ring(k) => {
          let stop = id.key("stop");
          let ui2 = ui.with_id(stop).help(t!("Stop the download").as_str());
          ui2.col(slot.hit(), |ui| {
            ui.canvas(Style::new().w(px(22.0)).h(px(22.0)), move |f, r| {
              ring(f, r, k, (t.accent(), t.line()), true)
            });
          });
          ui.a11y_label(&t!("Stop the download")).a11y(stop, Role::Button);
          if ui.clicked(stop) {
            act = Some(Act::Cancel(m));
          }
        }
      }
    });
    if r.clicked && act.is_none() {
      act = Some(Act::Use(m));
    }

    let here = self.found.iter().any(|f| f.0.name == m.name);
    let delete = t!("Delete…");
    let menu =
      || Menu::new(vec![Item::button((), delete.as_str()).enabled(here && !self.in_use(m))]);
    if here && ui.context_menu(id, menu).is_some() {
      act = Some(Act::Delete(m));
    }

    act
  }

  fn ask_delete_model(&mut self, m: &'static ModelInfo) {
    let size = size_text(m.size);
    let title = t!("Delete {model}?", model = pretty(m));
    let message = t!("It frees {size} on this computer. You can download it again.", size);
    self.ask = Some(Ask { title, message, delete: Delete::Model(m) });
  }
}

/// What the person did to a model's row.
enum Act {
  Use(&'static ModelInfo),
  Cancel(&'static ModelInfo),
  Delete(&'static ModelInfo),
}

/// A download's ring in `r`: the track, the share `k` done from the top clockwise (a quarter
/// turning while it has none), and with `stop` a stop square in the middle.
pub(super) fn ring(
  f: &mut Frame,
  r: Rect,
  k: Option<f32>,
  (ink, track): (Color, Color),
  stop: bool,
) {
  let (cx, cy, rad) = (r.x + r.w / 2.0, r.y + r.h / 2.0, r.w / 2.0 - 2.0);
  let arc = |from: f32, to: f32| -> Vec<Point> {
    let n = ((to - from) * 40.0).ceil().max(2.0) as usize;
    let at = |i: usize| from + (to - from) * i as f32 / n as f32;
    let point = |a: f32| Point::new(cx + rad * (a * TAU).sin(), cy - rad * (a * TAU).cos());
    (0..=n).map(at).map(point).collect()
  };
  f.polyline(&arc(0.0, 1.0), 2.0, track);
  let (from, to) = match k {
    Some(k) => (0.0, k.clamp(0.02, 1.0)),
    None => {
      f.animate();
      let turn = (f.now().as_millis() % 1000) as f32 / 1000.0;
      (turn, turn + 0.25)
    }
  };
  f.polyline(&arc(from, to), 2.0, ink);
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
  state: Download,
  cancel: Arc<AtomicBool>,
}

/// The app's downloads by model name, each on a thread of its own through [Hub::pull], which
/// resumes a broken download; they outlive the window.
#[derive(Clone, Default)]
pub struct Downloads(Arc<Mutex<HashMap<&'static str, Job>>>);

impl Downloads {
  pub fn get(&self, name: &str) -> Option<Download> {
    self.0.lock().unwrap().get(name).map(|j| j.state.clone())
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
    if let Some(job) = self.0.lock().unwrap().remove(name) {
      job.cancel.store(true, Ordering::Relaxed);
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
      jobs.insert(model.name, Job { state, cancel: cancel.clone() });
    }

    let downloads = self.clone();
    let work = move || {
      let (started, mut told, mut from) = (Instant::now(), None::<Instant>, None);
      let progress = |p: wavo::hub::Progress| {
        let state = match p.preparing {
          Some(_) => Download::Preparing,
          None => {
            // This run's speed, once it has run a second: a resumed part does not count.
            let from = *from.get_or_insert(p.done);
            let secs = started.elapsed().as_secs_f64();
            let rate = (secs >= 1.0 && p.done > from).then(|| (p.done - from) as f64 / secs);
            Download::Running { done: p.done, total: p.total, rate }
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

      match hub.pull(model.name, progress) {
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

  #[test]
  fn names_read_as_words() {
    let name = |n: &str| pretty(hub::lookup(n).unwrap());
    assert_eq!(name("parakeet-v3"), "Parakeet v3");
    assert_eq!(name("whisper-turbo"), "Whisper Turbo");
    assert_eq!(name("gigaam-v3-ctc"), "GigaAM v3 CTC");
  }
}
