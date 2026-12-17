// Copyright (c) vladkens | MIT License | https://github.com/vladkens/wavo-app

//! Calls, for the Meetings tab's Record calls automatically and Stop recording when the call ends:
//! they press the menu's Record Meeting and Stop Recording. A call is an app other than Wavo that
//! records the microphone and plays sound for [START], unbroken; it goes on while an app in it
//! records or plays, as some let the microphone go while muted, and ends once none has done either
//! for [END]. Dictation and voice notes only record, so they are no call, nor is a camera alone.
//! macOS reads Core Audio's processes ([macos]); Windows and Linux have no calls yet.

use std::collections::BTreeMap;
use std::path::{Path, PathBuf};
use std::time::{Duration, Instant};

use tracing::info;

use crate::menu::Action;

#[cfg(target_os = "macos")]
pub mod macos;

const START: Duration = Duration::from_secs(5);
const END: Duration = Duration::from_secs(20);

/// An app's audio at a look: any of its processes records, any plays.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Sample {
  /// Its outermost `.app` ([outermost_app]), else its process's bundle id.
  pub app: String,
  pub input: bool,
  pub output: bool,
}

/// The rule over timed samples, and the button it presses.
#[derive(Debug, Default)]
pub struct Calls {
  /// The apps that record or are in the call.
  apps: BTreeMap<String, Seen>,
  /// A call was on at the last step.
  pub on: bool,
  /// The meeting recording now saw a call.
  saw_call: bool,
}

#[derive(Debug)]
struct Seen {
  /// Recording and playing since, unbroken.
  both: Option<Instant>,
  /// Last seen recording or playing.
  sound: Instant,
  call: bool,
}

impl Calls {
  /// The apps' audio at `now` (an app not in `samples` neither records nor plays), whether a
  /// meeting records, and the two settings. A call's start records unless a meeting already does;
  /// its end stops a recording that saw it. A recording stopped during a call starts again only
  /// with the next one.
  pub fn step(
    &mut self,
    now: Instant,
    samples: &[Sample],
    recording: bool,
    (record, stop): (bool, bool),
  ) -> Option<Action> {
    for s in samples.iter().filter(|s| s.input) {
      self.apps.entry(s.app.clone()).or_insert(Seen { both: None, sound: now, call: false });
    }

    for (app, seen) in &mut self.apps {
      let s = samples.iter().find(|s| s.app == *app);
      let (input, output) = s.map_or((false, false), |s| (s.input, s.output));
      if input || output {
        seen.sound = now;
      }

      seen.both = if input && output { seen.both.or(Some(now)) } else { None };
      let call = match seen.call {
        false => seen.both.is_some_and(|t| now.duration_since(t) >= START),
        true => now.duration_since(seen.sound) < END,
      };
      if call != seen.call {
        info!("calls: {app} {}", if call { "is in a call" } else { "left the call" });
        seen.call = call;
      }
    }

    self.apps.retain(|app, seen| seen.call || samples.iter().any(|s| s.input && s.app == *app));
    let on = self.apps.values().any(|s| s.call);
    let (started, ended) = (on && !self.on, !on && self.on);
    self.on = on;
    self.saw_call = recording && (self.saw_call || on);
    match () {
      _ if started && record && !recording => Some(Action::RecordMeeting),
      _ if ended && stop && self.saw_call => Some(Action::StopMeeting),
      _ => None,
    }
  }
}

/// The outermost `.app` an executable is in: a helper's app, `/Applications/Helium.app` for
/// `/Applications/Helium.app/Contents/Frameworks/…/Helium Helper.app/Contents/MacOS/Helium Helper`.
fn outermost_app(exe: &Path) -> Option<PathBuf> {
  let mut app = PathBuf::new();
  for part in exe.components() {
    app.push(part);
    if part.as_os_str().to_string_lossy().ends_with(".app") {
      return Some(app);
    }
  }

  None
}

#[cfg(test)]
mod tests {
  use super::*;

  const ON: (bool, bool) = (true, true);

  fn sample(app: &str, input: bool, output: bool) -> Sample {
    Sample { app: app.into(), input, output }
  }

  /// Steps every 2 s from `t0` through the samples, each with whether a meeting records: the
  /// seconds a button was pressed at, and which.
  fn run(
    calls: &mut Calls,
    steps: &[(Vec<Sample>, bool)],
    settings: (bool, bool),
  ) -> Vec<(u64, Action)> {
    let t0 = Instant::now();
    let mut pressed = Vec::new();
    for (i, (samples, recording)) in steps.iter().enumerate() {
      let at = 2 * i as u64;
      let now = t0 + Duration::from_secs(at);
      if let Some(action) = calls.step(now, samples, *recording, settings) {
        pressed.push((at, action));
      }
    }

    pressed
  }

  /// `n` steps of the same samples.
  fn steps(n: usize, samples: &[Sample], recording: bool) -> Vec<(Vec<Sample>, bool)> {
    vec![(samples.to_vec(), recording); n]
  }

  /// An app that records and plays 5 s is a call: Record Meeting; it ends 20 s after the app last
  /// recorded or played, the microphone alone kept: Stop Recording, then nothing more.
  #[test]
  fn a_call_records_and_stops() {
    let call = [sample("Helium", true, true)];
    let mut s = steps(4, &call, false);
    s.extend(steps(4, &call, true));
    // The app keeps the microphone without playing, then lets it go.
    s.extend(steps(2, &[sample("Helium", true, false)], true));
    s.extend(steps(12, &[], true));
    s.extend(steps(3, &[], false));
    let mut calls = Calls::default();
    let pressed = run(&mut calls, &s, ON);
    // Both from 0 s, 5 s at 6 s; last recorded at 18 s, 20 s after at 38 s.
    assert_eq!(pressed, [(6, Action::RecordMeeting), (38, Action::StopMeeting)]);
    assert!(calls.apps.is_empty());
  }

  /// Recording alone (a dictation, a voice note), playing alone (music), a camera's app without
  /// sound, or both for less than 5 s or not unbroken: no call.
  #[test]
  fn no_call_without_both_for_5_s() {
    let cases = [
      steps(10, &[sample("Notes", true, false)], false),
      steps(10, &[sample("Music", false, true)], false),
      steps(10, &[sample("Music", false, true), sample("Notes", true, false)], false),
      steps(2, &[sample("Zoom", true, true)], false),
      vec![[steps(2, &[sample("Zoom", true, true)], false), steps(1, &[], false)].concat(); 4]
        .concat(),
    ];
    for (i, s) in cases.iter().enumerate() {
      assert_eq!(run(&mut Calls::default(), s, ON), [], "case {i}");
    }
  }

  /// A meeting recording by hand when the call starts goes on: no second one. Its end stops it,
  /// as it saw the call; one started after the call's end does not stop by itself.
  #[test]
  fn a_recording_by_hand_stops_with_the_call_it_saw() {
    let call = [sample("Zoom", true, true)];
    let mut s = steps(5, &call, true);
    s.extend(steps(11, &[], true));
    s.extend(steps(5, &[], true));
    assert_eq!(run(&mut Calls::default(), &s, ON), [(28, Action::StopMeeting)]);

    let mut s = steps(5, &call, false);
    s.extend(steps(11, &[], false));
    s.extend(steps(15, &[], true));
    assert_eq!(run(&mut Calls::default(), &s, (false, true)), [], "recorded after the call");
  }

  /// Stopped by hand during a call, the recording does not start again until the next call.
  #[test]
  fn a_recording_stopped_during_a_call_waits_for_the_next() {
    let call = [sample("Zoom", true, true)];
    let mut s = steps(4, &call, false);
    s.extend(steps(3, &call, true));
    s.extend(steps(10, &call, false));
    s.extend(steps(11, &[], false));
    s.extend(steps(4, &call, false));
    let pressed = run(&mut Calls::default(), &s, ON);
    // Let go at 32 s, the call over at 52 s; the next both from 56 s, 5 s at 62 s.
    assert_eq!(pressed, [(6, Action::RecordMeeting), (62, Action::RecordMeeting)]);
  }

  /// Each setting alone: Record calls automatically off records nothing, though a recording by
  /// hand still stops; Stop recording when the call ends off stops nothing.
  #[test]
  fn each_setting_alone() {
    let call = [sample("Zoom", true, true)];
    let mut s = steps(5, &call, false);
    s.extend(steps(12, &[], false));
    assert_eq!(run(&mut Calls::default(), &s, (false, true)), []);

    let mut s = steps(4, &call, false);
    s.extend(steps(2, &call, true));
    s.extend(steps(12, &[], true));
    assert_eq!(run(&mut Calls::default(), &s, (true, false)), [(6, Action::RecordMeeting)]);
  }

  /// Muted, the call's app lets the microphone go and plays the others: the call goes on through a
  /// minute of it and ends 20 s after the app does neither.
  #[test]
  fn a_mute_keeps_the_call() {
    let call = [sample("Zoom", true, true)];
    let mut s = steps(4, &call, false);
    s.extend(steps(2, &call, true));
    s.extend(steps(30, &[sample("Zoom", false, true)], true));
    s.extend(steps(5, &call, true));
    s.extend(steps(12, &[], true));
    let pressed = run(&mut Calls::default(), &s, ON);
    // Muted 12–70 s, last played at 80 s: 20 s after at 100 s.
    assert_eq!(pressed, [(6, Action::RecordMeeting), (100, Action::StopMeeting)]);
  }

  /// The call ends 20 s after its app neither records nor plays; 18 s of neither don't end it, nor
  /// does another app's sound keep it.
  #[test]
  fn a_call_ends_20_s_after_neither() {
    let music = || sample("Music", false, true);
    let mut s = steps(5, &[sample("Zoom", true, true), music()], true);
    s.extend(steps(9, &[music()], true));
    s.extend(steps(1, &[sample("Zoom", false, true), music()], true));
    s.extend(steps(12, &[music()], true));
    let mut calls = Calls::default();
    // Neither 10–26 s, played at 28 s, neither again: 20 s after at 48 s.
    assert_eq!(run(&mut calls, &s, ON), [(48, Action::StopMeeting)]);
    assert!(calls.apps.is_empty());
  }

  /// A recording stopped by hand during a call stays stopped through a mute: unmuted, it's the same
  /// call, not the next one.
  #[test]
  fn a_mute_doesnt_restart_a_stopped_recording() {
    let call = [sample("Zoom", true, true)];
    let mut s = steps(4, &call, false);
    s.extend(steps(2, &call, true));
    s.extend(steps(15, &[sample("Zoom", false, true)], false));
    s.extend(steps(10, &call, false));
    assert_eq!(run(&mut Calls::default(), &s, ON), [(6, Action::RecordMeeting)]);
  }

  /// Two apps in calls: the call goes on while either is in one.
  #[test]
  fn the_call_ends_with_its_last_app() {
    let both = [sample("Zoom", true, true), sample("Slack", true, true)];
    let mut s = steps(4, &both, true);
    s.extend(steps(15, &[sample("Slack", true, true)], true));
    s.extend(steps(11, &[], true));
    // Zoom left at 8 s, Slack last recorded at 36 s: 20 s after at 56 s.
    assert_eq!(run(&mut Calls::default(), &s, ON), [(56, Action::StopMeeting)]);
  }

  #[test]
  fn a_helper_belongs_to_its_outermost_app() {
    let helium = "/Applications/Helium.app/Contents/Frameworks/Helium Framework.framework/\
      Versions/1/Helpers/Helium Helper.app/Contents/MacOS/Helium Helper";
    let app = |exe: &str| outermost_app(Path::new(exe)).map(|p| p.display().to_string());
    assert_eq!(app(helium).as_deref(), Some("/Applications/Helium.app"));
    assert_eq!(
      app("/Applications/zoom.us.app/Contents/MacOS/zoom.us").as_deref(),
      Some("/Applications/zoom.us.app")
    );
    assert_eq!(app("/usr/libexec/avconferenced"), None);
  }
}
