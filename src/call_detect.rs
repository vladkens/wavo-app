// Copyright (c) vladkens | MIT License | https://github.com/vladkens/wavo-app

//! Calls, for Settings › General's Record calls: a call's start asks whether to record it or
//! records it ([crate::call_prompt]), its end stops the recording that saw it. A call is an app
//! other than Wavo that records the microphone and plays sound for [START], unbroken; it goes on
//! while an app in it records or plays, as some let the microphone go while muted, and ends once
//! none has done either for [END]. Dictation and voice notes only record, so they are no call, nor
//! is a camera alone. macOS reads Core Audio's processes ([macos]); Windows and Linux have no calls
//! yet.

use std::collections::BTreeMap;
use std::path::{Path, PathBuf};
use std::time::{Duration, Instant};

use tracing::info;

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

/// What a step saw: a call started in an app while no meeting records, or the call the recording
/// saw ended.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum Call {
  Started(String),
  Ended,
}

/// The rule over timed samples.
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
  /// The apps' audio at `now` (an app not in `samples` neither records nor plays, nor does one in
  /// `ignored`) and whether a meeting records. A call's start counts unless a meeting already
  /// records; its end, if a recording saw it. A recording stopped during a call starts again only
  /// with the next one.
  pub fn step(
    &mut self,
    now: Instant,
    samples: &[Sample],
    recording: bool,
    ignored: &[String],
  ) -> Option<Call> {
    let samples: Vec<&Sample> = samples.iter().filter(|s| !ignored.contains(&s.app)).collect();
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
      _ if started && !recording => {
        self.apps.iter().find(|(_, s)| s.call).map(|(app, _)| Call::Started(app.clone()))
      }
      _ if ended && self.saw_call => Some(Call::Ended),
      _ => None,
    }
  }
}

/// An app's name for the person: its `.app`'s, FaceTime for the daemon its calls record through,
/// else the id.
pub fn name(app: &str) -> String {
  match app {
    "com.apple.avconferenced" => "FaceTime".into(),
    _ if app.ends_with(".app") => {
      Path::new(app).file_stem().unwrap_or_default().to_string_lossy().into()
    }
    _ => app.into(),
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

  fn sample(app: &str, input: bool, output: bool) -> Sample {
    Sample { app: app.into(), input, output }
  }

  fn start(app: &str) -> Call {
    Call::Started(app.into())
  }

  /// Steps every 2 s from `t0` through the samples, each with whether a meeting records, `ignored`
  /// the apps left out: the seconds a call started or ended at.
  fn run(calls: &mut Calls, steps: &[(Vec<Sample>, bool)], ignored: &[&str]) -> Vec<(u64, Call)> {
    let ignored: Vec<String> = ignored.iter().map(|&a| a.into()).collect();
    let t0 = Instant::now();
    let mut seen = Vec::new();
    for (i, (samples, recording)) in steps.iter().enumerate() {
      let at = 2 * i as u64;
      let now = t0 + Duration::from_secs(at);
      if let Some(call) = calls.step(now, samples, *recording, &ignored) {
        seen.push((at, call));
      }
    }

    seen
  }

  /// `n` steps of the same samples.
  fn steps(n: usize, samples: &[Sample], recording: bool) -> Vec<(Vec<Sample>, bool)> {
    vec![(samples.to_vec(), recording); n]
  }

  /// An app that records and plays 5 s is a call; it ends 20 s after the app last recorded or
  /// played, the microphone alone kept: the end of the call the recording saw, then nothing more.
  #[test]
  fn a_call_starts_and_ends() {
    let call = [sample("Helium", true, true)];
    let mut s = steps(4, &call, false);
    s.extend(steps(4, &call, true));
    // The app keeps the microphone without playing, then lets it go.
    s.extend(steps(2, &[sample("Helium", true, false)], true));
    s.extend(steps(12, &[], true));
    s.extend(steps(3, &[], false));
    let mut calls = Calls::default();
    // Both from 0 s, 5 s at 6 s; last recorded at 18 s, 20 s after at 38 s.
    assert_eq!(run(&mut calls, &s, &[]), [(6, start("Helium")), (38, Call::Ended)]);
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
      assert_eq!(run(&mut Calls::default(), s, &[]), [], "case {i}");
    }
  }

  /// A meeting recording by hand when the call starts goes on: no start. Its end ends the
  /// recording, as it saw the call; one started after the call's end does not.
  #[test]
  fn a_recording_by_hand_ends_with_the_call_it_saw() {
    let call = [sample("Zoom", true, true)];
    let mut s = steps(5, &call, true);
    s.extend(steps(11, &[], true));
    s.extend(steps(5, &[], true));
    assert_eq!(run(&mut Calls::default(), &s, &[]), [(28, Call::Ended)]);

    let mut s = steps(5, &call, false);
    s.extend(steps(11, &[], false));
    s.extend(steps(15, &[], true));
    assert_eq!(
      run(&mut Calls::default(), &s, &[]),
      [(6, start("Zoom"))],
      "recorded after the call"
    );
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
    // Let go at 32 s, the call over at 52 s; the next both from 56 s, 5 s at 62 s.
    assert_eq!(run(&mut Calls::default(), &s, &[]), [(6, start("Zoom")), (62, start("Zoom"))]);
  }

  /// An ignored app's call neither starts nor ends anything; another app's does.
  #[test]
  fn an_ignored_app_is_no_call() {
    let mut s = steps(5, &[sample("Zoom", true, true)], false);
    s.extend(steps(12, &[], false));
    assert_eq!(run(&mut Calls::default(), &s, &["Zoom"]), []);

    let both = [sample("Zoom", true, true), sample("Slack", true, true)];
    assert_eq!(
      run(&mut Calls::default(), &steps(4, &both, false), &["Zoom"]),
      [(6, start("Slack"))]
    );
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
    // Muted 12–70 s, last played at 80 s: 20 s after at 100 s.
    assert_eq!(run(&mut Calls::default(), &s, &[]), [(6, start("Zoom")), (100, Call::Ended)]);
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
    assert_eq!(run(&mut calls, &s, &[]), [(48, Call::Ended)]);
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
    assert_eq!(run(&mut Calls::default(), &s, &[]), [(6, start("Zoom"))]);
  }

  /// Two apps in calls: the call goes on while either is in one.
  #[test]
  fn the_call_ends_with_its_last_app() {
    let both = [sample("Zoom", true, true), sample("Slack", true, true)];
    let mut s = steps(4, &both, true);
    s.extend(steps(15, &[sample("Slack", true, true)], true));
    s.extend(steps(11, &[], true));
    // Zoom left at 8 s, Slack last recorded at 36 s: 20 s after at 56 s.
    assert_eq!(run(&mut Calls::default(), &s, &[]), [(56, Call::Ended)]);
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

  #[test]
  fn an_app_is_named_as_finder_names_it() {
    assert_eq!(name("/Applications/zoom.us.app"), "zoom.us");
    assert_eq!(name("/Applications/Microsoft Teams.app"), "Microsoft Teams");
    assert_eq!(name("com.apple.avconferenced"), "FaceTime");
    assert_eq!(name("pid 42"), "pid 42");
  }
}
