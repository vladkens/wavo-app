// Copyright (c) vladkens | MIT License | https://github.com/vladkens/wavo-app

//! Windows: the audio sessions of every microphone and output through WASAPI, with no permission
//! and no microphone opened: an active session on a microphone records, one on an output plays,
//! each its process's executable's, by its file name: Discord's and Slack's sit in a folder of
//! their version, which an update changes. The system sounds' session is no app's.

use std::thread;
use std::time::Instant;

use anyhow::Result;
use tracing::warn;
use windows::Win32::Foundation::{CloseHandle, S_OK};
use windows::Win32::Media::Audio::{
  AudioSessionStateActive, DEVICE_STATE_ACTIVE, IAudioSessionControl2, IAudioSessionManager2,
  IMMDeviceEnumerator, MMDeviceEnumerator, eCapture, eRender,
};
use windows::Win32::System::Com::{
  CLSCTX_ALL, COINIT_MULTITHREADED, CoCreateInstance, CoInitializeEx,
};
use windows::Win32::System::Threading::{
  OpenProcess, PROCESS_NAME_WIN32, PROCESS_QUERY_LIMITED_INFORMATION, QueryFullProcessImageNameW,
};
use windows::core::{Interface, PWSTR};

use super::{Sample, by_app, poll};

/// On a thread of its own for the app's life: `send` gets the apps that record or play, at each
/// look, and tells whether a call is on.
pub fn watch(send: impl Fn(Instant, Vec<Sample>) -> bool + Send + 'static) -> Result<()> {
  thread::Builder::new().name("calls".into()).spawn(move || {
    // SAFETY: COM on this thread for its life, the enumerator used only here.
    let devices = unsafe {
      CoInitializeEx(None, COINIT_MULTITHREADED).ok().and_then(|()| {
        CoCreateInstance::<_, IMMDeviceEnumerator>(&MMDeviceEnumerator, None, CLSCTX_ALL)
      })
    };
    match devices {
      Ok(devices) => poll(|| sessions(&devices), &send),
      Err(e) => warn!("calls: the audio devices: {e}"),
    }
  })?;
  Ok(())
}

/// The apps with an active session on a microphone or an output, but Wavo; a device whose sessions
/// can't be read, gone meanwhile, is skipped.
fn sessions(devices: &IMMDeviceEnumerator) -> Result<Vec<Sample>> {
  let me = std::process::id();
  let mut apps = Vec::new();
  for (flow, input) in [(eCapture, true), (eRender, false)] {
    // SAFETY: COM calls on the objects this thread holds.
    unsafe {
      let list = devices.EnumAudioEndpoints(flow, DEVICE_STATE_ACTIVE)?;
      for i in 0..list.GetCount()? {
        let manager =
          list.Item(i).and_then(|d| d.Activate::<IAudioSessionManager2>(CLSCTX_ALL, None));
        let Ok(sessions) = manager.and_then(|m| m.GetSessionEnumerator()) else { continue };
        for j in 0..sessions.GetCount().unwrap_or(0) {
          let Ok(session) = sessions.GetSession(j) else { continue };
          if session.GetState().ok() != Some(AudioSessionStateActive) {
            continue;
          }

          let Ok(session) = session.cast::<IAudioSessionControl2>() else { continue };
          if session.IsSystemSoundsSession() == S_OK {
            continue;
          }

          let Ok(pid) = session.GetProcessId() else { continue };
          if pid == 0 || pid == me {
            continue;
          }

          let app = exe(pid).unwrap_or_else(|| format!("pid {pid}"));
          apps.push(Sample { app, input, output: !input });
        }
      }
    }
  }

  Ok(by_app(apps))
}

/// A process's executable's file name, `Zoom.exe`.
fn exe(pid: u32) -> Option<String> {
  let mut path = [0u16; 1024];
  let mut len = path.len() as u32;
  // SAFETY: a handle closed here, a buffer of the size told.
  let read = unsafe {
    let process = OpenProcess(PROCESS_QUERY_LIMITED_INFORMATION, false, pid).ok()?;
    let read =
      QueryFullProcessImageNameW(process, PROCESS_NAME_WIN32, PWSTR(path.as_mut_ptr()), &mut len);
    let _ = CloseHandle(process);
    read
  };
  read.ok()?;
  let path = String::from_utf16_lossy(&path[..len as usize]);
  Some(path.rsplit('\\').next().unwrap_or(&path).to_owned())
}

#[cfg(test)]
mod tests {
  use std::sync::{Arc, Mutex};
  use std::time::Duration;

  use super::*;
  use crate::call_detect::Calls;

  /// This machine's sessions as the detector sees them for 10 s, each look through the rule (no
  /// meeting). Reading opens no microphone.
  #[test]
  #[ignore = "reads this machine's audio sessions"]
  fn reads_this_machines_sessions() {
    let calls = Arc::new(Mutex::new(Calls::default()));
    let seen = calls.clone();
    watch(move |now, samples| {
      let mut calls = seen.lock().unwrap();
      let call = calls.step(now, &samples, false, &[]);
      println!("look: {samples:?} → {call:?}");
      calls.on
    })
    .unwrap();
    thread::sleep(Duration::from_secs(10));
    println!("calls: {:?}", calls.lock().unwrap());
  }
}
