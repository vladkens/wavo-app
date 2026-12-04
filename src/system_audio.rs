// Copyright (c) vladkens | MIT License | https://github.com/vladkens/wavo-app

//! The system's audio, what the call app plays: a meeting's "Them" track. Each OS's capture comes
//! in a task of its own (Linux, macOS, Windows); until then only the fake source records.

use std::path::PathBuf;
use std::sync::Arc;

use anyhow::{Result, bail};
use nimbo::t;

use crate::audio::{Capture, FirstSound, Outlet};

/// `WAVO_FAKE_SYSTEM=<wav>`: the file replaces the system's audio, played in real time; its digital
/// silence is not sent, as the macOS tap and WASAPI loopback send nothing while nothing plays.
pub fn fake() -> Option<PathBuf> {
  std::env::var_os("WAVO_FAKE_SYSTEM").filter(|p| !p.is_empty()).map(PathBuf::from)
}

/// The OS's capture of what plays, its ring `seconds` long.
pub(crate) fn open(seconds: usize, first: Arc<FirstSound>) -> Result<(Capture, Outlet)> {
  let _ = (seconds, first);
  bail!("{}", t!("system audio can't be recorded on this system yet"))
}
