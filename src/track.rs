// Copyright (c) vladkens | MIT License | https://github.com/vladkens/wavo-app

//! A meeting's track: a [Tee](crate::audio::Tee)'s blocks written to a WAV file on the meeting's
//! clock, sample n at n/16000 s from the start, so the two tracks stay in step.

use std::collections::VecDeque;
use std::path::Path;
use std::time::{Duration, Instant};

use anyhow::Result;
use tracing::warn;

use crate::audio::{Block, SAMPLE_RATE, WavSink};

/// A block that starts this long after the last one ended is a gap: silence fills it.
pub const GAP: Duration = Duration::from_millis(400);
/// Drift past this, in ppm, is logged: half a second an hour.
const DRIFT_WARN: f64 = 140.0;
/// Drift is measured over unbroken stretches this long: the blocks' times are off by ~10 ms.
const MEASURED: Duration = Duration::from_secs(60);
/// A block with a sample this loud has sound: -40 dBFS, over a quiet room's floor.
const SOUND: f32 = 0.01;

/// The meeting's clock: the time since the start, less the time asleep.
#[derive(Debug, Clone, Copy)]
pub struct Clock {
  start: Instant,
  slept: Duration,
  asleep: Option<Instant>,
}

impl Clock {
  pub fn new(start: Instant) -> Self {
    Self { start, slept: Duration::ZERO, asleep: None }
  }

  /// The clock at `t`; it stands still while asleep.
  pub fn at(&self, t: Instant) -> Duration {
    let t = self.asleep.map_or(t, |asleep| t.min(asleep));
    t.saturating_duration_since(self.start).saturating_sub(self.slept)
  }

  /// The ms of the sample at `t`, as the files have it.
  pub fn ms(&self, t: Instant) -> u64 {
    ms(self.samples(t))
  }

  /// Where the clock's 0 is now: its time is the time since then while awake.
  pub fn began(&self) -> Instant {
    self.start + self.slept
  }

  fn samples(&self, t: Instant) -> u64 {
    (self.at(t).as_secs_f64() * f64::from(SAMPLE_RATE)).round() as u64
  }

  pub fn sleep(&mut self, at: Instant) {
    self.asleep.get_or_insert(at);
  }

  pub fn wake(&mut self, at: Instant) {
    if let Some(asleep) = self.asleep.take() {
      self.slept += at.saturating_duration_since(asleep);
    }
  }
}

/// A seam: a new stream of the source after a lost or another one, and the silence before it.
#[derive(Debug, Clone, PartialEq)]
pub struct Seam {
  pub at_ms: u64,
  pub gap_ms: u64,
  pub device: String,
}

/// What a track tells the manifest.
#[derive(Debug, Clone, Default, PartialEq)]
pub struct Stats {
  /// The last block's device.
  pub device: String,
  /// The clock when the first sample came; `None` before.
  pub first_ms: Option<u64>,
  /// Silence put in for audio that didn't come, after the first sample.
  pub filled_ms: u64,
  /// How much faster the source's clock runs than the meeting's, over its unbroken stretches of a
  /// minute or more; `None` without one.
  pub drift_ppm: Option<f64>,
  pub written_ms: u64,
  /// When the last block with sound ended.
  pub sound: Option<Instant>,
}

pub struct Track {
  /// `None` once finished, or after a write failed.
  wav: Option<WavSink>,
  clock: Clock,
  /// Zeros in the microphone's place, as of where the last block ended.
  paused: bool,
  /// The pauses and resumes the blocks haven't reached yet: when, and which.
  switches: VecDeque<(Instant, bool)>,
  written: u64,
  /// Where the last block ended in the file.
  came: u64,
  /// The last block's stream and end.
  last: Option<(u64, Instant)>,
  stats: Stats,
  seams: Vec<Seam>,
  /// The unbroken stretch so far: its start and the samples written before it.
  stretch: Option<(Instant, u64)>,
  /// The stretches before it: their seconds and samples.
  measured: (f64, u64),
  error: Option<String>,
}

impl Track {
  pub fn create(path: &Path, clock: Clock) -> Result<Self> {
    Ok(Self {
      wav: Some(WavSink::create(path)?),
      clock,
      paused: false,
      switches: VecDeque::new(),
      written: 0,
      came: 0,
      last: None,
      stats: Stats::default(),
      seams: Vec::new(),
      stretch: None,
      measured: (0.0, 0),
      error: None,
    })
  }

  /// Writes `block` where the clock puts it: silence before a stream's first block and in a gap
  /// (to where the clock is, so drift ends there), zeros in its place while paused. A block that
  /// comes early (a backlog) is written as it is; nothing is written while asleep.
  pub fn block(&mut self, block: &Block) {
    if self.wav.is_none() || self.clock.asleep.is_some() {
      return;
    }

    let len = block.pcm.len() as u64;
    let took = Duration::from_secs_f64(len as f64 / f64::from(SAMPLE_RATE));
    let start = block.end.checked_sub(took).unwrap_or(block.end);
    let gap = match self.last {
      Some((stream, end)) if stream == block.stream => start.saturating_duration_since(end) > GAP,
      _ => true,
    };
    if gap {
      self.measure();
      let to = self.clock.samples(start);
      let fill = to.saturating_sub(self.written);
      match self.stats.first_ms {
        None => self.stats.first_ms = Some(ms(to)),
        Some(_) => self.stats.filled_ms += ms(fill),
      }

      if self.last.is_some_and(|(stream, _)| stream != block.stream) {
        let at_ms = ms(self.written);
        self.seams.push(Seam { at_ms, gap_ms: ms(fill), device: block.device.to_owned() });
      }

      self.write_zeros(fill);
      self.stretch = Some((start, self.written));
    }

    // A pause by when the audio came: a block late from inside one is zeros all the same.
    let mut from = 0;
    while let Some(&(at, paused)) = self.switches.front().filter(|s| s.0 <= block.end) {
      let k = at.saturating_duration_since(start).as_secs_f64() * f64::from(SAMPLE_RATE);
      let k = (k as usize).clamp(from, block.pcm.len());
      self.put(&block.pcm[from..k], block.end);
      (from, self.paused) = (k, paused);
      self.switches.pop_front();
    }

    self.put(&block.pcm[from..], block.end);

    if self.stats.device != block.device {
      self.stats.device = block.device.to_owned();
    }

    self.came = self.written;
    self.last = Some((block.stream, block.end));
  }

  /// Where nothing has come since, once the last block ended over [GAP] before `now` on the clock:
  /// the source lost and not back (yet). `None` while it comes, and before its first block, which
  /// `first_ms` tells.
  pub fn lost(&self, now: Instant) -> Option<u64> {
    self.stats.first_ms?;
    let came = ms(self.came);
    (self.clock.ms(now) > came + GAP.as_millis() as u64).then_some(came)
  }

  /// Zeros in the microphone's place from `at` on, or its audio again: by when the audio came,
  /// whenever its blocks do.
  pub fn pause(&mut self, paused: bool, at: Instant) {
    self.switches.push_back((at, paused));
  }

  /// The clock stops at `at`: blocks are dropped until [wake](Track::wake).
  pub fn sleep(&mut self, at: Instant) {
    self.measure();
    self.clock.sleep(at);
  }

  /// The clock goes on from where it stopped; the next block starts an unbroken stretch.
  pub fn wake(&mut self, at: Instant) {
    self.clock.wake(at);
    self.last = None;
  }

  /// The data written so far, on the disk: a power loss loses what came after.
  pub fn sync(&mut self) -> Result<()> {
    match &self.wav {
      Some(wav) => wav.sync(),
      None => Ok(()),
    }
  }

  /// Silence to where the clock is at `at`, and the file closed.
  pub fn finish(&mut self, at: Instant) -> Result<()> {
    self.measure();
    let to = self.clock.samples(at);
    if self.stats.first_ms.is_some() {
      self.stats.filled_ms += ms(to.saturating_sub(self.written));
    }

    self.write_zeros(to.saturating_sub(self.written));
    if let Some(drift) = self.stats().drift_ppm.filter(|d| d.abs() > DRIFT_WARN) {
      warn!("{}: drift {drift:.0} ppm", self.stats.device);
    }

    match self.wav.take() {
      Some(wav) => wav.finalize(),
      None => Ok(()),
    }
  }

  pub fn stats(&self) -> Stats {
    let (mut seconds, mut samples) = self.measured;
    if let Some((took, n)) = self.stretch() {
      (seconds, samples) = (seconds + took, samples + n);
    }

    let drift = (seconds > 0.0).then(|| samples as f64 / f64::from(SAMPLE_RATE) / seconds - 1.0);
    Stats { drift_ppm: drift.map(|d| d * 1e6), written_ms: ms(self.written), ..self.stats.clone() }
  }

  pub fn seams(&self) -> &[Seam] {
    &self.seams
  }

  /// Why the file stopped being written.
  pub fn error(&self) -> Option<&str> {
    self.error.as_deref()
  }

  /// Ends the unbroken stretch: its time and samples count towards the drift.
  fn measure(&mut self) {
    if let Some((took, n)) = self.stretch() {
      (self.measured.0, self.measured.1) = (self.measured.0 + took, self.measured.1 + n);
    }

    self.stretch = None;
  }

  /// The unbroken stretch so far, its seconds and samples, once it is [MEASURED] long.
  fn stretch(&self) -> Option<(f64, u64)> {
    let ((start, before), (_, end)) = (self.stretch?, self.last?);
    let took = end.saturating_duration_since(start);
    (took >= MEASURED).then(|| (took.as_secs_f64(), self.written - before))
  }

  /// `pcm`, or zeros in its place while paused; a sound in it is noted, as of `end`.
  fn put(&mut self, pcm: &[f32], end: Instant) {
    if self.paused {
      return self.write_zeros(pcm.len() as u64);
    }

    if pcm.iter().any(|s| s.abs() >= SOUND) {
      self.stats.sound = Some(end);
    }

    self.write(pcm);
  }

  fn write_zeros(&mut self, n: u64) {
    let Some(wav) = self.wav.as_mut().filter(|_| n > 0) else { return };
    let result = wav.write_silence(n);
    self.wrote(n, result);
  }

  fn write(&mut self, pcm: &[f32]) {
    let Some(wav) = &mut self.wav else { return };
    let result = wav.write(pcm);
    self.wrote(pcm.len() as u64, result);
  }

  /// `n` samples more, or the file is given up with the error.
  fn wrote(&mut self, n: u64, result: Result<()>) {
    match result {
      Ok(()) => self.written += n,
      Err(e) => {
        warn!("{}: {e:#}", self.stats.device);
        self.error = Some(format!("{e:#}"));
        self.wav = None;
      }
    }
  }
}

fn ms(samples: u64) -> u64 {
  samples * 1000 / u64::from(SAMPLE_RATE)
}

#[cfg(test)]
mod tests {
  use super::*;
  use crate::audio::read_wav;
  use crate::testing::TempDir;

  const RATE: f64 = SAMPLE_RATE as f64;

  /// A source that sends blocks of 100 ms of its own clock, `speed` times as fast as the
  /// meeting's, a click where its clock is at `click`.
  struct Source {
    /// Its clock at the next block's start, and that on the meeting's clock.
    sent: u64,
    at: Instant,
    speed: f64,
    stream: u64,
    click: Option<u64>,
  }

  impl Source {
    fn new(at: Instant) -> Self {
      Self { sent: 0, at, speed: 1.0, stream: 1, click: None }
    }

    /// Blocks for `seconds` of its clock, into `track`.
    fn send(&mut self, track: &mut Track, seconds: f64) {
      for _ in 0..(seconds * 10.0).round() as usize {
        let n = 1_600;
        let pcm: Vec<f32> = (self.sent..self.sent + n)
          .map(|i| if self.click.is_some_and(|c| (c..c + 80).contains(&i)) { 0.9 } else { 0.01 })
          .collect();
        self.sent += n;
        self.at += Duration::from_secs_f64(n as f64 / RATE / self.speed);
        track.block(&Block { pcm: &pcm, end: self.at, stream: self.stream, device: "mic" });
      }
    }

    /// Nothing sent for `seconds`.
    fn skip(&mut self, seconds: f64) {
      self.at += Duration::from_secs_f64(seconds);
    }
  }

  fn ms_after(start: Instant, ms: u64) -> Instant {
    start + Duration::from_millis(ms)
  }

  /// The first click's sample in the file.
  fn click(path: &Path) -> Option<usize> {
    read_wav(path).unwrap().iter().position(|s| s.abs() > 0.5)
  }

  /// A source that starts 384 ms late is in step with one that starts at once: a click at the same
  /// moment lands on the same sample, and both files end at the stop.
  #[test]
  fn a_late_first_block_starts_where_the_clock_is() {
    let dir = TempDir::new("track-offset");
    let start = Instant::now();
    let clock = Clock::new(start);
    let (me_path, them_path) = (dir.path().join("me.wav"), dir.path().join("them.wav"));
    let (mut me, mut them) =
      (Track::create(&me_path, clock).unwrap(), Track::create(&them_path, clock).unwrap());
    let mut a = Source { click: Some(16_000), ..Source::new(start) };
    let mut b = Source { click: Some(16_000 - 6_144), ..Source::new(ms_after(start, 384)) };
    a.send(&mut me, 2.0);
    b.send(&mut them, 1.6);
    me.finish(ms_after(start, 2_500)).unwrap();
    them.finish(ms_after(start, 2_500)).unwrap();

    assert_eq!((click(&me_path), click(&them_path)), (Some(16_000), Some(16_000)));
    assert_eq!(them.stats().first_ms, Some(384));
    assert_eq!(read_wav(&me_path).unwrap().len(), 40_000);
    assert_eq!(read_wav(&them_path).unwrap().len(), 40_000);
    assert_eq!((me.stats().filled_ms, them.stats().filled_ms), (500, 516));
  }

  /// Nothing sent for 8 s (system audio while nothing plays): silence to where the clock is, and
  /// the audio after it in its place. A short wait isn't a gap.
  #[test]
  fn a_gap_is_silence_to_the_clock() {
    let dir = TempDir::new("track-gap");
    let path = dir.path().join("them.wav");
    let start = Instant::now();
    let mut track = Track::create(&path, Clock::new(start)).unwrap();
    let mut source = Source::new(start);
    source.send(&mut track, 1.0);
    source.skip(0.3);
    source.send(&mut track, 1.0);
    source.skip(8.0);
    source.click = Some(source.sent);
    source.send(&mut track, 1.0);
    track.finish(source.at).unwrap();

    // The short wait isn't filled: the second second is 300 ms early, as the source sent it; the
    // gap's silence goes to the clock, and the click after it is in place.
    assert_eq!(click(&path), Some(16_000 * 10 + 4_800));
    assert_eq!(read_wav(&path).unwrap().len(), 16_000 * 11 + 4_800);
    assert_eq!(track.stats().filled_ms, 8_300);
  }

  /// A source 100 ppm fast or slow for 10 minutes: its drift is measured, nothing is corrected
  /// in between, and the stop pads a slow one to the clock.
  #[test]
  fn drift_is_measured_not_corrected() {
    for (speed, want) in [(1.0001, 100.0), (0.9999, -100.0)] {
      let dir = TempDir::new("track-drift");
      let path = dir.path().join("me.wav");
      let start = Instant::now();
      let mut track = Track::create(&path, Clock::new(start)).unwrap();
      let mut source = Source { speed, ..Source::new(start) };
      source.send(&mut track, 600.0);
      let drift = track.stats().drift_ppm.unwrap();
      assert!((drift - want).abs() < 20.0, "×{speed}: {drift} ppm");
      assert_eq!(track.stats().filled_ms, 0, "×{speed}");
      track.finish(source.at).unwrap();
      let clock = (600.0 / speed * RATE).round() as usize;
      assert_eq!(read_wav(&path).unwrap().len(), clock.max(9_600_000), "×{speed}");
    }
  }

  /// Paused, the microphone's audio is zeros of its length, by when it came: the blocks that come
  /// late from inside a pause too, and one across its edge from there.
  #[test]
  fn a_pause_is_zeros_of_the_same_length() {
    let dir = TempDir::new("track-pause");
    let path = dir.path().join("me.wav");
    let start = Instant::now();
    let mut track = Track::create(&path, Clock::new(start)).unwrap();
    let mut source = Source::new(start);
    source.send(&mut track, 1.0);
    track.pause(true, source.at);
    source.send(&mut track, 1.0);
    track.pause(false, source.at);
    source.send(&mut track, 1.0);
    // Both before the blocks come, in the middle of theirs.
    let at = |s: f64| start + Duration::from_secs_f64(s);
    track.pause(true, at(3.05));
    track.pause(false, at(3.95));
    source.send(&mut track, 2.0);
    track.finish(source.at).unwrap();

    let pcm = read_wav(&path).unwrap();
    assert_eq!(pcm.len(), 80_000);
    let zeros = |from: usize, to: usize| pcm[from..to].iter().all(|&s| s == 0.0);
    let sound = |from: usize, to: usize| pcm[from..to].iter().all(|&s| s != 0.0);
    assert!(zeros(16_000, 32_000) && zeros(48_800, 63_200));
    assert!(sound(0, 16_000) && sound(32_000, 48_800) && sound(63_200, 80_000));
  }

  /// Asleep, the clock stops and nothing is written; after the wake the streams are new and the
  /// audio goes on where the clock stopped.
  #[test]
  fn a_sleep_writes_nothing() {
    let dir = TempDir::new("track-sleep");
    let path = dir.path().join("me.wav");
    let start = Instant::now();
    let mut track = Track::create(&path, Clock::new(start)).unwrap();
    let mut source = Source::new(start);
    source.send(&mut track, 2.0);
    track.sleep(source.at);
    source.send(&mut track, 1.0);
    source.skip(60.0);
    track.wake(source.at);
    source.skip(0.2);
    source.stream = 2;
    source.click = Some(source.sent + 16_000);
    source.send(&mut track, 2.0);
    track.finish(source.at).unwrap();

    // 2 s, the 200 ms the stream took to come back, then the click 1 s in.
    assert_eq!(click(&path), Some(16_000 * 3 + 3_200));
    assert_eq!(read_wav(&path).unwrap().len(), 16_000 * 4 + 3_200);
    assert_eq!(track.seams(), []);
  }

  /// A new stream of the source (a device lost and opened again) is a seam: silence for the time
  /// it took, then the new stream's audio in its place.
  #[test]
  fn a_new_stream_is_a_seam() {
    let dir = TempDir::new("track-seam");
    let path = dir.path().join("me.wav");
    let start = Instant::now();
    let mut track = Track::create(&path, Clock::new(start)).unwrap();
    let mut source = Source::new(start);
    source.send(&mut track, 5.0);
    source.skip(0.82);
    source.stream = 2;
    source.send(&mut track, 1.0);
    track.finish(source.at).unwrap();

    let seam = Seam { at_ms: 5_000, gap_ms: 820, device: "mic".into() };
    assert_eq!(track.seams(), [seam]);
    assert_eq!(read_wav(&path).unwrap().len(), 16_000 * 6 + 13_120);
  }

  /// A source lost and not back: where nothing came since, once that is over the gap's 400 ms ago,
  /// also at the stop; nothing while it comes, before its first block, or once a new stream comes.
  #[test]
  fn a_lost_source_is_where_nothing_came_since() {
    let dir = TempDir::new("track-lost");
    let start = Instant::now();
    let mut track = Track::create(&dir.path().join("me.wav"), Clock::new(start)).unwrap();
    assert_eq!(track.lost(ms_after(start, 5_000)), None, "nothing came yet");
    let mut source = Source::new(start);
    source.send(&mut track, 2.0);
    assert_eq!(track.lost(ms_after(start, 2_300)), None);
    assert_eq!(track.lost(ms_after(start, 3_000)), Some(2_000));
    source.skip(3.0);
    source.stream = 2;
    source.send(&mut track, 1.0);
    assert_eq!(track.lost(source.at), None, "back");
    let stop = ms_after(start, 20_000);
    track.finish(stop).unwrap();
    assert_eq!(track.lost(stop), Some(6_000), "to the stop");
  }

  /// A backlog after a stall comes at once: written as it is, never trimmed.
  #[test]
  fn an_early_block_is_written_as_it_is() {
    let dir = TempDir::new("track-early");
    let path = dir.path().join("me.wav");
    let start = Instant::now();
    let mut track = Track::create(&path, Clock::new(start)).unwrap();
    let mut source = Source::new(start);
    source.send(&mut track, 1.0);
    let stalled = source.at;
    let pcm = vec![0.01; 16_000];
    let block = |end| Block { pcm: &pcm, end, stream: 1, device: "mic" };
    track.block(&block(stalled + Duration::from_millis(1_100)));
    track.block(&block(stalled + Duration::from_millis(1_110)));
    track.finish(stalled + Duration::from_millis(1_110)).unwrap();

    assert_eq!(read_wav(&path).unwrap().len(), 48_000);
    assert_eq!(track.stats().filled_ms, 0);
  }
}
