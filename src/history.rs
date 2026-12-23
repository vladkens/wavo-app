// Copyright (c) vladkens | MIT License | https://github.com/vladkens/wavo-app

//! Dictation history in the data home: the entries in `history.db` and the recordings they point
//! to, `recordings/YYYY-MM-DD/<unix ms>.wav` (16 kHz mono 16-bit, the whole recording).
//!
//! - An entry is a recording with speech; its text may be empty (no model yet, nothing recognized):
//!   text can always be made again from the audio.
//! - Entries and their recordings go together, the file first: a crash in between leaves a row
//!   whose file is gone, never a file nothing points to. Entries being transcribed (`busy`) are
//!   never removed.
//! - [`History::recover`] runs on start: entries a crash left busy are not any more, entries
//!   without text whose recording is gone go, and recordings without an entry (the app died while
//!   recording) become entries without text if they have speech, else they go.
//! - Kept until Wavo quits ([`Retention::UntilQuit`]), the history is the same database in memory,
//!   the last [IN_MEMORY] dictations without their recordings: nothing of a dictation is written to
//!   disk, and the history saved before stays as it is, unless the person deletes it
//!   ([`History::delete_saved`]).

use std::collections::HashSet;
use std::hash::{DefaultHasher, Hash, Hasher};
use std::io::ErrorKind;
use std::path::{Path, PathBuf};
use std::sync::{Mutex, MutexGuard, PoisonError};
use std::time::{Duration, SystemTime, UNIX_EPOCH};
use std::{fs, mem};

use anyhow::{Context, Result, bail};
use nimbo::{Localized, t};
use rusqlite::functions::FunctionFlags;
use rusqlite::{Connection, OpenFlags, OptionalExtension, Row, params};
use serde::{Deserialize, Serialize};
use tracing::{info, warn};

use crate::audio::{Clip, read_wav};

pub const DB_FILE: &str = "history.db";
pub const RECORDINGS_DIR: &str = "recordings";
/// The dictations the history keeps until Wavo quits: the menu's Recent and a session's worth to
/// copy from on the History page; texts only, a few KB.
pub const IN_MEMORY: u32 = 20;

// MARK: Time and text

/// Now as the history keeps time: Unix ms.
pub fn now_ms() -> i64 {
  SystemTime::now().duration_since(UNIX_EPOCH).map_or(0, |d| d.as_millis() as i64)
}

/// A moment in local time (the C runtime's time zone).
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct Local {
  pub year: i32,
  pub month: u32,
  pub day: u32,
  pub hour: u32,
  pub minute: u32,
  pub second: u32,
}

/// The months as a date names them, `October` of `October 17` (Russian's `октября`).
const MONTHS: [Localized; 12] = [
  // Translators: a month as a date says it, "October" of "October 17": a genitive in Russian.
  t!("January"),
  t!("February"),
  t!("March"),
  t!("April"),
  t!("May"),
  t!("June"),
  t!("July"),
  t!("August"),
  t!("September"),
  t!("October"),
  t!("November"),
  t!("December"),
];

/// The months short, `Oct` of `Oct 17`.
const SHORT_MONTHS: [Localized; 12] = [
  // Translators: a month short, as a date says it: "Oct" of "Oct 17".
  t!("Jan"),
  t!("Feb"),
  t!("Mar"),
  t!("Apr"),
  t!(context = "short month", "May"),
  t!("Jun"),
  t!("Jul"),
  t!("Aug"),
  t!("Sep"),
  t!("Oct"),
  t!("Nov"),
  t!("Dec"),
];

impl Local {
  pub fn date(self) -> (i32, u32, u32) {
    (self.year, self.month, self.day)
  }

  /// `October 17` in the app's language; the month empty for the month 0 of a date out of range
  /// (an imported entry's).
  pub fn day_month(self) -> String {
    let month = Self::month_of(&MONTHS, self.month);
    // Translators: a date, the month as the months above name it: "October 17".
    t!("{month} {day}", month, day = self.day)
  }

  /// `Oct 17`, as [Local::day_month].
  pub fn short_day_month(self) -> String {
    let month = Self::month_of(&SHORT_MONTHS, self.month);
    t!("{month} {day}", month, day = self.day)
  }

  /// `October 17, 2026`, as [Local::day_month].
  pub fn day_month_year(self) -> String {
    let month = Self::month_of(&MONTHS, self.month);
    // Translators: a date, the month as the months above name it: "October 17, 2026".
    t!("{month} {day}, {year}", month, day = self.day, year = self.year)
  }

  /// `Oct 17, 2026`, as [Local::day_month_year].
  pub fn short_day_month_year(self) -> String {
    let month = Self::month_of(&SHORT_MONTHS, self.month);
    t!("{month} {day}, {year}", month, day = self.day, year = self.year)
  }

  fn month_of(months: &[Localized; 12], month: u32) -> &'static str {
    months.get((month as usize).wrapping_sub(1)).map_or("", |m| m.as_str())
  }

  /// `09:05`.
  pub fn hm(self) -> String {
    format!("{:02}:{:02}", self.hour, self.minute)
  }
}

/// Unix ms `ms` in local time; `None` outside the years 1970 to 9999.
pub fn local_time(ms: i64) -> Option<Local> {
  let time = ms.div_euclid(1000) as libc::time_t;
  // SAFETY: `tm` is plain data, and `localtime_r` writes only to it.
  let mut tm: libc::tm = unsafe { mem::zeroed() };
  #[cfg(unix)]
  if unsafe { libc::localtime_r(&time, &mut tm) }.is_null() {
    return None;
  }

  // SAFETY: as above, Windows' C runtime's own.
  #[cfg(windows)]
  if unsafe { libc::localtime_s(&mut tm, &time) } != 0 {
    return None;
  }

  let year = tm.tm_year + 1900;
  (1970..=9999).contains(&year).then(|| Local {
    year,
    month: (tm.tm_mon + 1) as u32,
    day: tm.tm_mday as u32,
    hour: tm.tm_hour as u32,
    minute: tm.tm_min as u32,
    second: tm.tm_sec as u32,
  })
}

/// A dictation's text on one line, its first words up to `max` characters, `…` where it is cut
/// (a word longer than that cut inside).
pub fn shorten(text: &str, max: usize) -> String {
  let mut start = String::new();
  for (i, w) in text.split_whitespace().enumerate() {
    let len = start.chars().count() + usize::from(i > 0) + w.chars().count();
    if len > max {
      if start.is_empty() {
        start = w.chars().take(max).collect();
      }

      let start = start.trim_end_matches([',', ';', ':', '.', '—', '-']);
      return format!("{start}…");
    }

    if i > 0 {
      start.push(' ');
    }

    start.push_str(w);
  }

  start
}

/// What a search of the history compares: lower case in every script, `ё` as `е`.
pub fn fold(text: &str) -> String {
  text.to_lowercase().replace('ё', "е")
}

// MARK: Migrations

fn migrate_v1(db: &Connection) -> Result<()> {
  let queries = vec![
    // Ids are never used again (`AUTOINCREMENT`): an id the History tab holds
    // must not come back as another dictation.
    "CREATE TABLE entries (
      id INTEGER PRIMARY KEY AUTOINCREMENT,
      created_at INTEGER NOT NULL,
      duration_ms INTEGER NOT NULL DEFAULT 0,
      audio_path TEXT,
      model TEXT,
      language TEXT,
      text TEXT NOT NULL DEFAULT '',
      pasted INTEGER NOT NULL DEFAULT 0,
      not_pasted TEXT,
      tried_model TEXT,
      busy INTEGER NOT NULL DEFAULT 0,
      prev_text TEXT,
      prev_model TEXT,
      prev_language TEXT
    );",
    "CREATE INDEX entries_created_at ON entries (created_at);",
    "CREATE INDEX entries_audio_path ON entries (audio_path);",
    "CREATE INDEX entries_untranscribed ON entries (created_at) WHERE text = '';",
  ];

  for qs in queries {
    db.execute(qs, [])?;
  }

  Ok(())
}

/// Runs the migrations the database has not had; one from a newer Wavo is refused rather than
/// written in a layout this one does not know.
fn migrate(db: &Connection) -> Result<()> {
  let migrations: Vec<fn(&Connection) -> Result<()>> = vec![migrate_v1];
  let version: i64 = db.query_row("PRAGMA user_version", [], |row| row.get(0))?;
  if version > migrations.len() as i64 {
    bail!("the database has schema {version}, newer than this Wavo knows ({})", migrations.len());
  }

  for (i, migration) in migrations.iter().enumerate().skip(version as usize) {
    let tx = db.unchecked_transaction()?;
    migration(&tx)?;
    tx.pragma_update(None, "user_version", i as i64 + 1)?;
    tx.commit()?;
  }

  Ok(())
}

// MARK: Models

#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct Entry {
  pub id: i64,
  /// When the recording started, Unix ms.
  pub created_at: i64,
  pub duration_ms: i64,
  /// The recording, as [Recordings] names it.
  pub audio_path: Option<String>,
  /// Empty until a transcription makes some.
  pub text: String,
  /// The model the text came from: its file name without extension.
  pub model: Option<String>,
  /// The language the text was asked in; `None`: detected by the model.
  pub language: Option<String>,
  /// The model that last transcribed the recording, whatever came of it: an entry without text is
  /// transcribed again by itself only by another one.
  pub tried_model: Option<String>,
  /// Being transcribed: the retention leaves it alone. Cleared on start (a crash left it).
  pub busy: bool,
  pub pasted: bool,
  /// Why a paste was refused (the focus moved, a password field…).
  pub not_pasted: Option<String>,
}

impl Entry {
  fn from_row(row: &Row<'_>) -> rusqlite::Result<Self> {
    Ok(Self {
      id: row.get("id")?,
      created_at: row.get("created_at")?,
      duration_ms: row.get("duration_ms")?,
      audio_path: row.get("audio_path")?,
      text: row.get("text")?,
      model: row.get("model")?,
      language: row.get("language")?,
      tried_model: row.get("tried_model")?,
      busy: row.get("busy")?,
      pasted: row.get("pasted")?,
      not_pasted: row.get("not_pasted")?,
    })
  }
}

// MARK: Db

pub struct Db {
  db: Connection,
}

impl Db {
  /// Opens (creating, migrating) the database at `path`.
  pub fn open(path: &Path) -> Result<Self> {
    let db = Connection::open(path).with_context(|| format!("open {}", path.display()))?;
    db.pragma_update_and_check(None, "journal_mode", "WAL", |r| r.get::<_, String>(0))?;
    db.pragma_update(None, "synchronous", "NORMAL")?;
    Self::prepare(db).with_context(|| format!("migrate {}", path.display()))
  }

  /// The history of `home` kept in memory: SQLite's memdb, which the connections of this process
  /// that open it share (the session's, the window's), gone with the last of them.
  pub fn open_memory(home: &Path) -> Result<Self> {
    let mut hasher = DefaultHasher::new();
    home.hash(&mut hasher);
    let uri = format!("file:/wavo-history-{:016x}?vfs=memdb", hasher.finish());
    let flags = OpenFlags::SQLITE_OPEN_READ_WRITE
      | OpenFlags::SQLITE_OPEN_CREATE
      | OpenFlags::SQLITE_OPEN_URI
      | OpenFlags::SQLITE_OPEN_NO_MUTEX;
    let db = Connection::open_with_flags(&uri, flags).with_context(|| format!("open {uri}"))?;
    Self::prepare(db).with_context(|| format!("migrate {uri}"))
  }

  fn prepare(db: Connection) -> Result<Self> {
    // The session, the history window and an export use it at once.
    db.busy_timeout(Duration::from_secs(2))?;
    migrate(&db)?;
    let flags = FunctionFlags::SQLITE_UTF8 | FunctionFlags::SQLITE_DETERMINISTIC;
    db.create_scalar_function("wavo_fold", 1, flags, |ctx| Ok(fold(&ctx.get::<String>(0)?)))?;
    Ok(Self { db })
  }

  /// Moves on every row this connection writes and on every commit of another one: a history
  /// window reloads when it does.
  pub fn changes(&self) -> u64 {
    let others: i64 = self.db.query_row("PRAGMA data_version", [], |r| r.get(0)).unwrap_or(0);
    self.db.total_changes() + others as u64
  }

  fn get_all(&self, qs: &str, params: impl rusqlite::Params) -> Result<Vec<Entry>> {
    let mut stmt = self.db.prepare_cached(qs)?;
    let items = stmt.query_map(params, Entry::from_row)?;
    Ok(items.collect::<rusqlite::Result<_>>()?)
  }

  fn update_all<T: rusqlite::ToSql>(&self, qs: &str, items: &[T]) -> Result<()> {
    let tx = self.db.unchecked_transaction()?;
    for x in items {
      tx.prepare_cached(qs)?.execute([x])?;
    }

    tx.commit()?;
    Ok(())
  }

  // MARK: Getters

  pub fn get_entry(&self, id: i64) -> Result<Option<Entry>> {
    let qs = "SELECT * FROM entries WHERE id = ?1;";
    Ok(self.db.prepare_cached(qs)?.query_row([id], Entry::from_row).optional()?)
  }

  /// Every entry, oldest first.
  pub fn get_entries(&self) -> Result<Vec<Entry>> {
    self.get_all("SELECT * FROM entries ORDER BY created_at, id;", [])
  }

  /// The newest `limit` entries whose text holds `search` in any case ([fold]; empty: all).
  pub fn get_page(&self, search: &str, limit: usize) -> Result<Vec<Entry>> {
    let qs = "
    SELECT * FROM entries
    WHERE ?1 = '' OR instr(wavo_fold(text), ?1) > 0
    ORDER BY created_at DESC, id DESC LIMIT ?2;
    ";

    self.get_all(qs, params![fold(search), limit as i64])
  }

  /// Every entry: their count, their duration in ms, each to the nearest second as the window
  /// adds lengths up, and the first one's start (Unix ms).
  pub fn get_total(&self) -> Result<(usize, i64, Option<i64>)> {
    let qs = "SELECT COUNT(*), COALESCE(SUM((MAX(duration_ms, 0) + 500) / 1000), 0) * 1000,
      MIN(created_at) FROM entries;";
    let total = |r: &Row| Ok((r.get::<_, i64>(0)? as usize, r.get(1)?, r.get(2)?));
    Ok(self.db.prepare_cached(qs)?.query_row([], total)?)
  }

  /// The entries from `since` (Unix ms) on.
  pub fn get_count_since(&self, since: i64) -> Result<usize> {
    let qs = "SELECT COUNT(*) FROM entries WHERE created_at >= ?1;";
    let count = |r: &Row| Ok(r.get::<_, i64>(0)? as usize);
    Ok(self.db.prepare_cached(qs)?.query_row([since], count)?)
  }

  /// The newest entry without text that `model` has not tried and nothing transcribes now.
  pub fn get_untried(&self, model: &str) -> Result<Option<Entry>> {
    let qs = "
    SELECT * FROM entries
    WHERE text = '' AND busy = 0 AND audio_path IS NOT NULL
      AND (tried_model IS NULL OR tried_model != ?1)
    ORDER BY created_at DESC, id DESC LIMIT 1;
    ";

    Ok(self.db.prepare_cached(qs)?.query_row([model], Entry::from_row).optional()?)
  }

  /// The entries after the newest `keep`; those being transcribed, and those without text when
  /// `spare`, are neither returned nor counted.
  pub fn get_beyond_newest(&self, keep: u32, spare: bool) -> Result<Vec<Entry>> {
    let qs = "
    SELECT * FROM entries
    WHERE busy = 0 AND (text != '' OR ?2 = 0)
    ORDER BY created_at DESC, id DESC LIMIT -1 OFFSET ?1;
    ";

    self.get_all(qs, params![keep, spare])
  }

  /// The entries recorded before `at` (Unix ms), but those being transcribed, and those without
  /// text when `spare`.
  pub fn get_created_before(&self, at: i64, spare: bool) -> Result<Vec<Entry>> {
    let qs = "
    SELECT * FROM entries
    WHERE busy = 0 AND (text != '' OR ?2 = 0) AND created_at < ?1;
    ";

    self.get_all(qs, params![at, spare])
  }

  // MARK: Inserters

  /// Adds `entries` (their ids are not used) in one transaction; returns their ids.
  pub fn insert(&self, entries: &[Entry]) -> Result<Vec<i64>> {
    let qs = "
    INSERT INTO entries (
      created_at, duration_ms, audio_path, text, model, language, tried_model, busy, pasted,
      not_pasted
    ) VALUES (?1, ?2, ?3, ?4, ?5, ?6, ?7, ?8, ?9, ?10);
    ";

    let tx = self.db.unchecked_transaction()?;
    let mut ids = Vec::with_capacity(entries.len());
    for e in entries {
      tx.prepare_cached(qs)?.execute(params![
        e.created_at,
        e.duration_ms,
        e.audio_path,
        e.text,
        e.model,
        e.language,
        e.tried_model,
        e.busy,
        e.pasted,
        e.not_pasted,
      ])?;
      ids.push(tx.last_insert_rowid());
    }

    tx.commit()?;
    Ok(ids)
  }

  // MARK: Updater

  /// Entry `id` has `text`, from `model` in `language`. (Schema 1's `prev_*` columns, an undo
  /// of old, are not used.)
  pub fn update_text(
    &self,
    id: i64,
    text: &str,
    model: Option<&str>,
    language: Option<&str>,
  ) -> Result<()> {
    let qs = "UPDATE entries SET text = ?2, model = ?3, language = ?4, busy = 0 WHERE id = ?1;";
    self.db.prepare_cached(qs)?.execute(params![id, text, model, language])?;
    Ok(())
  }

  /// The entries naming one of `names` name no recording.
  pub fn update_without_audio(&self, names: &[String]) -> Result<()> {
    self.update_all("UPDATE entries SET audio_path = NULL WHERE audio_path = ?1;", names)
  }

  /// Entry `id` is being transcribed by `model`.
  pub fn mark_busy(&self, id: i64, model: &str) -> Result<()> {
    let qs = "UPDATE entries SET busy = 1, tried_model = ?2 WHERE id = ?1;";
    self.db.prepare_cached(qs)?.execute(params![id, model])?;
    Ok(())
  }

  /// The transcription of entry `id` ended without text: it keeps what it had.
  pub fn mark_idle(&self, id: i64) -> Result<()> {
    self.db.prepare_cached("UPDATE entries SET busy = 0 WHERE id = ?1;")?.execute([id])?;
    Ok(())
  }

  /// A run whose model did not even load did not try entry `id`.
  pub fn mark_untried(&self, id: i64) -> Result<()> {
    let qs = "UPDATE entries SET busy = 0, tried_model = NULL WHERE id = ?1;";
    self.db.prepare_cached(qs)?.execute([id])?;
    Ok(())
  }

  pub fn mark_pasted(&self, id: i64, pasted: bool, not_pasted: Option<&str>) -> Result<()> {
    let qs = "UPDATE entries SET pasted = ?2, not_pasted = ?3 WHERE id = ?1;";
    self.db.prepare_cached(qs)?.execute(params![id, pasted, not_pasted])?;
    Ok(())
  }

  /// Entries a crash left busy are not any more; returns how many.
  pub fn mark_interrupted(&self) -> Result<usize> {
    Ok(self.db.execute("UPDATE entries SET busy = 0 WHERE busy = 1;", [])?)
  }

  /// Entries an import added, once their recordings are in.
  pub fn mark_idle_entries(&self, ids: &[i64]) -> Result<()> {
    self.update_all("UPDATE entries SET busy = 0 WHERE id = ?1;", ids)
  }

  pub fn delete_entries(&self, ids: &[i64]) -> Result<()> {
    self.update_all("DELETE FROM entries WHERE id = ?1;", ids)
  }

  /// Every entry goes, and the pages they were on: nothing of them is left in the file. Returns
  /// how many there were; while another connection reads, none goes (an error).
  pub fn delete_all(&self) -> Result<usize> {
    self.checkpoint()?;
    let n = self.db.execute("DELETE FROM entries;", [])?;
    let scrubbed = self.db.execute_batch("VACUUM;").map_err(anyhow::Error::from);
    if let Err(e) = scrubbed.and_then(|()| self.checkpoint()) {
      warn!("history: deleted, but the old text may stay in its files: {e:#}");
    }

    Ok(n)
  }

  /// Empties the WAL into the file, waiting for the readers as long as the busy timeout.
  fn checkpoint(&self) -> Result<()> {
    let busy: i64 = self.db.query_row("PRAGMA wal_checkpoint(TRUNCATE);", [], |r| r.get(0))?;
    if busy != 0 {
      bail!("the history is being read: try again");
    }

    Ok(())
  }
}

// MARK: Recordings

/// A folder per local day of the recordings' start: a flat folder of a year's dictations is more
/// than Finder copes with. A day folder goes with its last recording.
pub struct Recordings {
  dir: PathBuf,
}

impl Recordings {
  pub fn open(home: &Path) -> Result<Self> {
    let dir = home.join(RECORDINGS_DIR);
    fs::create_dir_all(&dir).with_context(|| format!("create {}", dir.display()))?;
    Ok(Self { dir })
  }

  /// Where a new recording started at `at` (Unix ms) goes: its name as entries keep it, and its
  /// path. Never an existing file.
  pub fn new_file(&self, at: i64) -> (String, PathBuf) {
    self.new_file_besides(at, &HashSet::new())
  }

  /// [new_file](Self::new_file), not named `taken` either: names entries hold before their files
  /// are there (an import).
  pub fn new_file_besides(&self, at: i64, taken: &HashSet<String>) -> (String, PathBuf) {
    let day = day_of(at);
    for n in 0.. {
      let file = if n == 0 { format!("{at}.wav") } else { format!("{at}-{n}.wav") };
      let name = day.as_ref().map_or_else(|| file.clone(), |day| format!("{day}/{file}"));
      let path = self.dir.join(&name);
      if !taken.contains(&name) && !path.exists() {
        return (name, path);
      }
    }

    unreachable!()
  }

  /// Recording `name`'s path: `[YYYY-MM-DD/]<file>`, nothing that could point outside, so a damaged
  /// row cannot.
  pub fn path(&self, name: &str) -> Option<PathBuf> {
    let plain = |file: &str| Path::new(file).file_name().is_some_and(|n| n == file);
    let ok = match name.split_once('/') {
      Some((day, file)) => is_day(day) && plain(file),
      None => plain(name),
    };

    ok.then(|| self.dir.join(name))
  }

  /// Deletes recording `name` (one gone already is no error), and its day folder if that is left
  /// empty.
  pub fn remove(&self, name: &str) -> Result<()> {
    let Some(path) = self.path(name) else { return Ok(()) };
    match fs::remove_file(&path) {
      Err(e) if e.kind() != ErrorKind::NotFound => {
        return Err(e).with_context(|| format!("delete {}", path.display()));
      }
      _ => {}
    }

    let dir = path.parent().unwrap();
    if dir != self.dir {
      // Finder's `.DS_Store` does not keep it.
      let _ = fs::remove_file(dir.join(".DS_Store"));
      let _ = fs::remove_dir(dir);
    }

    Ok(())
  }

  /// Every recording, named as entries name them.
  pub fn list(&self) -> Result<Vec<String>> {
    let read = |dir: &Path| fs::read_dir(dir).with_context(|| format!("read {}", dir.display()));
    let mut found = Vec::new();
    for e in read(&self.dir)?.flatten() {
      let (Ok(name), Ok(kind)) = (e.file_name().into_string(), e.file_type()) else { continue };
      if kind.is_file() && name.ends_with(".wav") {
        found.push(name);
      } else if kind.is_dir() && is_day(&name) {
        for f in read(&e.path())?.flatten() {
          let file = f.file_name().into_string().unwrap_or_default();
          if file.ends_with(".wav") && f.file_type().is_ok_and(|t| t.is_file()) {
            found.push(format!("{name}/{file}"));
          }
        }
      }
    }

    Ok(found)
  }
}

/// The day folder of a recording started at `ms` (Unix ms): its local date, `YYYY-MM-DD`.
pub fn day_of(ms: i64) -> Option<String> {
  let (year, month, day) = local_time(ms)?.date();
  Some(format!("{year:04}-{month:02}-{day:02}"))
}

fn is_day(name: &str) -> bool {
  let digit = |(i, b): (usize, u8)| if i == 4 || i == 7 { b == b'-' } else { b.is_ascii_digit() };
  name.len() == 10 && name.bytes().enumerate().all(digit)
}

/// The start time (Unix ms) in recording `name`: `[YYYY-MM-DD/]<unix ms>[-<n>].wav`.
fn started_at(name: &str) -> Option<i64> {
  let file = name.rsplit('/').next()?;
  file.strip_suffix(".wav")?.split('-').next()?.parse().ok()
}

// MARK: Transfers

/// The homes whose saved history an export or an import works on now, once for each.
static TRANSFERS: Mutex<Vec<PathBuf>> = Mutex::new(Vec::new());

fn transfers() -> MutexGuard<'static, Vec<PathBuf>> {
  TRANSFERS.lock().unwrap_or_else(PoisonError::into_inner)
}

/// An export or an import of the saved history in a home, while it lives: [without_transfer]
/// does not run under it, and it waits for one that runs.
pub struct Transferring(PathBuf);

impl Transferring {
  pub fn begin(home: &Path) -> Self {
    transfers().push(home.to_owned());
    Self(home.to_owned())
  }
}

impl Drop for Transferring {
  fn drop(&mut self) {
    let mut homes = transfers();
    if let Some(i) = homes.iter().position(|h| *h == self.0) {
      homes.swap_remove(i);
    }
  }
}

/// `f`'s result unless an export or an import of the saved history in `home` runs (`None`); no
/// new one starts while `f` runs.
pub fn without_transfer<T>(home: &Path, f: impl FnOnce() -> T) -> Option<T> {
  let homes = transfers();
  if homes.iter().any(|h| h == home) {
    return None;
  }

  let done = f();
  drop(homes);
  Some(done)
}

// MARK: History

/// How long history is kept.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Default, Serialize, Deserialize)]
pub enum Retention {
  #[default]
  #[serde(rename = "unlimited")]
  Unlimited,
  /// The newest N entries.
  #[serde(rename = "count")]
  Count(u32),
  #[serde(rename = "3d")]
  Days3,
  #[serde(rename = "7d")]
  Days7,
  #[serde(rename = "2w")]
  Weeks2,
  #[serde(rename = "30d")]
  Days30,
  #[serde(rename = "3mo")]
  Months3,
  /// The last [IN_MEMORY] entries, in memory only: none is written to disk.
  #[serde(rename = "until_quit")]
  UntilQuit,
}

impl Retention {
  pub fn in_memory(self) -> bool {
    self == Self::UntilQuit
  }
}

pub struct History {
  pub db: Db,
  /// `None` in memory: no recordings are kept.
  pub recordings: Option<Recordings>,
}

impl History {
  /// The history saved in `home`.
  pub fn open(home: &Path) -> Result<Self> {
    let recordings = Recordings::open(home)?;
    let db = Db::open(&home.join(DB_FILE))?;
    Ok(Self { db, recordings: Some(recordings) })
  }

  /// The history of `home` kept until Wavo quits ([Db::open_memory]).
  pub fn open_memory(home: &Path) -> Result<Self> {
    Ok(Self { db: Db::open_memory(home)?, recordings: None })
  }

  /// The one in memory, or the saved one.
  pub fn open_as(home: &Path, in_memory: bool) -> Result<Self> {
    if in_memory { Self::open_memory(home) } else { Self::open(home) }
  }

  pub fn in_memory(&self) -> bool {
    self.recordings.is_none()
  }

  /// The entry's recording, if it has one still on disk.
  pub fn audio_file(&self, entry: &Entry) -> Option<PathBuf> {
    let name = entry.audio_path.as_deref()?;
    self.recordings.as_ref()?.path(name).filter(|p| p.is_file())
  }

  /// Deletes the recording `name`; in memory there is none.
  pub fn remove_recording(&self, name: &str) -> Result<()> {
    self.recordings.as_ref().map_or(Ok(()), |r| r.remove(name))
  }

  /// Deletes the history saved in `home`, its recordings first, while nothing writes it: the one
  /// in use or the one left on disk while the history is kept in memory. Returns how many entries
  /// it had; `None` while an export or an import of it runs ([Transferring]), which a new one waits
  /// for meanwhile.
  pub fn delete_saved(home: &Path) -> Result<Option<usize>> {
    without_transfer(home, || Self::delete_files(home)).transpose()
  }

  /// How many entries the history saved in `home` has; 0 without one, which this does not create.
  pub fn count_saved(home: &Path) -> Result<usize> {
    let file = home.join(DB_FILE);
    if !file.exists() {
      return Ok(0);
    }

    Ok(Db::open(&file)?.get_total()?.0)
  }

  /// Rows first: a failure leaves the recordings with their entries.
  fn delete_files(home: &Path) -> Result<usize> {
    let file = home.join(DB_FILE);
    let n = if file.exists() { Db::open(&file)?.delete_all()? } else { 0 };
    let dir = home.join(RECORDINGS_DIR);
    match fs::remove_dir_all(&dir) {
      Err(e) if e.kind() != ErrorKind::NotFound => {
        Err(e).with_context(|| format!("delete {}", dir.display()))
      }
      _ => Ok(n),
    }
  }

  /// Deletes entries `ids` and their recordings, each file first: the entry whose file cannot be
  /// deleted stays, with those after it. Returns the ids there were entries for.
  pub fn delete(&self, ids: &[i64]) -> Result<Vec<i64>> {
    let mut found = Vec::new();
    for &id in ids {
      let Some(entry) = self.db.get_entry(id)? else { continue };
      if let Some(name) = &entry.audio_path
        && let Err(e) = self.remove_recording(name)
      {
        self.db.delete_entries(&found)?;
        return Err(e);
      }

      found.push(id);
    }

    self.db.delete_entries(&found)?;
    Ok(found)
  }

  /// Applies `retention` at `now` (Unix ms); entries without text stay when `spare`, and do not
  /// count: their audio is all there is of them. Returns how many entries were removed. In memory
  /// the last [IN_MEMORY] stay whatever it says; the saved history is left alone by
  /// [Retention::UntilQuit].
  pub fn cleanup(&self, retention: Retention, now: i64, spare: bool) -> Result<usize> {
    let days = |n: i64| now - n * 24 * 60 * 60 * 1000;
    let retention = if self.in_memory() { Retention::Count(IN_MEMORY) } else { retention };
    let doomed = match retention {
      Retention::Unlimited | Retention::UntilQuit => return Ok(0),
      Retention::Count(n) => self.db.get_beyond_newest(n.max(1), spare)?,
      Retention::Days3 => self.db.get_created_before(days(3), spare)?,
      Retention::Days7 => self.db.get_created_before(days(7), spare)?,
      Retention::Weeks2 => self.db.get_created_before(days(14), spare)?,
      Retention::Days30 => self.db.get_created_before(days(30), spare)?,
      Retention::Months3 => self.db.get_created_before(days(90), spare)?,
    };

    let mut removed = Vec::new();
    for e in doomed {
      // An entry whose file cannot be deleted stays, to be tried again next time.
      match e.audio_path.as_deref().map(|name| self.remove_recording(name)) {
        Some(Err(err)) => warn!("{err:#}; its history entry stays"),
        _ => removed.push(e.id),
      }
    }

    self.db.delete_entries(&removed)?;
    Ok(removed.len())
  }

  /// Fixes up what a crash left behind (see the module docs); `now` stamps recordings whose start
  /// is unknown.
  pub fn recover(&self, now: i64) -> Result<()> {
    let Some(recordings) = &self.recordings else { return Ok(()) };
    let interrupted = self.db.mark_interrupted()?;
    let entries = self.db.get_entries()?;
    let gone: Vec<i64> = (entries.iter())
      .filter(|e| e.text.is_empty() && self.audio_file(e).is_none())
      .map(|e| e.id)
      .collect();
    self.db.delete_entries(&gone)?;

    let known: HashSet<&str> = entries.iter().filter_map(|e| e.audio_path.as_deref()).collect();
    let mut orphans = recordings.list()?;
    orphans.retain(|name| !known.contains(name.as_str()));
    orphans.sort();

    let mut adopted = Vec::new();
    for name in &orphans {
      let clip = read_wav(&recordings.dir.join(name)).map(Clip::analyze);
      match clip {
        Ok(clip) if clip.has_speech() => adopted.push(Entry {
          created_at: started_at(name).unwrap_or(now),
          duration_ms: clip.duration_ms(),
          audio_path: Some(name.clone()),
          ..Entry::default()
        }),
        _ => recordings.remove(name).unwrap_or_else(|e| warn!("{e:#}")),
      }
    }

    self.db.insert(&adopted)?;
    if interrupted + gone.len() + orphans.len() > 0 {
      let (n, gone, adopted) = (orphans.len(), gone.len(), adopted.len());
      info!("history recovered: {interrupted} interrupted, {gone} gone, {adopted} of {n} adopted");
    }

    Ok(())
  }
}

#[cfg(test)]
mod tests {
  use super::*;
  use crate::audio::WavSink;
  use crate::testing::{TempDir, entry_ids, tone, wav_count, write_wav};

  const DAY: i64 = 24 * 60 * 60 * 1000;
  /// 2026-10-09 00:00 UTC.
  const NOW: i64 = 1_791_504_000_000;

  /// An entry with `text` and a recording, `age` ms before [NOW].
  fn add(h: &History, age: i64, text: &str, busy: bool) -> (i64, PathBuf) {
    let (name, path) = h.recordings.as_ref().unwrap().new_file(NOW - age);
    write_wav(&path, &[0.1; 1_600]);
    let entry = Entry {
      created_at: NOW - age,
      audio_path: Some(name),
      text: text.into(),
      busy,
      ..Entry::default()
    };
    (h.db.insert(&[entry]).unwrap()[0], path)
  }

  #[test]
  fn transcribed_and_tried() {
    let dir = TempDir::new("history-text");
    let h = History::open(dir.path()).unwrap();
    let (id, _) = add(&h, 0, "", true);
    h.db.mark_busy(id, "gigaam").unwrap();
    h.db.update_text(id, "Привет", Some("gigaam"), Some("ru")).unwrap();
    h.db.mark_busy(id, "whisper").unwrap();
    h.db.mark_idle(id).unwrap();
    let e = h.db.get_entry(id).unwrap().unwrap();
    let got = (e.text.as_str(), e.model.as_deref(), e.tried_model.as_deref(), e.busy);
    assert_eq!(got, ("Привет", Some("gigaam"), Some("whisper"), false));
  }

  #[test]
  fn deletes_several_with_their_recordings() {
    let dir = TempDir::new("history-delete");
    let h = History::open(dir.path()).unwrap();
    let (ids, wavs): (Vec<i64>, Vec<PathBuf>) =
      (0..3).map(|i| add(&h, i * 1_000, "text", false)).unzip();

    // One that isn't there is skipped.
    assert_eq!(h.delete(&[ids[0], ids[2], 404]).unwrap(), [ids[0], ids[2]]);
    assert_eq!(entry_ids(dir.path()), [ids[1]]);
    assert!(!wavs[0].exists() && wavs[1].exists() && !wavs[2].exists());
  }

  #[test]
  fn pages_are_newest_first_and_searched_in_any_case() {
    let dir = TempDir::new("history-page");
    let h = History::open(dir.path()).unwrap();
    let texts = ["Добрый день.", "Ещё раз", "hello World", "ДОБРЫЙ вечер", "", "еще одно"];
    let ids: Vec<i64> = (0..).zip(texts).map(|(i, t)| add(&h, i * 1_000, t, false).0).collect();
    let page = |search: &str, limit| -> Vec<i64> {
      h.db.get_page(search, limit).unwrap().iter().map(|e| e.id).collect()
    };

    assert_eq!(page("", 100), ids);
    assert_eq!(page("", 2), ids[..2]);
    assert_eq!(page("добрый", 100), [ids[0], ids[3]]);
    assert_eq!(page("WORLD", 100), [ids[2]]);
    assert_eq!(page("ещё", 100), [ids[1], ids[5]]);
    assert!(page("%", 100).is_empty());
  }

  #[test]
  fn retention_by_count_and_age() {
    let dir = TempDir::new("history-retention");
    let h = History::open(dir.path()).unwrap();
    let ages = [DAY, 3 * DAY - 1, 3 * DAY + 1, 15 * DAY, 91 * DAY];
    let entries: Vec<(i64, PathBuf)> = ages.iter().map(|&a| add(&h, a, "text", false)).collect();
    let (busy, _) = add(&h, 400 * DAY, "", true);
    add(&h, 400 * DAY, "", false);

    assert_eq!(h.cleanup(Retention::Months3, NOW, true).unwrap(), 1, "nor one without text");
    assert!(!entries[4].1.exists());
    assert_eq!(h.cleanup(Retention::Days3, NOW, false).unwrap(), 3);
    assert_eq!(entry_ids(dir.path()), [entries[0].0, entries[1].0, busy]);
    assert_eq!(wav_count(&dir.path().join(RECORDINGS_DIR)), 3);

    // A busy one is neither removed nor counted; zero keeps one.
    assert_eq!(h.cleanup(Retention::Count(1), NOW, false).unwrap(), 1);
    assert_eq!(h.cleanup(Retention::Count(0), NOW, false).unwrap(), 0);
    assert_eq!(entry_ids(dir.path()), [entries[0].0, busy]);
  }

  /// A busy entry, recordings without an entry (with speech, without, unreadable), and an entry
  /// without text whose recording is gone.
  #[test]
  fn recovers_what_a_crash_left() {
    let dir = TempDir::new("history-recover");
    let h = History::open(dir.path()).unwrap();
    let (stuck, _) = add(&h, 0, "", true);
    let (gone, gone_wav) = add(&h, DAY, "", false);
    fs::remove_file(gone_wav).unwrap();

    // Killed while recording: no finalize, the header written with the samples.
    let r = h.recordings.as_ref().unwrap();
    let (name, path) = r.new_file(NOW + 5);
    let mut sink = WavSink::create(&path).unwrap();
    sink.write(&tone(1.5, 0.5)).unwrap();
    mem::forget(sink);
    let (_, silent) = r.new_file(NOW + 6);
    write_wav(&silent, &[0.0; 16_000]);
    let (_, broken) = r.new_file(NOW + 7);
    fs::write(&broken, b"RIFF....WAVE").unwrap();

    h.recover(NOW + 10).unwrap();
    assert!(!h.db.get_entry(stuck).unwrap().unwrap().busy);
    assert_eq!(h.db.get_entry(gone).unwrap(), None);
    let adopted = h.db.get_entries().unwrap().pop().unwrap();
    assert_eq!((adopted.audio_path.as_deref(), adopted.created_at), (Some(name.as_str()), NOW + 5));
    assert_eq!(adopted.duration_ms, 1_500);
    assert!(!silent.exists() && !broken.exists());
  }

  /// In memory: the last [IN_MEMORY] whatever the retention says, nothing on disk, and the
  /// connections of the process share it; the saved history is left alone.
  #[test]
  fn in_memory_keeps_the_last_ones() {
    let dir = TempDir::new("history-memory");
    let saved = History::open(dir.path()).unwrap();
    let (kept, wav) = add(&saved, 0, "saved", false);
    let h = History::open_memory(dir.path()).unwrap();
    let other = History::open_memory(dir.path()).unwrap();
    let before = other.db.changes();
    let entries: Vec<Entry> = (0..25)
      .map(|i| Entry { created_at: NOW + i, text: format!("text {i}"), ..Entry::default() })
      .collect();
    h.db.insert(&entries).unwrap();
    assert_ne!(other.db.changes(), before, "another connection hears of it");

    assert_eq!(h.cleanup(Retention::Unlimited, NOW, false).unwrap(), 5);
    let page = other.db.get_page("", 100).unwrap();
    let texts: Vec<&str> = page.iter().map(|e| e.text.as_str()).collect();
    assert_eq!((texts.len(), texts[0], texts[19]), (20, "text 24", "text 5"));
    assert!(h.in_memory() && h.audio_file(&page[0]).is_none());
    assert_eq!(saved.cleanup(Retention::UntilQuit, NOW, false).unwrap(), 0);
    assert_eq!((entry_ids(dir.path()), wav.exists()), (vec![kept], true));

    // Another home has its own.
    let elsewhere = TempDir::new("history-memory-other");
    assert!(History::open_memory(elsewhere.path()).unwrap().db.get_page("", 1).unwrap().is_empty());
    assert_eq!(fs::read_dir(elsewhere.path()).unwrap().count(), 0, "nothing on disk");
  }

  /// The saved history goes with its recordings, and nothing of its texts stays in the file; one
  /// that can't go keeps both.
  #[test]
  fn deletes_the_saved_history() {
    let dir = TempDir::new("history-delete-saved");
    assert_eq!(History::count_saved(dir.path()).unwrap(), 0);
    assert!(!dir.path().join(DB_FILE).exists(), "not created by the count");
    let h = History::open(dir.path()).unwrap();
    for i in 0..3 {
      add(&h, i * 1_000, "a secret to forget", false);
    }

    // Open, its writes still in the WAL.
    assert_eq!(History::count_saved(dir.path()).unwrap(), 3);
    let import = Transferring::begin(dir.path());
    assert_eq!(History::delete_saved(dir.path()).unwrap(), None, "not under an import");
    assert_eq!(entry_ids(dir.path()).len(), 3);
    drop(import);
    // A reader in the middle of a read: the WAL can't be emptied, so nothing goes.
    let reader = Connection::open(dir.path().join(DB_FILE)).unwrap();
    reader.execute_batch("BEGIN;").unwrap();
    reader.query_row("SELECT COUNT(*) FROM entries;", [], |r| r.get::<_, i64>(0)).unwrap();
    let busy = History::delete_saved(dir.path()).unwrap_err();
    assert!(format!("{busy:#}").contains("being read"), "{busy:#}");
    assert_eq!(History::count_saved(dir.path()).unwrap(), 3, "the rows stay");
    assert_eq!(wav_count(&dir.path().join(RECORDINGS_DIR)), 3, "the recordings too");
    reader.execute_batch("COMMIT;").unwrap();
    assert_eq!(History::delete_saved(dir.path()).unwrap(), Some(3));
    assert!(entry_ids(dir.path()).is_empty() && !dir.path().join(RECORDINGS_DIR).exists());
    let bytes = fs::read(dir.path().join(DB_FILE)).unwrap();
    assert!(!bytes.windows(6).any(|w| w == b"secret"), "the text is gone from the file");
    assert_eq!(History::count_saved(dir.path()).unwrap(), 0);
    assert_eq!(History::delete_saved(dir.path()).unwrap(), Some(0), "nothing left");
  }

  #[test]
  fn paths_stay_inside_the_recordings_directory() {
    let dir = TempDir::new("history-paths");
    let r = Recordings::open(dir.path()).unwrap();
    for good in ["handy-1.wav", "2026-10-09/1.wav"] {
      assert_eq!(r.path(good), Some(r.dir.join(good)), "{good}");
    }

    for bad in
      ["../history.db", "/etc/passwd", "..", "", "a/b.wav", "2026-10-09/../x", "2026-1-09/1.wav"]
    {
      assert_eq!(r.path(bad), None, "{bad}");
    }
  }
}
