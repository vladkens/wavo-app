// Copyright (c) vladkens | MIT License | https://github.com/vladkens/wavo-app

//! The system's audio, what the call app plays: a meeting's "Them" track. Linux records the
//! default output's monitor, macOS a tap of every app but Wavo, Windows the default output's
//! loopback.

use std::path::PathBuf;
use std::sync::Arc;

use anyhow::Result;
#[cfg(not(any(target_os = "linux", target_os = "macos", windows)))]
use {anyhow::bail, nimbo::t};

use crate::audio::{Capture, FirstSound, Outlet};

#[cfg(target_os = "linux")]
mod linux;
#[cfg(target_os = "macos")]
pub(crate) mod macos;
#[cfg(windows)]
mod windows;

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
#[cfg(target_os = "macos")]
pub(crate) fn open(seconds: usize, first: Arc<FirstSound>) -> Result<(Capture, Outlet)> {
  macos::open(seconds, first)
}

/// The OS's capture of what plays, its ring `seconds` long.
#[cfg(windows)]
pub(crate) fn open(seconds: usize, first: Arc<FirstSound>) -> Result<(Capture, Outlet)> {
  windows::open(seconds, first)
}

/// The OS's capture of what plays, its ring `seconds` long.
#[cfg(not(any(target_os = "linux", target_os = "macos", windows)))]
pub(crate) fn open(seconds: usize, first: Arc<FirstSound>) -> Result<(Capture, Outlet)> {
  let _ = (seconds, first);
  bail!("{}", t!("not on this system yet"))
}
