// Copyright (c) vladkens | MIT License | https://github.com/vladkens/wavo-app

//! Updates in place with [shipo]: a signed feed beside each release on GitHub, checked at launch
//! and once a day while automatic checks are on, and when the person asks. What the person sees
//! is Sparkle's: a row in the menu says what the [Updater] has, and it and the settings' Check for
//! Updates open its popover, which offers the release, shows the download and the restart, or why
//! it failed. Nothing opens by itself: an update found waits in the menu. Where the app
//! can't update (a build, a .deb's, a folder the person can't write, a [dev] build), none of it
//! shows.
//!
//! The [Updater] is the state without the network: the app runs shipo's check, download and
//! install on threads of its own and brings each result back to it.

use std::time::{Duration, SystemTime};

use shipo::{Error, Feed, Release};

/// `update.txt` beside the latest release's files, which CI's publish job writes and signs
/// (`make pack`'s `shipo release --tag`); `latest` is never the dev pre-release. The public keys
/// `shipo keygen` printed: the working one, then the spare. Fakeable: `SHIPO_FAKE_UPDATE=1.2.0`
/// (shipo's readme's Fake update) shows the updater in any build, with no release or network.
pub const FEED: Feed = Feed::new(
  "https://github.com/vladkens/wavo-app/releases/latest/download/update.txt",
  &[
    "9ef558b726bcca12c391391bf02432ac13da1e5f9c986fb6077c9600d843b242",
    "14eb5d25ae6eaea5871a01e705cd5b74ef0791fe99ecb2a16556ec20e7aa14b0",
  ],
)
.fakeable();

/// An automatic check once a day; one that got no answer is tried again at the next [TICK].
const DAY: Duration = Duration::from_secs(24 * 60 * 60);
/// How often the app asks whether a check is [Updater::due]: a timer would stop while the Mac
/// sleeps.
pub const TICK: Duration = Duration::from_secs(60 * 60);

/// A dev build's version, a pre-release (`v0.1.0-5-gabc`), which takes no update: shipo's
/// [check](shipo::check) refuses it, and its [supported](shipo::supported) doesn't tell.
pub fn dev(version: &str) -> bool {
  version.contains('-')
}

/// A check's answer as the [Updater] takes it: a missing feed (404), as before the first release,
/// is nothing newer; another error is its text ([why]), a feed whose content or signature is wrong
/// too, so that a broken release shows to the person who checks.
pub fn found(checked: shipo::Result<Option<Release>>) -> Result<Option<Release>, String> {
  checked.or_else(|e| match e {
    Error::Http { status: Some(404), .. } => Ok(None),
    _ => Err(why(&e)),
  })
}

/// An error's text as the window shows it: a request's without its URL, which the log has.
pub fn why(e: &Error) -> String {
  match e {
    Error::Http { message, .. } => message.clone(),
    _ => e.to_string(),
  }
}

/// `v1.2.0`, as the app shows a version.
pub fn shown(version: &str) -> String {
  format!("v{}", version.trim_start_matches('v'))
}

/// The whole percent of `done` bytes of `total`: a download tells the app only when it changes.
pub fn percent(done: u64, total: u64) -> u8 {
  (done.saturating_mul(100) / total.max(1)).min(100) as u8
}

// MARK: State

/// What the updater shows, in its menu item and its window.
#[derive(Clone, Debug, PartialEq)]
pub enum State {
  /// Nothing: no answer yet, nothing newer, or the newer one put off or skipped.
  Idle,
  /// A check the person asked for runs; an automatic one shows nothing.
  Checking,
  /// The check the person asked for found nothing newer.
  UpToDate,
  Available(Release),
  /// With the whole percent done.
  Downloading(Release, u8),
  /// Downloaded: the app puts it in place once no dictation runs, and the new version starts.
  Restarting(Release),
  /// Why the check, the download or the install failed: with the release when it was its
  /// download or install, which Retry downloads again; else Retry checks again.
  Failed(Option<Release>, String),
  /// Why the update that started this app failed ([shipo::finish]): this one is the old version.
  /// No automatic check runs until the person has seen it; Retry checks again.
  Relaunched(String),
}

impl State {
  /// The release being downloaded or put in place.
  fn busy(&self) -> bool {
    matches!(self, State::Downloading(..) | State::Restarting(_))
  }
}

/// The state, and when to check.
#[derive(Debug)]
pub struct Updater {
  pub state: State,
  /// A check runs: whether the person waits for it in the window.
  checking: Option<bool>,
  /// When a check last got an answer.
  answered: Option<SystemTime>,
  /// The app can't update itself: nothing shows and no check runs.
  off: bool,
}

impl Updater {
  /// `on`: the app updates itself, as decided at launch: shipo's [supported](shipo::supported)
  /// and not a [dev] build, or shipo [faking](shipo::faking).
  pub fn new(on: bool) -> Self {
    Self { state: State::Idle, checking: None, answered: None, off: !on }
  }

  /// What the menu item and the window show, `None` when the app can't update.
  pub fn showing(&self) -> Option<&State> {
    (!self.off).then_some(&self.state)
  }

  /// An automatic check: none answered yet, or the last a day before `now` (or after it, the clock
  /// set back); none while a failed relaunch waits for the person to see it.
  pub fn due(&self, now: SystemTime) -> bool {
    let old = |t: SystemTime| now.duration_since(t).map_or(true, |d| d >= DAY);
    let relaunched = matches!(self.state, State::Relaunched(_));
    !self.off && !relaunched && self.checking.is_none() && self.answered.is_none_or(old)
  }

  /// Whether to start a check: not while one runs, which the person's joins, or while an update is
  /// on its way. The person's shows Checking.
  pub fn check(&mut self, manual: bool) -> bool {
    if self.off || self.state.busy() {
      return false;
    }

    if manual {
      self.state = State::Checking;
    }

    let start = self.checking.is_none();
    self.checking = Some(manual || self.checking == Some(true));
    start
  }

  /// A menu item opened the window: whether to start a check, when there is nothing to show but
  /// how one goes (a failure shows first, Retry checks).
  pub fn open(&mut self) -> bool {
    matches!(self.state, State::Idle | State::UpToDate) && self.check(true)
  }

  /// A check's answer at `now` ([found]): the newer release, none, or why the check failed, which
  /// is tried again at the next [TICK]. A newer release shows unless it is the version `skipped`
  /// and nobody asked; nothing newer takes back an offer the feed no longer makes; nothing newer
  /// and an error show only to the person waiting in the window. A failed download or install
  /// stays until the person sees it.
  pub fn checked(
    &mut self,
    found: Result<Option<Release>, String>,
    skipped: Option<&str>,
    now: SystemTime,
  ) {
    let Some(manual) = self.checking.take() else { return };
    if found.is_ok() {
      self.answered = Some(now);
    }

    let failed = matches!(self.state, State::Failed(Some(_), _));
    if self.state.busy() || failed && !manual {
      return;
    }

    let offered = matches!(self.state, State::Available(_));
    self.state = match found {
      Ok(Some(r)) if manual || skipped != Some(&r.version) => State::Available(r),
      Ok(_) if manual => State::UpToDate,
      Ok(_) if offered => State::Idle,
      Err(e) if manual => State::Failed(None, e),
      _ => return,
    };
  }

  /// Install, or Retry after a failed download or install: the release to download.
  pub fn install(&mut self) -> Option<Release> {
    let (State::Available(r) | State::Failed(Some(r), _)) = &self.state else { return None };
    let r = r.clone();
    self.state = State::Downloading(r.clone(), 0);
    Some(r)
  }

  /// The download's whole percent ([percent]).
  pub fn progress(&mut self, done: u8) {
    if let State::Downloading(_, at) = &mut self.state {
      *at = done;
    }
  }

  pub fn downloaded(&mut self) {
    if let State::Downloading(r, _) = &self.state {
      self.state = State::Restarting(r.clone());
    }
  }

  /// The download or the install failed, `why`.
  pub fn failed(&mut self, why: String) {
    if let State::Downloading(r, _) | State::Restarting(r) = &self.state {
      self.state = State::Failed(Some(r.clone()), why);
    }
  }

  /// The update that started this app failed, `why` ([shipo::finish]).
  pub fn relaunched(&mut self, why: String) {
    self.state = State::Relaunched(why);
  }

  /// The popover closed: what it said about a check or a relaunch is done with, and a check the
  /// person waited for goes on quietly; a release on offer or on its way, or its failure, stays in
  /// the menu.
  pub fn closed(&mut self) {
    if self.checking == Some(true) {
      self.checking = Some(false);
    }

    let said = matches!(self.state, State::Failed(None, _) | State::Relaunched(_));
    if said || matches!(self.state, State::Checking | State::UpToDate) {
      self.state = State::Idle;
    }
  }
}

/// What the person chose in Check for Updates' popover.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Act {
  Install,
  /// The download again, or the check when it was the check that failed.
  Retry,
  /// The release's notes, its `notes` page, which the app opens.
  Notes,
}

/// An error's text as a sentence: its first letter capital.
pub fn sentence(s: &str) -> String {
  let mut chars = s.chars();
  chars.next().map(|c| c.to_uppercase().chain(chars).collect()).unwrap_or_default()
}

#[cfg(test)]
mod tests {
  use super::*;

  const NOW: SystemTime = SystemTime::UNIX_EPOCH;
  /// macOS' text for a request with no network.
  const OFFLINE: &str = "The Internet connection appears to be offline.";

  fn r(v: &str) -> Release {
    Release::test(v)
  }

  fn newer(v: &str) -> Result<Option<Release>, String> {
    Ok(Some(r(v)))
  }

  fn error() -> Result<Option<Release>, String> {
    Err("offline".into())
  }

  /// `u` after an automatic or a manual check answered `found`.
  fn checked(
    u: &mut Updater,
    manual: bool,
    found: Result<Option<Release>, String>,
    skipped: Option<&str>,
  ) {
    assert!(u.check(manual));
    u.checked(found, skipped, NOW);
  }

  #[test]
  fn a_dev_build_takes_no_update() {
    assert!(dev("v0.1.0-5-gabc") && dev("1.2.0-rc.1"));
    assert!(!dev("v0.1.0") && !dev("1.2.0"));
  }

  /// A missing feed is nothing newer; another error shows its text, a bad feed's too.
  #[test]
  fn a_missing_feed_is_nothing_newer() {
    let url = FEED.url.to_owned();
    let http =
      |status, message: &str| Error::Http { url: url.clone(), status, message: message.into() };
    assert_eq!(found(Err(http(Some(404), "HTTP 404"))), Ok(None));
    let bad = [
      (Error::Feed("its version line is repeated".into()), "invalid feed: its version line"),
      (Error::Signature("no key of the app verifies it".into()), "bad feed signature: no key"),
    ];
    for (e, want) in bad {
      assert!(found(Err(e)).is_err_and(|e| e.starts_with(want)), "{want}");
    }

    let errors = [
      (http(Some(503), "HTTP 503"), "HTTP 503".into()),
      (http(None, OFFLINE), OFFLINE.into()),
      (Error::Keys, "the app has no public key for its feed, or a malformed one".into()),
      (Error::Unsupported("no libcurl".into()), "can't update in place: no libcurl".into()),
    ];
    for (e, text) in errors {
      assert_eq!(found(Err(e)), Err(text));
    }

    assert_eq!(found(Ok(Some(r("1.2.0")))), newer("1.2.0"));
    assert_eq!(found(Ok(None)), Ok(None));
  }

  #[test]
  fn the_feed_has_valid_keys() {
    assert!(FEED.url.starts_with("https://") && !FEED.keys.is_empty());
    for key in FEED.keys {
      assert!(key.len() == 64 && key.bytes().all(|b| b.is_ascii_hexdigit()), "{key}");
    }

    // Read with no network: valid keys get past `Keys`, and the signature is what fails.
    let read = FEED.read(b"version 1\nsig 00\n", "0.1.0").unwrap_err();
    assert!(matches!(read, Error::Signature(_)), "{read}");
  }

  #[test]
  fn the_percent_is_whole() {
    let got = [(0, 100), (419, 1_000), (999, 1_000), (1_000, 1_000), (5, 0), (u64::MAX, 2)];
    assert_eq!(got.map(|(done, total)| percent(done, total)), [0, 41, 99, 100, 100, 100]);
  }

  #[test]
  fn an_automatic_check_is_due_daily_and_after_a_failure() {
    let mut u = Updater::new(true);
    assert!(u.due(NOW), "at launch");
    assert!(u.check(false));
    assert!(!u.due(NOW) && !u.check(false), "one at a time");
    u.checked(error(), None, NOW);
    assert!(u.due(NOW), "no answer: again at the next tick");

    checked(&mut u, false, Ok(None), None);
    assert!(!u.due(NOW + DAY - Duration::from_secs(1)) && u.due(NOW + DAY));
    assert!(u.due(NOW - Duration::from_secs(1)), "the clock set back");
  }

  /// An app that can't update shows nothing and checks nothing; one that can shows a failed check
  /// the person asked for.
  #[test]
  fn an_app_that_cant_update_shows_nothing() {
    let mut u = Updater::new(false);
    assert_eq!(u.showing(), None);
    assert!(!u.due(NOW) && !u.check(true) && !u.open());

    let mut u = Updater::new(true);
    assert_eq!(u.showing(), Some(&State::Idle));
    checked(&mut u, true, error(), None);
    assert_eq!(u.showing(), Some(&State::Failed(None, "offline".into())));
  }

  #[test]
  fn an_automatic_check_shows_only_what_is_new() {
    let mut u = Updater::new(true);
    checked(&mut u, false, Ok(None), None);
    checked(&mut u, false, error(), None);
    checked(&mut u, false, newer("1.2.0"), Some("1.2.0"));
    assert_eq!(u.state, State::Idle, "nothing new, offline, skipped: quiet");

    checked(&mut u, false, newer("1.3.0"), Some("1.2.0"));
    assert_eq!(u.state, State::Available(r("1.3.0")));
    checked(&mut u, false, error(), None);
    assert_eq!(u.state, State::Available(r("1.3.0")), "offline: the offer stays");
    checked(&mut u, false, Ok(None), None);
    assert_eq!(u.state, State::Idle, "the feed took it back");
  }

  /// The menu item opens the window with a check when there is nothing else to show; the check
  /// says how it went until the window closes.
  #[test]
  fn opening_the_window_checks_and_says_how_it_went() {
    let mut u = Updater::new(true);
    assert!(u.open());
    assert_eq!(u.state, State::Checking);
    u.checked(Ok(None), None, NOW);
    assert_eq!(u.state, State::UpToDate);
    u.closed();
    assert_eq!(u.state, State::Idle);

    // An error shows, Retry checks again.
    assert!(u.open());
    u.checked(error(), None, NOW);
    assert_eq!(u.state, State::Failed(None, "offline".into()));
    assert!(!u.open(), "the failure shows first");
    assert_eq!(u.install(), None, "nothing to download: Retry checks again");
    assert!(u.check(true));
    u.checked(newer("1.2.0"), Some("1.2.0"), NOW);
    assert_eq!(u.state, State::Available(r("1.2.0")), "asked, a skipped one shows too");
    assert!(!u.open(), "the offer shows as it is");
    u.closed();
    assert_eq!(u.state, State::Available(r("1.2.0")), "the menu keeps it");
  }

  /// The window closed during the person's check: it goes on quietly.
  #[test]
  fn a_check_left_goes_on_quietly() {
    let mut u = Updater::new(true);
    assert!(u.open());
    u.closed();
    assert_eq!(u.state, State::Idle);
    assert!(!u.check(false), "it still runs");
    u.checked(Ok(None), None, NOW);
    assert_eq!(u.state, State::Idle, "nothing newer: quiet");

    assert!(u.open());
    u.closed();
    u.checked(newer("1.2.0"), None, NOW);
    assert_eq!(u.state, State::Available(r("1.2.0")), "a release still shows in the menu");
  }

  #[test]
  fn the_persons_check_joins_an_automatic_one() {
    let mut u = Updater::new(true);
    assert!(u.check(false));
    assert!(!u.open(), "no second thread");
    assert_eq!(u.state, State::Checking);
    u.checked(Ok(None), None, NOW);
    assert_eq!(u.state, State::UpToDate);
  }

  #[test]
  fn an_install_downloads_restarts_or_fails_with_retry() {
    let mut u = Updater::new(true);
    assert_eq!(u.install(), None);
    checked(&mut u, false, newer("1.2.0"), None);
    assert_eq!(u.install(), Some(r("1.2.0")));
    assert_eq!(u.state, State::Downloading(r("1.2.0"), 0));
    assert!(!u.check(true) && !u.check(false) && !u.open(), "no check while it downloads");
    u.progress(percent(41_990, 100_000));
    assert_eq!(u.state, State::Downloading(r("1.2.0"), 41));
    u.closed();
    assert_eq!(u.state, State::Downloading(r("1.2.0"), 41), "hidden, it goes on");

    let e = "1.2.0 is not the file";
    u.failed(e.into());
    let failed = State::Failed(Some(r("1.2.0")), e.into());
    assert_eq!(u.state, failed);
    checked(&mut u, false, newer("1.2.0"), None);
    assert_eq!(u.state, failed, "an automatic check leaves the failure be");
    assert_eq!(u.install(), Some(r("1.2.0")), "Retry");
    u.downloaded();
    assert_eq!(u.state, State::Restarting(r("1.2.0")));
    u.failed(e.into());
    u.closed();
    assert_eq!(u.state, failed, "the menu keeps a failure");

    // The update that started this app failed: Retry checks again.
    u.relaunched("the new app did not start".into());
    assert_eq!(u.state, State::Relaunched("the new app did not start".into()));
    assert_eq!(u.install(), None);
    u.closed();
    assert_eq!(u.state, State::Idle, "said once");

    // A check answered during the download leaves it be.
    checked(&mut u, false, newer("1.2.0"), None);
    assert!(u.check(false));
    u.install();
    u.checked(newer("1.3.0"), None, NOW);
    assert_eq!(u.state, State::Downloading(r("1.2.0"), 0));
  }

  /// The update that started this app failed: no automatic check runs while the failure shows,
  /// so it stays until the person has seen it; the next tick after offers the release.
  #[test]
  fn a_failed_relaunch_shows_until_seen() {
    let why = "installing the update: the new version didn't start";
    let mut u = Updater::new(true);
    u.relaunched(why.into());
    assert!(!u.due(NOW), "not the launch's check");
    assert!(!u.open(), "the failure shows first");
    assert_eq!(u.state, State::Relaunched(why.into()));
    u.closed();
    assert_eq!(u.state, State::Idle, "seen");
    assert!(u.due(NOW), "the next tick's");
    checked(&mut u, false, newer("1.2.0"), None);
    assert_eq!(u.state, State::Available(r("1.2.0")));
    assert!(!u.due(NOW), "answered");

    // Retry checks again.
    u.relaunched(why.into());
    assert_eq!(u.install(), None);
    assert!(u.check(true));
    u.checked(newer("1.2.0"), None, NOW);
    assert_eq!(u.state, State::Available(r("1.2.0")));
  }
}
