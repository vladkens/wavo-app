// Copyright (c) vladkens | MIT License | https://github.com/vladkens/wavo-app

//! Windows: WASAPI's loopback of the default output, through cpal, which opens an input stream on
//! an output device as one; shared mode, no permission. It records every app on that output, Wavo
//! too, and none on another one (a headset a call app picks itself): process loopback, not bound
//! to an output, needs build 20348 and comes later. Nothing comes while nothing plays: the track
//! fills that by the clock. cpal's stream on the default output ends when the default changes, and
//! the Tee opens the new one.

use std::sync::Arc;

use anyhow::{Context, Result};
use cpal::traits::HostTrait;
use nimbo::t;

use crate::audio::{self, Capture, FirstSound, Outlet};

pub(super) fn open(seconds: usize, first: Arc<FirstSound>) -> Result<(Capture, Outlet)> {
  let device = audio::host().default_output_device().with_context(|| t!("no output"))?;
  audio::open_loopback(&device, seconds, first)
}
