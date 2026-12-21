// Copyright (c) vladkens | MIT License | https://github.com/vladkens/wavo-app

//! Test helpers: temp dirs, polling, audio and history files, speech fixtures, real models and
//! fake ones in a cache, custom ones too, a fake engine, WER, and the language a harness draws in.

use std::f32::consts::TAU;
use std::ops::{ControlFlow, Range};
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicBool, AtomicU32, AtomicUsize, Ordering};
use std::sync::{Arc, Mutex};
use std::time::{Duration, Instant};
use std::{env, fs, thread};

use crossbeam_channel::{Receiver, Sender, bounded};
use nimbo::{App, Harness, Locale};
use rusqlite::Connection;
use wavo::Backend;

use crate::audio::{Clip, SAMPLE_RATE, WavSink, read_wav};
use crate::engine::{Heard, Loader, Model, SpeechModel, Turn, Vad, Word};
use crate::history::DB_FILE;

/// A fresh directory under the system temp dir, removed on drop.
pub struct TempDir(PathBuf);

impl TempDir {
  pub fn new(name: &str) -> Self {
    static NEXT: AtomicU32 = AtomicU32::new(0);
    let n = NEXT.fetch_add(1, Ordering::Relaxed);
    let path = env::temp_dir().join(format!("wavo-test-{name}-{}-{n}", std::process::id()));
    let _ = fs::remove_dir_all(&path);
    fs::create_dir_all(&path).unwrap();
    Self(path)
  }

  pub fn path(&self) -> &Path {
    &self.0
  }
}

impl Drop for TempDir {
  fn drop(&mut self) {
    let _ = fs::remove_dir_all(&self.0);
  }
}

/// What `f` returns once it returns something; it is asked every few ms, for up to `timeout`.
pub fn poll<T>(what: &str, timeout: Duration, mut f: impl FnMut() -> Option<T>) -> T {
  let deadline = Instant::now() + timeout;
  loop {
    if let Some(v) = f() {
      return v;
    }

    assert!(Instant::now() < deadline, "no {what} within {timeout:?}");
    thread::sleep(Duration::from_millis(5));
  }
}

/// `seconds` of a 300 Hz sine of amplitude `a`, 16 kHz: speech to the voice activity detector
/// wherever it starts, which 440 Hz, on its threshold, is not.
pub fn tone(seconds: f64, a: f32) -> Vec<f32> {
  let n = (seconds * f64::from(SAMPLE_RATE)) as usize;
  (0..n).map(|i| a * (TAU * 300.0 * i as f32 / SAMPLE_RATE as f32).sin()).collect()
}

/// `seconds` of silence with half a second of the tone at each of `at` s.
pub fn bursts(seconds: f64, at: &[f64]) -> Vec<f32> {
  let mut pcm = vec![0.0; (seconds * f64::from(SAMPLE_RATE)) as usize];
  for &s in at {
    let from = (s * f64::from(SAMPLE_RATE)) as usize;
    let tone = tone(0.5, 0.5);
    pcm[from..from + tone.len()].copy_from_slice(&tone);
  }

  pcm
}

/// `pcm` (16 kHz mono) into a new WAV file at `path`, as recordings are written.
pub fn write_wav(path: &Path, pcm: &[f32]) {
  let mut sink = WavSink::create(path).unwrap();
  sink.write(pcm).unwrap();
  sink.finalize().unwrap();
}

/// `.wav` files in `dir`, at any depth.
pub fn wav_count(dir: &Path) -> usize {
  let files = fs::read_dir(dir).unwrap().flatten();
  files
    .map(|e| match e.path() {
      path if path.is_dir() => wav_count(&path),
      path => usize::from(path.extension().is_some_and(|x| x == "wav")),
    })
    .sum()
}

/// Every entry's id in the history in `home`, in order.
pub fn entry_ids(home: &Path) -> Vec<i64> {
  let db = Connection::open(home.join(DB_FILE)).unwrap();
  let mut stmt = db.prepare("SELECT id FROM entries ORDER BY id").unwrap();
  stmt.query_map([], |row| row.get(0)).unwrap().map(Result::unwrap).collect()
}

/// A `target/fixtures/<name>.wav` from `make fixtures`, with its reference transcript.
pub struct Fixture {
  pub name: String,
  pub pcm: Vec<f32>,
  pub text: String,
}

impl Fixture {
  /// What the engine gets for this recording (see [`Clip::engine_input`]).
  pub fn input(&self) -> Clip {
    let clip = Clip::analyze(self.pcm.clone());
    clip.engine_input().unwrap_or_else(|| panic!("{}: no speech found", self.name))
  }
}

pub fn fixture(name: &str) -> Fixture {
  let text = fs::read_to_string(fixtures_dir().join(format!("{name}.txt"))).unwrap();
  Fixture { name: name.into(), pcm: fixture_pcm(name), text }
}

/// Also of those without a transcript (`silence`, `noise`).
pub fn fixture_pcm(name: &str) -> Vec<f32> {
  let wav = fixtures_dir().join(format!("{name}.wav"));
  read_wav(&wav).unwrap_or_else(|e| panic!("{e:#} (run `make fixtures`)"))
}

fn fixtures_dir() -> PathBuf {
  Path::new(env!("CARGO_MANIFEST_DIR")).join("target/fixtures")
}

/// Russian test model: `$WAVO_TEST_MODEL_RU`, else gigaam-v3 from the Hugging Face cache.
pub fn model_ru() -> PathBuf {
  test_model("WAVO_TEST_MODEL_RU", "gigaam-v3")
}

/// Multilingual test model: `$WAVO_TEST_MODEL_EN`, else whisper-turbo from the Hugging Face cache.
pub fn model_en() -> PathBuf {
  test_model("WAVO_TEST_MODEL_EN", "whisper-turbo")
}

/// A test model with a time for each word, English among its languages: `$WAVO_TEST_MODEL_CALL`,
/// else gigaam-multilingual-v2 from the Hugging Face cache.
pub fn model_call() -> PathBuf {
  test_model("WAVO_TEST_MODEL_CALL", "gigaam-multilingual-v2")
}

/// The voice activity detector meetings are cut by: `$WAVO_TEST_VAD`, else gigaam-vad from the
/// Hugging Face cache.
pub fn model_vad() -> PathBuf {
  test_model("WAVO_TEST_VAD", "gigaam-vad")
}

/// The diarizer meetings tell "Them"'s voices apart with: `$WAVO_TEST_DIARIZER`, else
/// nemotron-diarization from the Hugging Face cache.
pub fn model_diarizer() -> PathBuf {
  test_model("WAVO_TEST_DIARIZER", "nemotron-diarization")
}

fn test_model(var: &str, name: &str) -> PathBuf {
  if let Some(path) = env::var_os(var) {
    return path.into();
  }

  let found = wavo::hub::Hub::new().find(name);
  found.unwrap_or_else(|| panic!("{name} is not in the Hugging Face cache; set {var}"))
}

/// wavo's model `name` in the Hugging Face cache at `hub`, as `hf` lays it out, a file the fake
/// engine loads; its path.
pub fn download(hub: &wavo::hub::Hub, name: &str) -> PathBuf {
  let m = wavo::hub::lookup(name).unwrap();
  let repo = hub.root().join(format!("models--{}", m.repo().replace('/', "--")));
  // The commit wavo pins the model to, which it finds the file at; private, so from its Debug.
  let debug = format!("{m:?}");
  let commit = debug.split("commit: \"").nth(1).and_then(|s| s.split('"').next()).unwrap();
  let file = repo.join("snapshots").join(commit).join(m.file());
  fs::create_dir_all(file.parent().unwrap()).unwrap();
  fs::write(&file, b"GGUF").unwrap();
  file
}

/// The commit a [custom] model's snapshot is at.
pub const CUSTOM_COMMIT: &str = "0123456789abcdef0123456789abcdef01234567";

/// A model of someone's own in the Hugging Face cache at `hub`: `file` in `repo`
/// (`<owner>/<name>`) at [CUSTOM_COMMIT], as `hf` lays it out, the bytes of `gguf` ([tiny_gguf],
/// or a real model's); its path. wavo reads its header to make it a custom model.
pub fn custom(hub: &wavo::hub::Hub, repo: &str, file: &str, gguf: &[u8]) -> PathBuf {
  let dir = hub.root().join(format!("models--{}", repo.replace('/', "--")));
  let path = dir.join("snapshots").join(CUSTOM_COMMIT).join(file);
  fs::create_dir_all(path.parent().unwrap()).unwrap();
  fs::write(&path, gguf).unwrap();
  path
}

/// The smallest GGUF wavo's checks pass: a GigaAM CTC model of one block of 32 channels, for
/// Russian, a version of `gigaam-v3-ctc`, its tensors zeros. wavo's own test model.
pub fn tiny_gguf() -> Vec<u8> {
  let tokens = [" ", "а", "б", "в", "<blank>"];
  let mut b = Gguf::default()
    .str("general.architecture", "gigaam")
    .str("general.name", "GigaAM v3 CTC")
    .strs("general.languages", &["ru"])
    .str("stt.variant", "gigaam-v3-ctc")
    .str("stt.gigaam.head_kind", "ctc")
    .str("tokenizer.ggml.model", "char")
    .u32("tokenizer.ggml.blank_token_id", 4)
    .u32("stt.gigaam.encoder.n_layers", 1)
    .u32("stt.gigaam.encoder.d_model", 32)
    .u32("stt.gigaam.encoder.n_heads", 2)
    .u32("stt.gigaam.encoder.d_ff", 64)
    .u32("stt.gigaam.encoder.conv_kernel", 5)
    .u32("stt.gigaam.encoder.subsampling_factor", 4)
    .u32("stt.gigaam.encoder.subs_kernel_size", 5)
    .u32("stt.gigaam.encoder.pos_emb_max_len", 5000)
    .u32("stt.gigaam.encoder.feat_in", 64)
    .str("stt.gigaam.encoder.self_attention_model", "rotary")
    .str("stt.gigaam.encoder.conv_norm_type", "layer_norm")
    .u32("stt.gigaam.head.feat_in", 32)
    .u32("stt.gigaam.head.num_classes", 5)
    .str("stt.frontend.type", "mel")
    .u32("stt.frontend.num_mels", 64)
    .u32("stt.frontend.sample_rate", 16000)
    .u32("stt.frontend.n_fft", 320)
    .u32("stt.frontend.win_length", 320)
    .u32("stt.frontend.hop_length", 160)
    .str("stt.frontend.window", "hann_periodic")
    .str("stt.frontend.normalize", "none")
    .f32("stt.frontend.dither", 0.0)
    .f32("stt.frontend.pre_emphasis", 0.0)
    .f32("stt.frontend.f_min", 0.0)
    .f32("stt.frontend.f_max", 8000.0)
    .bool("stt.frontend.center", false)
    .str("stt.frontend.mel_norm", "htk")
    .f32("stt.frontend.log_clamp_min", 1e-9)
    .f32("stt.frontend.log_clamp_max", 1e9)
    .strs("tokenizer.ggml.tokens", &tokens)
    .i32s("tokenizer.ggml.token_type", &[1, 1, 1, 1, 3])
    .tensor("frontend.mel_filterbank", &[161, 64])
    .tensor("frontend.window", &[320])
    .tensor("enc.pre_encode.conv.0.weight", &[5, 64, 32])
    .tensor("enc.pre_encode.conv.0.bias", &[32])
    .tensor("enc.pre_encode.conv.2.weight", &[5, 32, 32])
    .tensor("enc.pre_encode.conv.2.bias", &[32]);
  let (d, ff) = (32, 64);
  let block: &[(&str, &[usize])] = &[
    ("norm_ff1.weight", &[d]),
    ("norm_ff1.bias", &[d]),
    ("ff1.linear1.weight", &[d, ff]),
    ("ff1.linear1.bias", &[ff]),
    ("ff1.linear2.weight", &[ff, d]),
    ("ff1.linear2.bias", &[d]),
    ("norm_conv.weight", &[d]),
    ("norm_conv.bias", &[d]),
    ("conv.pointwise1.weight", &[1, d, 2 * d]),
    ("conv.pointwise1.bias", &[2 * d]),
    ("conv.depthwise.weight", &[5, 1, d]),
    ("conv.depthwise.bias", &[d]),
    ("conv.ln.weight", &[d]),
    ("conv.ln.bias", &[d]),
    ("conv.pointwise2.weight", &[1, d, d]),
    ("conv.pointwise2.bias", &[d]),
    ("norm_attn.weight", &[d]),
    ("norm_attn.bias", &[d]),
    ("attn.linear_q.weight", &[d, d]),
    ("attn.linear_q.bias", &[d]),
    ("attn.linear_k.weight", &[d, d]),
    ("attn.linear_k.bias", &[d]),
    ("attn.linear_v.weight", &[d, d]),
    ("attn.linear_v.bias", &[d]),
    ("attn.linear_out.weight", &[d, d]),
    ("attn.linear_out.bias", &[d]),
    ("norm_ff2.weight", &[d]),
    ("norm_ff2.bias", &[d]),
    ("ff2.linear1.weight", &[d, ff]),
    ("ff2.linear1.bias", &[ff]),
    ("ff2.linear2.weight", &[ff, d]),
    ("ff2.linear2.bias", &[d]),
    ("norm_out.weight", &[d]),
    ("norm_out.bias", &[d]),
  ];
  for (name, dims) in block {
    b = b.tensor(&format!("enc.blocks.0.{name}"), dims);
  }

  b.tensor("head.ctc.weight", &[1, d, 5]).tensor("head.ctc.bias", &[5]).build()
}

/// A GGUF file (version 3) built key by key, its tensors F32 zeros.
#[derive(Default)]
struct Gguf {
  meta: Vec<u8>,
  keys: u64,
  tensors: Vec<(String, Vec<usize>)>,
}

impl Gguf {
  fn key(&mut self, key: &str, ty: u32) -> &mut Vec<u8> {
    self.keys += 1;
    gguf_string(&mut self.meta, key);
    self.meta.extend(ty.to_le_bytes());
    &mut self.meta
  }

  fn str(mut self, key: &str, v: &str) -> Self {
    gguf_string(self.key(key, 8), v);
    self
  }

  fn u32(mut self, key: &str, v: u32) -> Self {
    self.key(key, 4).extend(v.to_le_bytes());
    self
  }

  fn f32(mut self, key: &str, v: f32) -> Self {
    self.key(key, 6).extend(v.to_le_bytes());
    self
  }

  fn bool(mut self, key: &str, v: bool) -> Self {
    self.key(key, 7).push(u8::from(v));
    self
  }

  fn strs(mut self, key: &str, v: &[&str]) -> Self {
    let out = self.key(key, 9);
    out.extend(8u32.to_le_bytes());
    out.extend((v.len() as u64).to_le_bytes());
    v.iter().for_each(|s| gguf_string(out, s));
    self
  }

  fn i32s(mut self, key: &str, v: &[i32]) -> Self {
    let out = self.key(key, 9);
    out.extend(5u32.to_le_bytes());
    out.extend((v.len() as u64).to_le_bytes());
    v.iter().for_each(|x| out.extend(x.to_le_bytes()));
    self
  }

  fn tensor(mut self, name: &str, dims: &[usize]) -> Self {
    self.tensors.push((name.into(), dims.to_vec()));
    self
  }

  /// The header, the tensor infos, and each tensor's zeros aligned to 32 bytes.
  fn build(self) -> Vec<u8> {
    let mut f = b"GGUF".to_vec();
    f.extend(3u32.to_le_bytes());
    f.extend((self.tensors.len() as u64).to_le_bytes());
    f.extend(self.keys.to_le_bytes());
    f.extend(&self.meta);
    let bytes = |dims: &[usize]| dims.iter().product::<usize>() * 4;
    let mut offset = 0;
    for (name, dims) in &self.tensors {
      gguf_string(&mut f, name);
      f.extend((dims.len() as u32).to_le_bytes());
      dims.iter().for_each(|d| f.extend((*d as u64).to_le_bytes()));
      f.extend(0u32.to_le_bytes());
      f.extend((offset as u64).to_le_bytes());
      offset += bytes(dims).next_multiple_of(32);
    }

    for (_, dims) in &self.tensors {
      f.resize(f.len().next_multiple_of(32), 0);
      f.resize(f.len() + bytes(dims), 0);
    }

    f
  }
}

fn gguf_string(out: &mut Vec<u8>, s: &str) {
  out.extend((s.len() as u64).to_le_bytes());
  out.extend(s.as_bytes());
}

/// A stand-in for wavo: it loads any file but one that is gone or starts with `BROKEN`, cuts the
/// audio with [`wavo::split`] at its window, or with a voice activity detector into its stretches
/// of sound ([sounds]) cut at its window, and answers each piece with its text. Its diarizer gives
/// a turn per stretch of sound, the voice told by how loud it is. Clones share the counters.
#[derive(Clone)]
pub struct FakeModels {
  text: String,
  window_ms: u32,
  loads: Arc<AtomicUsize>,
  live: Arc<AtomicUsize>,
  /// The samples of each piece run, in order.
  runs: Arc<Mutex<Vec<usize>>>,
  /// Whether each job was cut by a voice activity detector, in order.
  vad_jobs: Arc<Mutex<Vec<bool>>>,
  vad_loads: Arc<AtomicUsize>,
  diarizations: Arc<AtomicUsize>,
  panic_next: Arc<AtomicBool>,
  /// Runs of a model loaded for the Neural Engine fail, as Core ML may.
  ane_fails: Arc<AtomicBool>,
  /// Loads for the Neural Engine fail, as when Core ML refuses the program.
  ane_load_fails: Arc<AtomicBool>,
  /// Whether each load (tried) was for the Neural Engine, in order.
  ane_loads: Arc<Mutex<Vec<bool>>>,
  /// Prepared for the Neural Engine ([Loader::ane_ready]), and how long its load takes.
  ane_ready: bool,
  ane_load: Arc<Mutex<Duration>>,
  /// Whether each job ran on a model loaded for the Neural Engine, in order.
  jobs_on_ane: Arc<Mutex<Vec<bool>>>,
  /// Calls of [Loader::prepare]; once `prepare_works`, each ends prepared, its `done` called.
  prepares: Arc<AtomicUsize>,
  prepare_works: Arc<AtomicBool>,
  /// The device's warning of the models loaded from now on.
  warning: Arc<Mutex<Option<String>>>,
  gate: Arc<Mutex<Option<Receiver<()>>>>,
}

impl FakeModels {
  pub fn new(text: &str) -> Self {
    Self {
      text: text.trim().to_owned(),
      window_ms: u32::MAX,
      loads: Arc::default(),
      live: Arc::default(),
      runs: Arc::default(),
      vad_jobs: Arc::default(),
      vad_loads: Arc::default(),
      diarizations: Arc::default(),
      panic_next: Arc::default(),
      ane_fails: Arc::default(),
      ane_load_fails: Arc::default(),
      ane_loads: Arc::default(),
      ane_ready: false,
      ane_load: Arc::default(),
      jobs_on_ane: Arc::default(),
      prepares: Arc::default(),
      prepare_works: Arc::default(),
      warning: Arc::default(),
      gate: Arc::default(),
    }
  }

  pub fn window_ms(self, ms: u32) -> Self {
    Self { window_ms: ms, ..self }
  }

  /// Prepared for the Neural Engine, whose load takes `took`.
  pub fn on_ane(self, took: Duration) -> Self {
    *self.ane_load.lock().unwrap() = took;
    Self { ane_ready: true, ..self }
  }

  pub fn jobs_on_ane(&self) -> Vec<bool> {
    self.jobs_on_ane.lock().unwrap().clone()
  }

  pub fn loads(&self) -> usize {
    self.loads.load(Ordering::SeqCst)
  }

  /// Models in memory now.
  pub fn live(&self) -> usize {
    self.live.load(Ordering::SeqCst)
  }

  pub fn runs(&self) -> Vec<usize> {
    self.runs.lock().unwrap().clone()
  }

  pub fn vad_jobs(&self) -> Vec<bool> {
    self.vad_jobs.lock().unwrap().clone()
  }

  pub fn vad_loads(&self) -> usize {
    self.vad_loads.load(Ordering::SeqCst)
  }

  pub fn diarizations(&self) -> usize {
    self.diarizations.load(Ordering::SeqCst)
  }

  /// The next run panics, as a bug in wavo would.
  pub fn panic_next(&self) {
    self.panic_next.store(true, Ordering::SeqCst);
  }

  pub fn ane_fails(&self) {
    self.ane_fails.store(true, Ordering::SeqCst);
  }

  pub fn ane_load_fails(&self) {
    self.ane_load_fails.store(true, Ordering::SeqCst);
  }

  pub fn ane_loads(&self) -> Vec<bool> {
    self.ane_loads.lock().unwrap().clone()
  }

  pub fn prepares(&self) -> usize {
    self.prepares.load(Ordering::SeqCst)
  }

  /// A prepare from now on ends prepared, as wavo's once it loaded and marked the file.
  pub fn prepare_works(&self) {
    self.prepare_works.store(true, Ordering::SeqCst);
  }

  /// The models loaded from now on run on a device that warns, as a GPU emulated on the CPU does.
  pub fn warns(&self, warning: &str) {
    *self.warning.lock().unwrap() = Some(warning.to_owned());
  }

  /// Every piece waits until the sender is dropped.
  pub fn hold(&self) -> Sender<()> {
    let (tx, rx) = bounded(0);
    *self.gate.lock().unwrap() = Some(rx);
    tx
  }
}

impl Loader for FakeModels {
  fn load(&self, path: &Path, backend: Backend) -> anyhow::Result<Model> {
    if fs::read(path)?.starts_with(b"BROKEN") {
      anyhow::bail!("not a speech model");
    }

    // A load for the Neural Engine is noted as it starts; a prepared one takes its time.
    let ane = backend != Backend::Gpu;
    self.ane_loads.lock().unwrap().push(ane);
    if ane && self.ane_ready {
      thread::sleep(*self.ane_load.lock().unwrap());
    }

    if backend == Backend::NeuralEngine && self.ane_load_fails.load(Ordering::SeqCst) {
      anyhow::bail!("Core ML could not load the program");
    }

    self.loads.fetch_add(1, Ordering::SeqCst);
    self.live.fetch_add(1, Ordering::SeqCst);
    Ok(Box::new(FakeModel(self.clone(), ane)))
  }

  fn load_vad(&self, path: &Path) -> anyhow::Result<Vad> {
    if fs::read(path)?.starts_with(b"BROKEN") {
      anyhow::bail!("not a voice activity detector");
    }

    self.vad_loads.fetch_add(1, Ordering::SeqCst);
    Ok(Vad::Fake)
  }

  /// A turn per stretch of sound ([sounds]), its voice by its loudest sample to a tenth, voices
  /// numbered as they first come.
  fn diarize(&self, path: &Path, pcm: &[f32]) -> anyhow::Result<Vec<Turn>> {
    if fs::read(path)?.starts_with(b"BROKEN") {
      anyhow::bail!("not a diarization model");
    }

    self.diarizations.fetch_add(1, Ordering::SeqCst);
    let mut levels = Vec::new();
    let mut turn = |w: Word| {
      let samples = &pcm[w.start_ms as usize * 16..(w.end_ms as usize * 16).min(pcm.len())];
      let level = (samples.iter().fold(0.0f32, |m, s| m.max(s.abs())) * 10.0).round() as u32;
      let speaker = levels.iter().position(|l| *l == level).unwrap_or_else(|| {
        levels.push(level);
        levels.len() - 1
      });
      Turn { speaker: speaker as u32, start_ms: w.start_ms, end_ms: w.end_ms }
    };
    Ok(sounds(pcm, "").into_iter().map(&mut turn).collect())
  }

  fn ane_ready(&self, _path: &Path) -> bool {
    self.ane_ready
  }

  fn prepare(&self, _path: &Path, done: Box<dyn FnOnce() + Send>) {
    self.prepares.fetch_add(1, Ordering::SeqCst);
    if self.prepare_works.load(Ordering::SeqCst) {
      done();
    }
  }
}

struct FakeModel(FakeModels, bool);

impl SpeechModel for FakeModel {
  fn device(&self) -> String {
    "fake".into()
  }

  fn warning(&self) -> Option<String> {
    self.0.warning.lock().unwrap().clone()
  }

  fn transcribe(
    &self,
    pcm: &[f32],
    _language: Option<&str>,
    vad: Option<&Vad>,
    on_piece: &mut dyn FnMut(usize, usize) -> ControlFlow<()>,
  ) -> anyhow::Result<Heard> {
    let m = &self.0;
    m.jobs_on_ane.lock().unwrap().push(self.1);
    m.vad_jobs.lock().unwrap().push(vad.is_some());
    assert!(!m.panic_next.swap(false, Ordering::SeqCst), "injected panic in a run");
    if self.1 && m.ane_fails.load(Ordering::SeqCst) {
      return Err(wavo::Error::NeuralEngine("injected".into()).into());
    }

    let window = m.window_ms as usize * 16;
    let pieces: Vec<Range<usize>> = match vad {
      Some(_) => {
        let stretches = sounds(pcm, "").into_iter();
        let stretches = stretches.map(|w| (w.start_ms as usize * 16, w.end_ms as usize * 16));
        let cut = |(from, to): (usize, usize)| {
          (from..to).step_by(window).map(move |at| at..to.min(at.saturating_add(window)))
        };
        stretches.flat_map(cut).collect()
      }
      None => wavo::split(pcm, m.window_ms),
    };
    let count = pieces.len();
    for (index, range) in pieces.into_iter().enumerate() {
      let gate = m.gate.lock().unwrap().clone();
      if let Some(gate) = gate {
        let _ = gate.recv();
      }

      m.runs.lock().unwrap().push(range.len());
      if on_piece(index, count).is_break() {
        return Err(wavo::Error::Cancelled.into());
      }
    }

    let text = vec![m.text.as_str(); count].join(" ").trim().to_owned();
    Ok(Heard { text, words: sounds(pcm, &m.text) })
  }
}

/// The fake model's words: `text` over each stretch of sound (a sample of 0.1 or more, pauses under
/// 200 ms bridged), so the times are the audio's.
pub fn sounds(pcm: &[f32], text: &str) -> Vec<Word> {
  let ms = |i: usize| (i / 16) as u64;
  let mut words: Vec<Word> = Vec::new();
  for (i, _) in pcm.iter().enumerate().filter(|(_, s)| s.abs() >= 0.1) {
    match words.last_mut() {
      Some(w) if ms(i) < w.end_ms + 200 => w.end_ms = ms(i) + 1,
      _ => words.push(Word { start_ms: ms(i), end_ms: ms(i) + 1, text: text.to_owned() }),
    }
  }

  words
}

impl Drop for FakeModel {
  fn drop(&mut self) {
    self.0.live.fetch_sub(1, Ordering::SeqCst);
  }
}

/// Word error rate of `hypothesis` against `reference`: word-level Levenshtein distance divided by
/// the reference length, after [`words`] normalization.
pub fn wer(reference: &str, hypothesis: &str) -> f64 {
  let (r, h) = (words(reference), words(hypothesis));
  if r.is_empty() {
    return if h.is_empty() { 0.0 } else { 1.0 };
  }

  // One row of the edit-distance matrix at a time: prev[j] = distance(r[..i], h[..j]).
  let mut prev: Vec<usize> = (0..=h.len()).collect();
  for (i, rw) in r.iter().enumerate() {
    let mut cur = vec![i + 1; h.len() + 1];
    for (j, hw) in h.iter().enumerate() {
      let substitute = prev[j] + usize::from(rw != hw);
      cur[j + 1] = substitute.min(prev[j + 1] + 1).min(cur[j] + 1);
    }

    prev = cur;
  }

  prev[h.len()] as f64 / r.len() as f64
}

/// Lowercase words without punctuation; `ё` counts as `е`, hyphens and apostrophes split words.
fn words(text: &str) -> Vec<String> {
  text
    .to_lowercase()
    .replace('ё', "е")
    .split(|c: char| !c.is_alphanumeric())
    .filter(|w| !w.is_empty())
    .map(str::to_owned)
    .collect()
}

// MARK: Languages

/// The language `make shots LOCALE=…` draws in (`WAVO_SHOTS_LOCALE`: `ru`, `pseudo`), on `h`'s
/// thread; the English texts without it.
pub fn shots_locale<A: App>(h: &mut Harness<A>) {
  if let Ok(tag) = env::var("WAVO_SHOTS_LOCALE") {
    h.set_locale(Locale::Tag(tag.leak()), crate::LOCALES);
  }
}

/// The texts of an accessibility tree ([Harness::a11y]) drawn in nimbo's pseudo-locale that
/// carry words no `t!` marked: a marked text shows as `[Ţéxţ ~~]`, its arguments inside it. What
/// is left once those and the `allowed` names (models, devices, dictations) are cut out may hold
/// no letters, only numbers, signs and shortcut glyphs.
pub fn unmarked(a11y: &str, allowed: &[&str]) -> Vec<String> {
  let mut allowed: Vec<&str> = allowed.iter().copied().filter(|a| !a.is_empty()).collect();
  allowed.sort_by_key(|a| std::cmp::Reverse(a.len()));
  let mut out: Vec<String> = Vec::new();
  for text in a11y.lines().flat_map(quoted) {
    let mut rest = text.clone();
    // The innermost marked text first: an argument may be one too.
    while let Some(end) = rest.find(" ~").and_then(|i| rest[i..].find(']').map(|j| i + j)) {
      let Some(start) = rest[..end].rfind('[') else { break };
      rest.replace_range(start..=end, " ");
    }

    for a in &allowed {
      rest = cut_word(&rest, a);
    }

    if rest.chars().any(char::is_alphabetic) && !out.contains(&text) {
      out.push(text);
    }
  }

  out
}

/// `text` without `word` where it stands whole: not "P" in "Paste".
fn cut_word(text: &str, word: &str) -> String {
  let (mut out, mut rest) = (String::new(), text);
  while let Some(at) = rest.find(word) {
    let (before, after) = (&rest[..at], &rest[at + word.len()..]);
    let edge = |c: Option<char>| c.is_none_or(|c| !c.is_alphanumeric());
    out.push_str(before);
    match edge(before.chars().next_back()) && edge(after.chars().next()) {
      true => out.push(' '),
      false => out.push_str(word),
    }

    rest = after;
  }

  out + rest
}

/// The strings quoted in a line of the accessibility tree, as `{:?}` writes them.
fn quoted(line: &str) -> Vec<String> {
  let (mut out, mut cur, mut chars) = (Vec::new(), None::<String>, line.chars());
  while let Some(c) = chars.next() {
    let Some(s) = &mut cur else {
      if c == '"' {
        cur = Some(String::new());
      }
      continue;
    };

    match c {
      '"' => out.extend(cur.take()),
      '\\' => match chars.next() {
        Some('n') => s.push('\n'),
        Some(e) => s.push(e),
        None => {}
      },
      c => s.push(c),
    }
  }

  out
}

#[cfg(test)]
mod tests {
  use super::*;

  /// A text marked whole, its arguments inside, passes; one made by hand around it does not.
  #[test]
  fn unmarked_finds_the_texts_no_t_marked() {
    let tree =
      "static text \"[Ðéļéţé [ŵĥîšþéŕ-ţîñý ~]? ~~]\"\nbutton \"Copy\" desc \"42% · [ĝö ~]\"";
    assert_eq!(unmarked(tree, &["whisper-tiny"]), ["Copy"]);
    assert_eq!(
      unmarked("static text \"whisper-tiny · 1.2 GB\"", &["whisper-tiny"]),
      ["whisper-tiny · 1.2 GB"]
    );
    assert!(unmarked("static text \"⌥Space · 12:04\"", &["Space"]).is_empty());
    assert!(unmarked("static text \"Ctrl+Alt+Space\"", &["Ctrl", "Alt", "Space"]).is_empty());
    assert_eq!(unmarked("static text \"P Paste\"", &["P"]), ["P Paste"]);
  }

  /// The tone is speech wherever it starts in its file, as in a meeting's track, which has it as
  /// late as its source took to open: 440 Hz isn't 73–103 samples in.
  #[test]
  fn the_tone_is_speech_wherever_it_starts() {
    let dir = TempDir::new("tone");
    let path = dir.path().join("tone.wav");
    write_wav(&path, &tone(1.0, 0.5));
    let tone = read_wav(&path).unwrap();
    for k in 0..512 {
      let pcm = [vec![0.0; k], tone.clone()].concat();
      assert!(Clip::analyze(pcm).has_speech(), "no speech {k} samples in");
    }
  }

  #[test]
  fn wer_counts_substitutions_insertions_deletions() {
    assert_eq!(wer("Ёлка, раз-два три", "елка раз два, три."), 0.0);
    assert_eq!(wer("a b c d", "a x c d"), 0.25);
    assert_eq!(wer("a b c d", "a b d"), 0.25);
    assert_eq!(wer("a b c d", "a b c c d"), 0.25);
    assert_eq!(wer("a b", ""), 1.0);
    assert_eq!(wer("a b", "x y z w"), 2.0);
    assert_eq!(wer("", ""), 0.0);
  }
}
