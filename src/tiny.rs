// Copyright (c) vladkens | MIT License | https://github.com/vladkens/wavo-app

//! [TinyASR](https://github.com/dkaraush/tinyasr)'s models: 30–40 MB each, for one to a few close
//! languages, on the CPU. They are [ModelInfo]s as wavo's are, but wavo's [Hub] doesn't know them:
//! they are found, downloaded, removed and loaded here, in the same Hugging Face cache.

use std::fs::{self, File, TryLockError};
use std::io::{Read, Write};
use std::ops::ControlFlow;
use std::path::{Path, PathBuf};
use std::sync::LazyLock;
use std::thread;
use std::time::Duration;

use anyhow::{Context, Error, Result, bail};
use flate2::read::GzDecoder;
use sha2::{Digest, Sha256};
use tinyasr::{DEFAULT_BEAM, Files, Models, Transcription, lid};
use tracing::warn;
use wavo::hub::{self, Hub, ModelInfo};

use crate::engine::{Heard, SpeechModel, Vad, Word};

const FAMILY: &str = "TinyASR";
/// A model's name before its languages: `tinyasr-en-ru-uk`.
const PREFIX: &str = "tinyasr-";
/// What a model's file is named after its languages: `en-ru-uk.tzf.gz`.
const EXT: &str = ".tzf.gz";
/// The repository's folder in the cache, and its commit the files below are of.
const FOLDER: &str = "models--TelegramMessenger--TinyASR";
const REPO: &str = "https://huggingface.co/TelegramMessenger/TinyASR";
const HUB: &str = "https://huggingface.co";
const COMMIT: &str = "0b8ad96c026b90e3d47e20fa2b3d7b0c87a68239";

/// A file of the repository's `models`, gzipped, as it is there and in the cache: its name, its
/// size and its SHA-256.
type Gz = (&'static str, u64, &'static str);

/// What every model needs beside its own file: Silero VAD, and tinylid, which tells the language.
const VAD: Gz = (
  "silero_vad.onnx.gz",
  1_936_861,
  "4f4fd094f7d05a852d037c5c190c91fd2c0b87047f4f788da63ad7322e7fbc13",
);
const LID: Gz =
  ("tinylid.bin.gz", 3_877_996, "40237963d6012b31ac8a62a3efe887f0a1a1a07ed6dd99bf0b3e48b739029876");

/// The models by their languages, with the size and the SHA-256 of their files.
#[rustfmt::skip]
const PACKS: [Gz; 38] = [
  ("am", 36_730_123, "51a75b6df8bdc1b1d220015c5a9849499dfe63b8e1c59b7e9d4fa5777f6bb827"),
  ("ar", 31_288_180, "ab77dcb6a17fd2b4b0d0ecf1534f6b1147ab28dbabcd6e5a4c4340bdd5eeb4e3"),
  ("be", 36_771_925, "550c75a2e67f7d9a8f9a294a30d174ea3d4e6823035ce7905581f034c406f744"),
  ("bg-sr-hr-bs-sl-mk", 36_792_910, "5a0818f88129b4ca15a6e5684901329a056661d9b8b8025d69ac8bb242d9d189"),
  ("bn", 35_834_382, "acf676cdf33b97072f83224a5af7af105f1a4d86d7e448b6a4afc5d387cba791"),
  ("el", 35_845_004, "d3f8672c1908d2bcc34c92ee33b32ea89deea0c0e94559b923d5b4a7f3cc2361"),
  ("en-es-it-pt", 32_201_841, "7f2dcfcf16abd076769291aff538afa48ae08697c1ec69b90c7b9896f28b2e20"),
  ("en-fa", 30_111_631, "026ec5da9f9eede7619f2c18e1fe2766a389dd6368f998572d2edc7cb9e36411"),
  ("en-km", 30_127_841, "3c967ecf85208ef859f8610084df306b844f01a82f072aeda1413f960774d590"),
  ("en-ru-uk", 33_400_935, "5215d4e6c90b9c119f1267862d83833ba5b6ea9c28c5df4ebefe4265e26f2f53"),
  ("fa", 35_815_690, "88dce8f9af55e337f325834222808017fe5764a35e5a8ac52375b4779808e71f"),
  ("fr-de", 32_274_593, "bad824503ae2250abab9004e36e863746e540209e01200a2294314e185a6b226"),
  ("gu-bn-pa-si-or-as", 38_290_793, "5199fb8981ed019731d7baa1b078043607814b9c10ee76f0ef741a4583d9c83d"),
  ("he", 37_799_563, "dcda824d137c690816796803af6dfccaab82beb3a1d9387e446803b12aa2d365"),
  ("hi-mr-ur", 31_845_582, "e3e961db0dfb0fc7508b70015280a1e7aae97d5a458840ca08b7d475e59a94ed"),
  ("hu-fi-et", 37_774_766, "1a9748a89206e1dd0d34111d36e9c26e6ce81118da9258287601adcaaebca353"),
  ("id-ms", 31_307_736, "5f4dc3a9a59b4ffbac3dfcef3cbd487c1859cb3967f38c1400e7a85230ae7eac"),
  ("ja", 38_764_152, "a45ae9ceefd835f445129186d305162ee40a2c7603b2c8bd762e4a51cbb303d7"),
  ("ka-hy", 36_813_389, "28977ea8f4dae34968e1bc8f717dc8c34773fdbad97e5991c4fa369e22e5d73b"),
  ("kk-ky", 37_766_858, "9af0bc3bb49824d7c5e02a9f81118b19d5d8984af75479a8ab18e8e0ccc7bd12"),
  ("ko", 37_771_646, "90628502ceb88b0d06f7d47a0d01f2a2c5be7ff5df940050c8a58837396a24f0"),
  ("ku", 36_787_158, "142e1985f19571e75761fecd7d40d27d67f6c21090e4245cdebbb28205b08ae8"),
  ("lt-lv", 36_807_639, "908d833e27a77289c20ff114b9567e45836d33eb7b79af037df649906b7d6991"),
  ("mn", 36_715_471, "4ad0c074a4996f2e7de27a96504b5967fb53dc218b1c701c7c7b34d87f50f295"),
  ("my", 35_838_550, "d0deec7b8c745e5f66424c3b98e745d300b0c5f881372a040216dfcbdffda7ce"),
  ("nl-sv-no-da-is-af", 38_278_216, "f3953e13b986071c11fc333ae6d9ca973fc0a67e9364fb5203e4ac7082e8d234"),
  ("pl-cs-sk", 31_813_763, "66ecf9a7b787e9dc77e8b1eb56357e38f309101ea8c531825b34961f8da891fd"),
  ("ro-sq", 36_809_390, "3ded1e7a2330cf38ebabbf1521d90f91ab6f3c32fbf01be009910fc190546d91"),
  ("ta-te-kn-ml", 38_749_394, "650a602c38c3472f0edc7aed79419fa059dc1b8887dc2e49e2333503add04853"),
  ("tg", 36_742_394, "362f72d70df36b7c7dfeb78b440165d2c3035468dcb39eed0997aa371ebe2f69"),
  ("th-lo", 36_804_870, "0293cfe94a3a344c308365e348570427d6436f7bcc737da961d69eedc4c2b7d8"),
  ("tk", 36_778_359, "17c8a03f92f6a80f3d20536fea81b685b8fe801f7b2226c767cf0f27fb27c967"),
  ("tr-az", 31_313_496, "8c24de3262e4615cb0734a32be7ebf9e48eaddf60d9a9bfd4f95d16bb0691a78"),
  ("tt-ba", 37_754_681, "3417ec872ce7cd9fff0935534a01d788d05b66d5c3e1b6c84f2b46d020442052"),
  ("uz", 34_192_838, "28593eb4d94907077162a508c3953913e25ee1ae7e1c49888812e86e4a955546"),
  ("vi", 36_794_068, "57435cb0ccc03aabd571b15fe550dcb5474f7abc75d4e7f541aaa7d5cf6d25fe"),
  ("yue", 39_728_127, "8e7cce5aed5c546930259bb7f0eb5073b72194c2a403775b5b30e00c32fec29e"),
  ("zh", 37_248_428, "533cd1ccf30fc6f4e0308dfa81f80f0323bacc51a927c1850a24e7a8e176bb59"),
];

/// wavo's info with TinyASR's facts in its public fields. The private ones, wavo's pin of the file,
/// stay another model's: these never go to a [Hub].
static MODELS: LazyLock<Vec<ModelInfo>> = LazyLock::new(|| {
  let leak = |s: String| -> &'static str { s.leak() };
  let model = |&(code, size, _): &Gz| {
    let langs: Vec<&'static str> = code.split('-').collect();
    let mut m = hub::MODELS[0];
    m.name = leak(format!("{PREFIX}{code}"));
    (m.full_name, m.owner, m.size) = (m.name, "TelegramMessenger", size);
    (m.languages, m.langs) = (leak(langs.join(", ")), langs.leak());
    (m.punctuated, m.family, m.maker, m.card) = (true, FAMILY, "Telegram", REPO);
    m
  };
  PACKS.iter().map(model).collect()
});

pub fn models() -> impl Iterator<Item = &'static ModelInfo> {
  MODELS.iter()
}

pub fn is(m: &ModelInfo) -> bool {
  m.family == FAMILY
}

/// The model's languages as its name has them: `en-ru-uk`.
pub fn code(m: &ModelInfo) -> &'static str {
  m.name.strip_prefix(PREFIX).unwrap_or(m.name)
}

/// The name of the model's file without its last extension, as entries keep it: `en-ru-uk.tzf`.
pub fn stem(m: &ModelInfo) -> String {
  format!("{}.tzf", code(m))
}

/// The model by its name or its file's [stem].
pub fn lookup(name: &str) -> Option<&'static ModelInfo> {
  models().find(|m| m.name == name || name.strip_suffix(".tzf") == Some(code(m)))
}

fn dir(hub: &Hub) -> PathBuf {
  hub.root().join(FOLDER).join("snapshots").join(COMMIT).join("models")
}

/// The model's file, once all it needs is downloaded.
pub fn find(hub: &Hub, m: &ModelInfo) -> Option<PathBuf> {
  let dir = dir(hub);
  let path = dir.join(format!("{}{EXT}", code(m)));
  [&path, &dir.join(VAD.0), &dir.join(LID.0)].iter().all(|p| p.is_file()).then_some(path)
}

pub fn downloaded(hub: &Hub) -> impl Iterator<Item = (&'static ModelInfo, PathBuf)> {
  models().filter_map(|m| Some((m, find(hub, m)?)))
}

/// Holds the lock `name`, a model's [code] or [SHARED], against this process and others, as wavo
/// locks a repository, until the file is dropped; an error when `wait` breaks.
fn lock(hub: &Hub, name: &str, mut wait: impl FnMut() -> ControlFlow<()>) -> Result<File> {
  let dir = hub.root().join(".locks").join(FOLDER);
  fs::create_dir_all(&dir)?;
  let file = File::create(dir.join(format!("{name}.lock")))?;
  loop {
    match file.try_lock() {
      Ok(()) => return Ok(file),
      Err(TryLockError::WouldBlock) if wait().is_break() => bail!("cancelled"),
      Err(TryLockError::WouldBlock) => thread::sleep(Duration::from_millis(100)),
      Err(TryLockError::Error(e)) => return Err(e.into()),
    }
  }
}

/// The lock of [VAD] and [LID].
const SHARED: &str = "shared";

/// Downloads the model and what it needs, but what is there. `progress` gets the bytes done of the
/// total; a break stops it with an error.
// shortcut: a broken download starts over, resume its part if the files grow past ~40 MB.
pub fn pull(
  hub: &Hub,
  m: &ModelInfo,
  mut progress: impl FnMut(u64, u64) -> ControlFlow<()>,
) -> Result<PathBuf> {
  let &(_, size, sha256) = PACKS.iter().find(|p| p.0 == code(m)).context("no such model")?;
  let _lock = lock(hub, code(m), || progress(0, size))?;
  let (dir, name) = (dir(hub), format!("{}{EXT}", code(m)));
  fs::create_dir_all(&dir)?;
  let files = [(&*name, size), (VAD.0, VAD.1), (LID.0, LID.1)];
  let total = files.iter().filter(|f| !dir.join(f.0).is_file()).map(|f| f.1).sum();
  let mut done = 0;
  let mut get = |name: &str, sha256: &str| {
    if dir.join(name).is_file() {
      return Ok(());
    }
    let part = dir.join(format!("{name}.part"));
    let got = fetch(name, sha256, &part, |n| {
      done += n;
      progress(done, total)
    });
    let got = got.and_then(|()| Ok(fs::rename(&part, dir.join(name))?));
    got.inspect_err(|_| _ = fs::remove_file(&part))
  };

  // The model first: its file keeps [remove] of another from the shared ones.
  get(&name, sha256)?;
  let shared = lock(hub, SHARED, || ControlFlow::Continue(()))
    .and_then(|_lock| [VAD, LID].iter().try_for_each(|f| get(f.0, f.2)));
  if let Err(e) = shared {
    let _ = fs::remove_file(dir.join(name));
    return Err(e);
  }
  Ok(dir.join(name))
}

/// Downloads `name` to `part` and checks it; `step` gets the bytes of each read.
fn fetch(
  name: &str,
  sha256: &str,
  part: &Path,
  mut step: impl FnMut(u64) -> ControlFlow<()>,
) -> Result<()> {
  // wavo's timeouts.
  let idle = Some(Duration::from_secs(15));
  let agent = ureq::Agent::config_builder()
    .timeout_connect(idle)
    .timeout_recv_response(idle)
    .timeout_per_read(idle)
    .build()
    .new_agent();
  // A mirror of the Hub, as wavo takes it.
  let mirror = std::env::var("HF_ENDPOINT").ok().filter(|s| !s.is_empty());
  let repo = mirror.map_or(REPO.to_owned(), |m| REPO.replace(HUB, m.trim_end_matches('/')));
  let mut response = agent.get(format!("{repo}/resolve/{COMMIT}/models/{name}")).call()?;
  let (mut body, mut file) = (response.body_mut().as_reader(), File::create(part)?);
  let (mut hash, mut buf) = (Sha256::new(), vec![0; 64 << 10]);
  loop {
    let n = body.read(&mut buf)?;
    if n == 0 {
      break;
    }
    file.write_all(&buf[..n])?;
    hash.update(&buf[..n]);
    if step(n as u64).is_break() {
      bail!("cancelled");
    }
  }
  file.sync_all()?;
  let got: String = hash.finalize().iter().map(|b| format!("{b:02x}")).collect();
  if got != sha256 {
    bail!("{name}: the file came out wrong (SHA-256 {got})");
  }
  Ok(())
}

/// Deletes the model's file, and with the last model what they all need; the bytes freed of the
/// model's. Another app's files in the folder stay.
pub fn remove(hub: &Hub, m: &ModelInfo) -> Result<Option<u64>> {
  let _lock = lock(hub, code(m), || ControlFlow::Continue(()))?;
  let Some(path) = find(hub, m) else { return Ok(None) };
  let size = fs::metadata(&path)?.len();
  fs::remove_file(&path)?;
  let _shared = lock(hub, SHARED, || ControlFlow::Continue(()))?;
  let dir = dir(hub);
  if !PACKS.iter().any(|p| dir.join(format!("{}{EXT}", p.0)).is_file()) {
    for (name, ..) in [VAD, LID] {
      fs::remove_file(dir.join(name))?;
    }
    // The folders, up to the repository's, while they are empty.
    for dir in dir.ancestors().take(4) {
      let _ = fs::remove_dir(dir);
    }
  }
  Ok(Some(size))
}

/// Whether `path` is a TinyASR model's file.
pub fn owns(path: &Path) -> bool {
  path.file_name().and_then(|f| f.to_str()).is_some_and(|f| f.ends_with(EXT))
}

/// A loaded model, and what tells its languages apart.
pub struct Tiny {
  models: Models,
  lid: lid::Model,
}

impl Tiny {
  pub fn load(path: &Path) -> Result<Self> {
    let read = |path: &Path| -> Result<Vec<u8>> {
      let mut bytes = Vec::new();
      let file = File::open(path).with_context(|| path.display().to_string())?;
      GzDecoder::new(file).read_to_end(&mut bytes)?;
      Ok(bytes)
    };
    let vad = read(&path.with_file_name(VAD.0))?;
    let mut models = Models::load(Files { asr: &read(path)?, vad: &vad }).map_err(Error::msg)?;
    let mut lid =
      lid::Model::from_bytes(&read(&path.with_file_name(LID.0))?).map_err(Error::msg)?;
    lid.set_vad(&vad).map_err(Error::msg)?;
    // An old laptop's cores, or the fast ones of a new one: TinyASR's own benchmark runs on 4.
    let threads = thread::available_parallelism().map_or(1, |n| n.get().min(4));
    models.set_threads(threads);
    lid.set_threads(threads);
    Ok(Self { models, lid })
  }

  /// A run in `language` when the model has it, else in the one it hears.
  // shortcut: one language a recording, told by its first 30 s: detect per piece if people mix
  // them.
  fn run(&self, pcm: &[f32], language: Option<&str>) -> Result<Transcription<'_>> {
    let run = |lang: &str| Transcription::new(&self.models, lang, DEFAULT_BEAM).map_err(Error::msg);
    if let Some(lang) = language {
      match run(lang) {
        Ok(run) => return Ok(run),
        Err(_) => warn!("language {lang} not sent: the model does not know it"),
      }
    }
    let langs = self.models.langs();
    let heard = self.lid.detect(pcm, &langs).map(|(lang, _)| lang);
    run(heard.as_deref().or(langs.first().copied()).context("the model names no language")?)
  }
}

impl SpeechModel for Tiny {
  fn device(&self) -> String {
    "CPU (TinyASR)".into()
  }

  /// By its own voice activity detector, with `vad` and without. How many pieces there will be is a
  /// guess by the length of those done.
  fn transcribe(
    &self,
    pcm: &[f32],
    language: Option<&str>,
    _vad: Option<&Vad>,
    on_piece: &mut dyn FnMut(usize, usize) -> ControlFlow<()>,
  ) -> Result<Heard> {
    let mut run = self.run(pcm, language)?;
    run.push(pcm);
    run.finish();
    let (mut heard, mut done) = (Vec::new(), 0);
    while let Some(words) = run.next() {
      heard.extend(words);
      done += 1;
      let left = (run.duration() / run.position().max(0.1) - 1.0) * done as f32;
      if on_piece(done - 1, done + left.round() as usize).is_break() {
        bail!("stopped");
      }
    }
    Ok(joined(heard))
  }
}

/// The words with their text; a word written without a space before it (Chinese, Khmer) goes on the
/// one before.
fn joined(heard: Vec<tinyasr::Word>) -> Heard {
  let ms = |s: f32| (s * 1000.0).round() as u64;
  let mut words: Vec<Word> = Vec::new();
  for w in heard {
    match words.last_mut().filter(|_| w.join) {
      Some(last) => (last.text, last.end_ms) = (format!("{}{}", last.text, w.text), ms(w.end)),
      None => words.push(Word { start_ms: ms(w.start), end_ms: ms(w.end), text: w.text }),
    }
  }
  let text = words.iter().map(|w| w.text.as_str()).collect::<Vec<_>>().join(" ");
  Heard { text: text.trim().to_owned(), words }
}

#[cfg(test)]
mod tests {
  use super::*;
  use crate::engine::{Loader, Wavo};
  use crate::testing::{TempDir, fixture, wer};

  #[test]
  fn names_find_their_models() {
    let m = lookup("tinyasr-en-ru-uk").unwrap();
    assert_eq!((m.langs, code(m), lookup(&stem(m))), (&["en", "ru", "uk"][..], code(m), Some(m)));
    assert!(is(m) && !m.custom() && !m.neural_engine() && m.speed().is_none());
    assert!(models().all(|m| hub::lookup(m.name).is_err()), "wavo knows none of them");
    assert_eq!(lookup("parakeet-v3"), None);
  }

  /// A model is there with what it needs; the last one removed takes that along.
  #[test]
  fn the_last_model_removed_takes_the_shared_files() {
    let home = TempDir::new("tiny-remove");
    let hub = Hub::at(home.path());
    let [a, b] = ["tinyasr-en-ru-uk", "tinyasr-fr-de"].map(|n| lookup(n).unwrap());
    fs::create_dir_all(dir(&hub)).unwrap();
    for m in [a, b] {
      fs::write(dir(&hub).join(format!("{}{EXT}", code(m))), b"model").unwrap();
    }
    assert_eq!(find(&hub, a), None, "nothing to hear speech with");
    for f in [VAD, LID] {
      fs::write(dir(&hub).join(f.0), b"shared").unwrap();
    }
    assert_eq!(downloaded(&hub).count(), 2);
    assert_eq!(remove(&hub, a).unwrap(), Some(5));
    assert!(find(&hub, a).is_none() && find(&hub, b).is_some());
    assert_eq!(remove(&hub, b).unwrap(), Some(5));
    assert!(!hub.root().join(FOLDER).exists());
    assert_eq!(remove(&hub, b).unwrap(), None);
  }

  /// A download of one model holds up neither another's removal nor its own end.
  #[test]
  fn a_download_does_not_hold_up_another_models_removal() {
    let home = TempDir::new("tiny-locks");
    let hub = Hub::at(home.path());
    let [a, b] = ["tinyasr-en-ru-uk", "tinyasr-fr-de"].map(|n| lookup(n).unwrap());
    fs::create_dir_all(dir(&hub)).unwrap();
    for name in [&format!("{}{EXT}", code(a)), VAD.0, LID.0] {
      fs::write(dir(&hub).join(name), b"file").unwrap();
    }
    let _downloading = lock(&hub, code(b), || ControlFlow::Break(())).unwrap();
    assert!(lock(&hub, code(b), || ControlFlow::Break(())).is_err(), "one at a time");
    assert_eq!(remove(&hub, a).unwrap(), Some(4));
  }

  #[test]
  fn a_joined_word_goes_on_the_one_before() {
    let word =
      |text: &str, start, join| tinyasr::Word { text: text.into(), start, end: start + 0.5, join };
    let heard = joined(vec![word("你", 0.0, false), word("好", 0.5, true), word("ok", 1.0, false)]);
    assert_eq!(heard.text, "你好 ok");
    assert_eq!((heard.words.len(), heard.words[0].end_ms), (2, 1000));
  }

  /// The whole way of a model: downloaded, loaded, both languages told and heard, stopped, removed.
  #[test]
  #[ignore = "downloads 39 MB: cargo test --release -- --ignored tiny::"]
  fn a_real_model_downloads_and_transcribes() {
    let home = TempDir::new("tiny-real");
    let hub = Hub::at(home.path());
    let m = lookup("tinyasr-en-ru-uk").unwrap();
    assert!(pull(&hub, m, |_, _| ControlFlow::Break(())).is_err() && find(&hub, m).is_none());

    let mut last = (0, 0);
    let path = pull(&hub, m, |done, total| {
      last = (done, total);
      ControlFlow::Continue(())
    });
    let path = path.unwrap();
    assert!(last.0 == last.1 && last.1 >= m.size, "{last:?}");
    assert_eq!(find(&hub, m), Some(path.clone()));

    let model = Wavo.load(&path, wavo::Backend::Auto).unwrap();
    for (name, lang) in [("ru-typical", "ru"), ("en-paragraph", "en")] {
      let f = fixture(name);
      for language in [Some(lang), None, Some("de")] {
        let started = std::time::Instant::now();
        let go = &mut |i: usize, n: usize| {
          assert!(i < n);
          ControlFlow::Continue(())
        };
        let heard = model.transcribe(&f.pcm, language, None, go).unwrap();
        let errors = wer(&f.text, &heard.text);
        println!("{name} {language:?}: WER {errors:.3}, {:.2?}: {}", started.elapsed(), heard.text);
        assert!(errors < 0.15 && !heard.words.is_empty());
      }
    }
    let silence = vec![0.0; 32_000];
    let quiet = model.transcribe(&silence, None, None, &mut |_, _| ControlFlow::Continue(()));
    assert_eq!(quiet.unwrap(), Heard::default());
    let f = fixture("en-paragraph");
    assert!(model.transcribe(&f.pcm, None, None, &mut |_, _| ControlFlow::Break(())).is_err());
    remove(&hub, m).unwrap();
  }
}
