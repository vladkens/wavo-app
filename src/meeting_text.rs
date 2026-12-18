// Copyright (c) vladkens | MIT License | https://github.com/vladkens/wavo-app

//! A meeting's transcript from its manifest and its tracks' words: the echo of "Them" dropped from
//! "Me", the dictations, each track's utterances in order of their start ("Them"'s by voice), the
//! microphone's pauses, the sleeps and the stretches without a microphone; then the Markdown.

use std::time::Duration;

use nimbo::t;

use crate::engine::{Turn, Word};
use crate::history::local_time;
use crate::meeting::{Dictation, Manifest, Side};
use crate::menu;

/// A word of "Me" repeats one of "Them" from this long before it…
const ECHO_BEFORE_MS: u64 = 300;
/// …to this long after it.
const ECHO_AFTER_MS: u64 = 1000;
/// A run of this many words or more is an echo: a single "yes" said back stays.
const ECHO_RUN: usize = 2;
/// A dictation's span takes the words of "Me" this far around it.
const DICTATION_MARGIN_MS: u64 = 300;
/// A pause this long ends an utterance…
const PAUSE_MS: u64 = 2000;
/// …and past this long, a sentence's end.
const LONG_MS: u64 = 60_000;
/// No microphone for longer than this is a line of its own.
const NO_MIC_MS: u64 = 5000;
/// A voice that speaks less than this in all, and less than [STRAY_SHARE] of "Them", is the
/// diarizer's slip, not someone: a word split off another's turn ("Can you hear" / "me? Yup").
/// wavo's rule, which drops them itself from 0.10.0; a meeting's turns from before keep them.
const STRAY_MS: u64 = 5000;
const STRAY_SHARE: f64 = 0.02;

/// The settings the transcript follows.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct Options {
  /// Drop the echo of "Them" from "Me".
  pub echo: bool,
  /// A dictation is an utterance of its own, its text as pasted; else its words go.
  pub dictations: bool,
  /// "Them" by voice, from the diarizer's turns.
  pub speakers: bool,
}

/// An utterance or a line of the transcript; times on the meeting's clock.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum Part {
  Said {
    side: Side,
    /// The voice of "Them" as the diarizer numbered it; `None` for "Me" and without turns.
    speaker: Option<u32>,
    start_ms: u64,
    /// Its last word's end: how long the speaker speaks in it.
    end_ms: u64,
    text: String,
    dictation: Option<Mark>,
  },
  Paused {
    from_ms: u64,
    to_ms: u64,
  },
  /// The computer slept from `from` to `to`, Unix ms.
  Slept {
    at_ms: u64,
    from: i64,
    to: i64,
  },
  NoMic {
    from_ms: u64,
    to_ms: u64,
  },
}

/// A dictation's: when it was, Unix ms, and the app it went to.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Mark {
  pub at: i64,
  pub app: Option<String>,
}

impl Part {
  pub fn start_ms(&self) -> u64 {
    match self {
      Self::Said { start_ms, .. } => *start_ms,
      Self::Paused { from_ms, .. } | Self::NoMic { from_ms, .. } => *from_ms,
      Self::Slept { at_ms, .. } => *at_ms,
    }
  }
}

/// The transcript's parts in order of their start; "Them"'s words go to the voices of `turns`.
pub fn parts(
  manifest: &Manifest,
  me: &[Word],
  them: &[Word],
  turns: &[Turn],
  options: Options,
) -> Vec<Part> {
  let near = |w: &Word, d: &Dictation| {
    w.start_ms + DICTATION_MARGIN_MS >= d.from_ms && w.start_ms < d.to_ms + DICTATION_MARGIN_MS
  };
  let dictation = |w: &Word| manifest.dictations.iter().position(|d| near(w, d));
  let echoed = if options.echo { echo(me, them, &dictation) } else { vec![false; me.len()] };

  let mut parts = Vec::new();
  let mut spans: Vec<Vec<&Word>> = vec![Vec::new(); manifest.dictations.len()];
  let mut own = Vec::new();
  for (w, echoed) in me.iter().zip(echoed) {
    match dictation(w) {
      Some(i) => spans[i].push(w),
      None if !echoed => own.push(w),
      None => {}
    }
  }

  parts.extend(utterances(Side::Me, own.into_iter().map(|w| (w, None))));
  let turns = without_strays(turns);
  parts.extend(utterances(Side::Them, them.iter().map(|w| (w, speaker(&turns, w)))));
  for (d, words) in manifest.dictations.iter().zip(spans).filter(|_| options.dictations) {
    let own = words.iter().map(|w| w.text.as_str()).collect::<Vec<_>>().join(" ");
    let text = if d.text.is_empty() { own } else { d.text.clone() };
    if !text.is_empty() {
      let dictation = Some(Mark { at: d.at, app: d.app.clone() });
      let (side, speaker, start_ms, end_ms) = (Side::Me, None, d.from_ms, d.to_ms);
      parts.push(Part::Said { side, speaker, start_ms, end_ms, text, dictation });
    }
  }

  parts.extend(manifest.mic_paused.iter().map(|&[from_ms, to_ms]| Part::Paused { from_ms, to_ms }));
  parts.extend(manifest.sleeps.iter().map(|s| Part::Slept {
    at_ms: s.at_ms,
    from: s.from,
    to: s.to,
  }));
  // Before its first sound, in its seams' gaps, and from where it was lost to the end.
  let me = &manifest.tracks.me;
  let first = me.first_ms.unwrap_or(manifest.duration_ms);
  let gaps = manifest.seams.iter().filter(|s| s.track == "me");
  let gaps = gaps.map(|s| (s.at_ms, s.at_ms + s.gap_ms));
  let lost = me.lost_ms.map(|from| (from, manifest.duration_ms));
  let no_mic = [(0, first)].into_iter().chain(gaps).chain(lost);
  let no_mic = no_mic.filter(|(from, to)| to.saturating_sub(*from) > NO_MIC_MS);
  parts.extend(no_mic.map(|(from_ms, to_ms)| Part::NoMic { from_ms, to_ms }));
  parts.sort_by_key(Part::start_ms);
  parts
}

/// The words of "Me" whose echo can be told while "Them" is transcribed to `them_ms`: those that
/// end [ECHO_BEFORE_MS] before it, as a word of "Them" after it can't be in their window.
pub fn echo_known(me: &[Word], them_ms: u64) -> &[Word] {
  &me[..me.partition_point(|w| w.end_ms + ECHO_BEFORE_MS <= them_ms)]
}

/// Which words of "Me" are the echo of "Them": runs of [ECHO_RUN] or more in a row equal to words
/// of "Them" in a row, each within its word's window; a word of a dictation (`dictation`) is none.
fn echo(me: &[Word], them: &[Word], dictation: &dyn Fn(&Word) -> Option<usize>) -> Vec<bool> {
  let (me_keys, them_keys): (Vec<_>, Vec<_>) =
    (me.iter().map(|w| key(&w.text)).collect(), them.iter().map(|w| key(&w.text)).collect());
  let pair = |i: usize, j: usize| {
    let (m, t) = (&me[i], &them[j]);
    let window = m.end_ms + ECHO_BEFORE_MS > t.start_ms && m.start_ms < t.end_ms + ECHO_AFTER_MS;
    window && !me_keys[i].is_empty() && me_keys[i] == them_keys[j] && dictation(m).is_none()
  };

  let mut dropped = vec![false; me.len()];
  for i in 0..me.len() {
    // "Them"'s words that may be in the window: a word lasts a second at most.
    let from = me[i].start_ms.saturating_sub(ECHO_AFTER_MS + 1000);
    let first = them.partition_point(|t| t.start_ms < from);
    let until = me[i].end_ms + ECHO_BEFORE_MS;
    for j in (first..them.len()).take_while(|&j| them[j].start_ms < until) {
      let run = (0..).take_while(|&k| i + k < me.len() && j + k < them.len() && pair(i + k, j + k));
      let run = run.count();
      if run >= ECHO_RUN {
        dropped[i..i + run].fill(true);
      }
    }
  }

  dropped
}

/// A word as the echo is matched: lowercase letters and digits.
fn key(word: &str) -> String {
  word.chars().filter(|c| c.is_alphanumeric()).flat_map(char::to_lowercase).collect()
}

/// `turns` without a stray voice's ([STRAY_MS]): its words go to the voices around them.
fn without_strays(turns: &[Turn]) -> Vec<Turn> {
  let mut ms: Vec<(u32, u64)> = Vec::new();
  for t in turns {
    let len = t.end_ms.saturating_sub(t.start_ms);
    match ms.iter_mut().find(|v| v.0 == t.speaker) {
      Some(v) => v.1 += len,
      None => ms.push((t.speaker, len)),
    }
  }

  let all: u64 = ms.iter().map(|v| v.1).sum();
  let stray = |len: u64| len < STRAY_MS && (len as f64) < all as f64 * STRAY_SHARE;
  let kept: Vec<u32> = ms.iter().filter(|v| !stray(v.1)).map(|v| v.0).collect();
  turns.iter().filter(|t| kept.contains(&t.speaker)).copied().collect()
}

/// The voice whose turns overlap the word most (the lower one on a tie), else the nearest turn's;
/// `None` without turns. wavo's rule for its own transcripts (`Transcript::utterances`).
fn speaker(turns: &[Turn], w: &Word) -> Option<u32> {
  let overlap = |t: &Turn| w.end_ms.min(t.end_ms).saturating_sub(w.start_ms.max(t.start_ms));
  let gap = |t: &Turn| t.start_ms.saturating_sub(w.end_ms).max(w.start_ms.saturating_sub(t.end_ms));
  let mut by: Vec<(u32, u64)> = Vec::new();
  for t in turns {
    match by.iter_mut().find(|b| b.0 == t.speaker) {
      Some(b) => b.1 += overlap(t),
      None => by.push((t.speaker, overlap(t))),
    }
  }

  let best = by.iter().filter(|b| b.1 > 0).min_by_key(|b| (std::cmp::Reverse(b.1), b.0));
  best.map(|b| b.0).or_else(|| turns.iter().min_by_key(|t| (gap(t), t.speaker)).map(|t| t.speaker))
}

/// A track's words with their voices as utterances: one goes on until a pause of [PAUSE_MS],
/// another voice, or past [LONG_MS] until a sentence ends.
fn utterances<'a>(side: Side, words: impl Iterator<Item = (&'a Word, Option<u32>)>) -> Vec<Part> {
  let mut list: Vec<(u64, u64, Option<u32>, String)> = Vec::new();
  for (w, speaker) in words {
    match list.last_mut() {
      Some((start, end, voice, text))
        if *voice == speaker
          && w.start_ms < *end + PAUSE_MS
          && !(*end - *start > LONG_MS && text.ends_with(['.', '?', '!'])) =>
      {
        text.push(' ');
        text.push_str(&w.text);
        *end = (*end).max(w.end_ms);
      }
      _ => list.push((w.start_ms, w.end_ms, speaker, w.text.clone())),
    }
  }

  let said = |(start_ms, end_ms, speaker, text)| Part::Said {
    side,
    speaker,
    start_ms,
    end_ms,
    text,
    dictation: None,
  };
  list.into_iter().map(said).collect()
}

// MARK: Markdown

/// The transcript in Markdown: a title with the meeting's date, a line with its length, model and
/// devices, then the parts. "Them" of two voices or more is "Them 1", "Them 2"… in the order they
/// first speak; of one, "Them".
pub fn markdown(manifest: &Manifest, parts: &[Part]) -> String {
  let voices = voices(parts);
  let started = local_time(manifest.started_at);
  let date = started
    .map_or_else(String::new, |t| format!("{:04}-{:02}-{:02} {}", t.year, t.month, t.day, t.hm()));
  let mut out = format!("# {}\n\n", t!("Meeting {date}", date));
  let tracks = &manifest.tracks;
  let length = menu::clock(Duration::from_millis(manifest.duration_ms));
  let about = [length, manifest.model.clone().unwrap_or_default()];
  let about = about.into_iter().chain([tracks.me.device.clone(), tracks.them.device.clone()]);
  let about: Vec<_> = about.filter(|s| !s.is_empty()).collect();
  out += &format!("{}\n", about.join(" · "));
  for part in parts {
    let line = match part {
      Part::Said { side, speaker, start_ms, text, dictation, .. } => {
        let who = who(manifest, &voices, *side, *speaker);
        let mark = dictation.as_ref().map(|d| {
          let time = local_time(d.at).map(|t| t.hm()).unwrap_or_default();
          match &d.app {
            Some(app) => format!("[{}] ", t!("dictation {time} → {app}", time, app)),
            None => format!("[{}] ", t!("dictation {time}", time)),
          }
        });
        format!("**{who}** [{}] {}{text}", hms(*start_ms), mark.unwrap_or_default())
      }
      Part::Paused { from_ms, to_ms } => {
        format!("*[{}–{}] {}*", hms(*from_ms), hms(*to_ms), t!("microphone paused"))
      }
      Part::NoMic { from_ms, to_ms } => {
        format!("*[{}–{}] {}*", hms(*from_ms), hms(*to_ms), t!("no microphone"))
      }
      Part::Slept { at_ms, from, to } => {
        let hm = |ms: i64| local_time(ms).map(|t| t.hm()).unwrap_or_default();
        let (from, to) = (hm(*from), hm(*to));
        format!("*[{}] {}*", hms(*at_ms), t!("the computer slept {from}–{to}", from, to))
      }
    };
    out += &format!("\n{line}\n");
  }

  out
}

/// The voices of "Them" in the order they first speak.
pub fn voices(parts: &[Part]) -> Vec<u32> {
  let mut voices = Vec::new();
  for p in parts {
    if let Part::Said { speaker: Some(s), .. } = p
      && !voices.contains(s)
    {
      voices.push(*s);
    }
  }

  voices
}

/// Who said a part: "Me", the name the person gave its voice, else "Them 1", "Them 2"… by
/// [voices], "Them" when there is one.
pub fn who(manifest: &Manifest, voices: &[u32], side: Side, speaker: Option<u32>) -> String {
  if let Some(name) = speaker.and_then(|s| manifest.names.get(&s)) {
    return name.clone();
  }

  let voice = speaker.and_then(|s| voices.iter().position(|v| *v == s)).map(|i| i + 1);
  match (side, voice) {
    (Side::Me, _) => t!("Me").to_string(),
    // Translators: one of 2+ voices of the call's other side, a singular noun (Собеседник 1).
    (Side::Them, Some(n)) if voices.len() > 1 => t!("Them {n}", n),
    (Side::Them, _) => t!("Them").to_string(),
  }
}

/// Someone who speaks in a meeting: "Me", or the voices of "Them" by one name.
#[derive(Debug, Clone, PartialEq)]
pub struct Person {
  pub name: String,
  pub side: Side,
  /// Their voices, none for "Me" and for "Them" not told apart: those can't be named.
  pub voices: Vec<u32>,
  /// How long they speak, ms.
  pub ms: u64,
}

/// The people who speak, the one speaking longest first (a tie in the order they first speak),
/// and who says each part, an index into them; `None` for a line no one says. Voices with one
/// name are one person.
pub fn people(manifest: &Manifest, parts: &[Part]) -> (Vec<Person>, Vec<Option<usize>>) {
  let voices = voices(parts);
  let mut people: Vec<Person> = Vec::new();
  let mut by = Vec::with_capacity(parts.len());
  for p in parts {
    let Part::Said { side, speaker, start_ms, end_ms, .. } = p else {
      by.push(None);
      continue;
    };

    let name = who(manifest, &voices, *side, *speaker);
    let i = match people.iter().position(|q| q.side == *side && q.name == name) {
      Some(i) => i,
      None => {
        people.push(Person { name, side: *side, voices: Vec::new(), ms: 0 });
        people.len() - 1
      }
    };
    let q = &mut people[i];
    q.ms += end_ms.saturating_sub(*start_ms);
    q.voices.extend(speaker.filter(|s| !q.voices.contains(s)));
    by.push(Some(i));
  }

  let mut ranked: Vec<(usize, Person)> = people.into_iter().enumerate().collect();
  ranked.sort_by_key(|(_, p)| std::cmp::Reverse(p.ms));
  let mut rank = vec![0; ranked.len()];
  for (r, (i, _)) in ranked.iter().enumerate() {
    rank[*i] = r;
  }

  let by = by.into_iter().map(|b| b.map(|i| rank[i])).collect();
  (ranked.into_iter().map(|(_, p)| p).collect(), by)
}

/// `HH:MM:SS`.
fn hms(ms: u64) -> String {
  let s = ms / 1000;
  format!("{:02}:{:02}:{:02}", s / 3600, s / 60 % 60, s % 60)
}

#[cfg(test)]
mod tests {
  use super::*;
  use crate::meeting::{Seam, Sleep, TrackInfo, Tracks};

  const ON: Options = Options { echo: true, dictations: true, speakers: true };

  /// `text`'s words from `from` s on, one each `step` s, 300 ms long.
  fn said(text: &str, from: f64, step: f64) -> Vec<Word> {
    let at = |i: usize| ((from + i as f64 * step) * 1000.0).round() as u64;
    let word =
      |(i, w): (usize, &str)| Word { start_ms: at(i), end_ms: at(i) + 300, text: w.into() };
    text.split(' ').enumerate().map(word).collect()
  }

  /// A meeting whose microphone was there from the start.
  fn manifest() -> Manifest {
    let me = TrackInfo { first_ms: Some(0), ..TrackInfo::default() };
    Manifest {
      duration_ms: 600_000,
      tracks: Tracks { me, ..Tracks::default() },
      ..Manifest::default()
    }
  }

  /// The utterances of `side`.
  fn texts(parts: &[Part], side: Side) -> Vec<String> {
    let of = |p: &Part| match p {
      Part::Said { side: s, text, .. } if *s == side => Some(text.clone()),
      _ => None,
    };
    parts.iter().filter_map(of).collect()
  }

  /// Two or more words of "Them" in a row that come back in "Me" from 0.3 s before to 1 s after
  /// them, in any case and with any punctuation, are its echo; a word alone, words in another
  /// order or later than that stay, and with the setting off all do.
  #[test]
  fn the_echo_of_them_goes_from_me() {
    let them = said("can you send the report", 10.0, 0.4);
    let cases = [
      (said("can you send the report", 10.06, 0.4), ""),
      (said("send the", 11.3, 0.4), ""),
      (said("Can you,", 9.8, 0.4), ""),
      (said("report", 11.7, 0.4), "report"),
      (said("the send", 10.8, 0.4), "the send"),
      (said("can you", 12.0, 0.4), "can you"),
    ];
    for (me, want) in cases {
      let parts = parts(&manifest(), &me, &them, &[], ON);
      assert_eq!(texts(&parts, Side::Me).join(" "), want, "{me:?}");
      assert_eq!(texts(&parts, Side::Them), ["can you send the report"]);
      let off = parts_off(&me, &them);
      assert_eq!(texts(&off, Side::Me).len(), 1, "kept with the setting off");
    }
  }

  fn parts_off(me: &[Word], them: &[Word]) -> Vec<Part> {
    parts(&manifest(), me, them, &[], Options { echo: false, ..ON })
  }

  /// A dictation is an utterance of "Me" with its mark and its text as pasted in place of the
  /// words around its span, which aren't taken for an echo; one without text keeps the words.
  /// With the setting off its words go, and nothing marks it.
  #[test]
  fn a_dictation_is_its_own_utterance_or_left_out() {
    let mut m = manifest();
    let at = 1_796_394_725_000;
    let app = Some("Telegram".to_owned());
    let d =
      Dictation { from_ms: 20_000, to_ms: 23_000, at, app, text: "Send the doc to Anna.".into() };
    m.dictations = vec![d];
    let me =
      [said("so", 15.0, 0.4), said("send the doc to anna", 20.2, 0.4), said("okay", 30.0, 0.4)];
    let me = me.concat();
    let them = said("send the doc", 20.0, 0.4);
    let mark = Some(Mark { at, app: Some("Telegram".into()) });

    let got = parts(&m, &me, &them, &[], ON);
    let dictation = Part::Said {
      side: Side::Me,
      speaker: None,
      start_ms: 20_000,
      end_ms: 23_000,
      text: "Send the doc to Anna.".into(),
      dictation: mark.clone(),
    };
    assert!(got.contains(&dictation), "{got:?}");
    assert_eq!(texts(&got, Side::Me), ["so", "Send the doc to Anna.", "okay"]);
    assert_eq!(texts(&got, Side::Them), ["send the doc"]);

    m.dictations[0].text.clear();
    let got = parts(&m, &me, &them, &[], ON);
    assert_eq!(texts(&got, Side::Me), ["so", "send the doc to anna", "okay"]);
    assert!(got.iter().any(|p| matches!(p, Part::Said { dictation: Some(_), .. })));

    let got = parts(&m, &me, &them, &[], Options { dictations: false, ..ON });
    assert_eq!(texts(&got, Side::Me), ["so", "okay"]);
    assert!(got.iter().all(|p| !matches!(p, Part::Said { dictation: Some(_), .. })));
  }

  /// An utterance goes on until a pause of 2 s, or past a minute until a sentence ends; the two
  /// tracks' are in order of their start, the lines among them.
  #[test]
  fn utterances_pauses_and_sleeps_in_order() {
    let mut m = manifest();
    m.mic_paused = vec![[40_000, 50_000]];
    m.sleeps = vec![Sleep { at_ms: 55_000, from: 0, to: 60_000 }];
    let long: Vec<String> =
      (0..150).map(|i| if i == 130 { "end.".into() } else { format!("w{i}") }).collect();
    let me = [
      said("hello there", 1.0, 0.4),
      said("after a pause", 4.0, 0.4),
      said(&long.join(" "), 100.0, 0.5),
    ];
    let them = said("hi", 2.0, 0.4);
    let got = parts(&m, &me.concat(), &them, &[], ON);
    assert!(matches!(got[0], Part::Said { start_ms: 1000, end_ms: 1700, .. }), "{:?}", got[0]);
    let starts: Vec<_> = got.iter().map(Part::start_ms).collect();
    assert_eq!(starts, [1000, 2000, 4000, 40_000, 55_000, 100_000, 165_500]);
    let me = texts(&got, Side::Me);
    assert_eq!(me[..2], ["hello there", "after a pause"]);
    assert!(me[2].ends_with("w129 end.") && me[3].starts_with("w131"), "{me:?}");
  }

  /// A microphone lost and not back is "no microphone" to the end, as a seam's gap is in its
  /// place; 5 s or less is no line.
  #[test]
  fn a_lost_microphone_is_a_line_to_the_end() {
    let mut m = manifest();
    let device = "AirPods".into();
    m.seams = vec![Seam { track: "me".into(), at_ms: 100_000, gap_ms: 8_000, device }];
    m.tracks.me.lost_ms = Some(500_000);
    let no_mic = |m: &Manifest| -> Vec<(u64, u64)> {
      let no_mic = |p: &Part| match p {
        Part::NoMic { from_ms, to_ms } => Some((*from_ms, *to_ms)),
        _ => None,
      };
      parts(m, &[], &[], &[], ON).iter().filter_map(no_mic).collect()
    };
    assert_eq!(no_mic(&m), [(100_000, 108_000), (500_000, 600_000)]);
    m.tracks.me.lost_ms = Some(595_000);
    assert_eq!(no_mic(&m), [(100_000, 108_000)]);
  }

  /// "Them"'s words go to the voice whose turns they overlap most, else to the nearest turn's, and
  /// an utterance ends where the voice changes. Two voices or more are "Them 1", "Them 2"… in the
  /// order they first speak in the transcript, one is "Them"; "Me" is never told apart.
  #[test]
  fn them_is_told_apart_by_voice() {
    let them = [said("hello there", 1.0, 0.4), said("hi", 1.8, 0.4), said("so where", 5.0, 0.4)];
    let (me, them) = (said("yes", 3.0, 0.4), them.concat());
    let turn = |speaker, start_ms, end_ms| Turn { speaker, start_ms, end_ms };
    let labels = |turns: &[Turn]| -> Vec<String> {
      let text = markdown(&manifest(), &parts(&manifest(), &me, &them, turns, ON));
      text.lines().filter(|l| l.starts_with("**")).map(str::to_owned).collect()
    };
    let two = [turn(1, 900, 1700), turn(0, 1700, 2300), turn(1, 4900, 5300)];
    let want = [
      "**Them 1** [00:00:01] hello there",
      "**Them 2** [00:00:01] hi",
      "**Me** [00:00:03] yes",
      "**Them 1** [00:00:05] so where",
    ];
    assert_eq!(labels(&two), want);
    let one = two.map(|t| Turn { speaker: 0, ..t });
    let want = [
      "**Them** [00:00:01] hello there hi",
      "**Me** [00:00:03] yes",
      "**Them** [00:00:05] so where",
    ];
    assert_eq!(labels(&one), want);
    assert_eq!(labels(&[]), want, "no turns: one \"Them\"");
  }

  /// A voice of a word or two in a long call is the diarizer's slip: its words go to the voices
  /// around them, and it isn't one of "Them". One as short in a short call stays.
  #[test]
  fn a_stray_voice_is_no_one() {
    let turn = |speaker, start_ms, end_ms| Turn { speaker, start_ms, end_ms };
    let them = [said("so we ship it", 1.0, 0.4), said("can you hear me", 61.0, 0.4)].concat();
    let long = [turn(0, 0, 30_000), turn(1, 30_000, 60_000), turn(2, 60_900, 61_800)];
    let labels = |turns: &[Turn]| -> Vec<String> {
      let text = markdown(&manifest(), &parts(&manifest(), &[], &them, turns, ON));
      text.lines().filter(|l| l.starts_with("**")).map(str::to_owned).collect()
    };
    let want = ["**Them 1** [00:00:01] so we ship it", "**Them 2** [00:01:01] can you hear me"];
    assert_eq!(labels(&long), want, "voice 2's 0.9 s goes to voice 1 beside it");

    let short = [turn(0, 0, 6_000), turn(1, 60_900, 61_800)];
    let want = ["**Them 1** [00:00:01] so we ship it", "**Them 2** [00:01:01] can you hear me"];
    assert_eq!(labels(&short), want, "0.9 s of 6.9 s is someone");
  }

  /// The people speaking longest come first, each with the time their utterances last; two
  /// voices with one name are one person, and the lines between are no one's.
  #[test]
  fn people_by_how_long_they_speak() {
    let mut m = manifest();
    m.mic_paused = vec![[20_000, 21_000]];
    let them = [said("hello there", 1.0, 0.4), said("hi", 5.0, 0.4), said("so where", 9.0, 0.4)];
    let turn = |speaker, start_ms, end_ms| Turn { speaker, start_ms, end_ms };
    let turns = [turn(0, 900, 1800), turn(1, 4900, 5400), turn(2, 8900, 9800)];
    let me = said("yes it is all on the page", 30.0, 0.4);
    let parts = parts(&m, &me, &them.concat(), &turns, ON);
    let summary = |(people, by): (Vec<Person>, Vec<Option<usize>>)| {
      let people: Vec<_> = people.into_iter().map(|p| (p.name, p.voices, p.ms)).collect();
      (people, by)
    };

    let them = |n: u32| format!("Them {n}");
    let want = vec![
      ("Me".into(), vec![], 2700),
      (them(1), vec![0], 700),
      (them(3), vec![2], 700),
      (them(2), vec![1], 300),
    ];
    let by = vec![Some(1), Some(3), Some(2), None, Some(0)];
    assert_eq!(summary(people(&m, &parts)), (want, by));

    m.names = [(0, "Anna".into()), (2, "Anna".into())].into();
    let want =
      vec![("Me".into(), vec![], 2700), ("Anna".into(), vec![0, 2], 1400), (them(2), vec![1], 300)];
    let by = vec![Some(1), Some(2), Some(1), None, Some(0)];
    assert_eq!(summary(people(&m, &parts)), (want, by));
  }

  /// A small meeting in Markdown: its title, its length, model and devices, the utterances with
  /// their times, a dictation with its time and app, and the lines.
  #[test]
  fn a_meeting_in_markdown() {
    let started_at = 1_796_394_725_000;
    let mut m = manifest();
    m.started_at = started_at;
    m.duration_ms = 3_733_000;
    m.model = Some("gigaam-v4".into());
    m.tracks.me = TrackInfo {
      device: "MacBook Pro Microphone".into(),
      first_ms: Some(6000),
      ..TrackInfo::default()
    };
    m.tracks.them.device = "All apps but Wavo".into();
    m.mic_paused = vec![[1_800_000, 1_930_000]];
    m.sleeps =
      vec![Sleep { at_ms: 2_400_000, from: started_at + 2_400_000, to: started_at + 4_200_000 }];
    let at = started_at + 744_000;
    let d = Dictation {
      from_ms: 744_000,
      to_ms: 751_500,
      at,
      app: Some("Telegram".into()),
      text: "send the doc to Anna".into(),
    };
    m.dictations = vec![d];
    let me = said("Hi, can you hear me?", 7.0, 0.3);
    let them = said("Yes, loud and clear.", 9.0, 0.3);

    let hm = |ms| local_time(ms).unwrap().hm();
    let t = local_time(started_at).unwrap();
    let date = format!("{:04}-{:02}-{:02} {}", t.year, t.month, t.day, t.hm());
    let (dictated, slept, woke) = (hm(at), hm(started_at + 2_400_000), hm(started_at + 4_200_000));
    let want = format!(
      "# Meeting {date}\n\n\
       1:02:13 · gigaam-v4 · MacBook Pro Microphone · All apps but Wavo\n\n\
       *[00:00:00–00:00:06] no microphone*\n\n\
       **Me** [00:00:07] Hi, can you hear me?\n\n\
       **Them** [00:00:09] Yes, loud and clear.\n\n\
       **Me** [00:12:24] [dictation {dictated} → Telegram] send the doc to Anna\n\n\
       *[00:30:00–00:32:10] microphone paused*\n\n\
       *[00:40:00] the computer slept {slept}–{woke}*\n"
    );
    assert_eq!(markdown(&m, &parts(&m, &me, &them, &[], ON)), want);
  }
}
