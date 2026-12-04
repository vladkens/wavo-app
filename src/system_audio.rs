// Copyright (c) vladkens | MIT License | https://github.com/vladkens/wavo-app

//! The system's audio, what the call app plays: a meeting's "Them" track. Linux records the
//! default output's monitor; macOS and Windows come in tasks of their own, until then only the
//! fake source records there.

use std::path::PathBuf;
use std::sync::Arc;

use anyhow::Result;
#[cfg(not(target_os = "linux"))]
use {anyhow::bail, nimbo::t};

use crate::audio::{Capture, FirstSound, Outlet};

#[cfg(target_os = "linux")]
mod linux;

/// `WAVO_FAKE_SYSTEM=<wav>`: the file replaces the system's audio, played in real time; its digital
/// silence is not sent, as the macOS tap and WASAPI loopback send nothing while nothing plays.
pub fn fake() -> Option<PathBuf> {
  std::env::var_os("WAVO_FAKE_SYSTEM").filter(|p| !p.is_empty()).map(PathBuf::from)
}

/// The OS's capture of what plays, its ring `seconds` long.
#[cfg(target_os = "linux")]
pub(crate) fn open(seconds: usize, first: Arc<FirstSound>) -> Result<(Capture, Outlet)> {
  linux::open(seconds, first)
}

/// The OS's capture of what plays, its ring `seconds` long.
#[cfg(not(target_os = "linux"))]
pub(crate) fn open(seconds: usize, first: Arc<FirstSound>) -> Result<(Capture, Outlet)> {
  let _ = (seconds, first);
  bail!("{}", t!("system audio can't be recorded on this system yet"))
}
