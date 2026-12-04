// Copyright (c) vladkens | MIT License | https://github.com/vladkens/wavo-app

//! Linux: the monitor of the default output, through the PulseAudio protocol, which PipeWire speaks
//! too (`pipewire-pulse`). The microphone stays on ALSA ([audio::host](crate::audio::host)).
//!
//! The stream comes in 20 ms fragments: by default one is about 2 s, which PipeWire delivers that
//! late, so the track was 1.9 s behind the microphone's. cpal's PulseAudio host asks for small
//! fragments only with a buffer as small, which PulseAudio 16 overran, losing about 5% of the
//! sound, so this asks the server itself, through the crate cpal uses.

use std::ffi::{CStr, CString};
use std::os::unix::net::UnixStream;
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{Arc, Mutex, Weak};
use std::thread;
use std::time::Duration;

use anyhow::{Context, Result};
use nimbo::t;
use pollster::block_on;
use pulseaudio::protocol::stream::{BufferAttr, StreamFlags};
use pulseaudio::protocol::{RecordStreamParams, SampleFormat, SampleSpec};
use pulseaudio::{Client, ClientError, RecordSink};
use tracing::info;

use crate::audio::{Capture, Feeder, FirstSound, Outlet};

/// How often the default output is checked.
const CHECK: Duration = Duration::from_secs(2);
const FRAGMENT_MS: u32 = 20;
/// How long the handshake waits for a server that took the connection.
const HANDSHAKE: Duration = Duration::from_secs(2);

/// The app's one connection: the crate keeps the thread of a client dropped while idle forever.
static CLIENT: Mutex<Option<Client>> = Mutex::new(None);

pub(super) fn open(seconds: usize, first: Arc<FirstSound>) -> Result<(Capture, Outlet)> {
  let client = client()?;
  let opened = record(&client, seconds, first);
  if let Err(e) = &opened
    && e.downcast_ref::<ClientError>().is_some_and(|e| !matches!(e, ClientError::ServerError(_)))
  {
    // The connection is lost: the next open makes a new one.
    CLIENT.lock().unwrap().take();
  }

  opened
}

/// The app's connection to the sound server, made when there is none.
fn client() -> Result<Client> {
  let mut client = CLIENT.lock().unwrap();
  if let Some(client) = &*client {
    return Ok(client.clone());
  }

  let path = pulseaudio::socket_path_from_env().with_context(|| t!("no sound server"))?;
  let socket = UnixStream::connect(&path).with_context(|| t!("no sound server"))?;
  socket.set_read_timeout(Some(HANDSHAKE))?;
  let cookie = pulseaudio::cookie_path_from_env().and_then(|path| std::fs::read(path).ok());
  let made = Client::new_unix(c"Wavo", socket, cookie).context(t!("no sound server"))?;
  info!("system audio: connected to {}", path.display());
  Ok(client.insert(made).clone())
}

/// The default output's monitor, watched for another default.
fn record(client: &Client, seconds: usize, first: Arc<FirstSound>) -> Result<(Capture, Outlet)> {
  let sink = default_sink(client)?.with_context(|| t!("no output"))?;
  let info = block_on(client.sink_info_by_name(sink.clone()))?;
  let name = info.description.as_ref().unwrap_or(&info.name).to_string_lossy();
  let monitor = info.monitor_source_name.with_context(|| t!("{name} has no monitor", name))?;
  let source = block_on(client.source_info_by_name(monitor))?;
  let spec = SampleSpec { format: SampleFormat::Float32Le, ..source.sample_spec };
  let (rate, channels) = (spec.sample_rate, spec.channels as usize);
  let fragment = rate * FRAGMENT_MS / 1000 * channels as u32 * 4;
  let params = RecordStreamParams {
    sample_spec: spec,
    channel_map: source.channel_map,
    source_index: Some(source.index),
    // The server's own maximum.
    buffer_attr: BufferAttr { fragment_size: fragment, ..Default::default() },
    // The fragment is the latency, the sink's too.
    flags: StreamFlags { start_corked: true, adjust_latency: true, ..Default::default() },
    ..Default::default()
  };

  let device = source.description.as_ref().unwrap_or(&source.name).to_string_lossy().into_owned();
  let (capture, outlet) = Capture::fed(device, (rate, channels), seconds, first, |feeder| {
    let into = Sink { feeder, samples: Vec::new() };
    let stream = block_on(client.create_record_stream(params, into))?;
    block_on(stream.uncork())?;
    Ok(stream)
  })?;

  let (client, moved) = (client.clone(), capture.moved());
  let watcher = thread::Builder::new().name("default-output".into());
  watcher.spawn(move || watch(&client, &sink, &moved))?;
  Ok((capture, outlet))
}

/// Until the capture is gone, tells it when the default output is another one.
fn watch(client: &Client, sink: &CStr, moved: &Weak<AtomicBool>) {
  loop {
    thread::sleep(CHECK);
    let Some(flag) = moved.upgrade() else { return };
    match default_sink(client) {
      Ok(now) if now.as_deref() != Some(sink) => {
        info!("system audio: the default output is {now:?} now, was {sink:?}");
        flag.store(true, Ordering::Release);
        return;
      }
      Ok(_) => {}
      // The connection is lost, the stream with it.
      Err(_) => return,
    }
  }
}

fn default_sink(client: &Client) -> Result<Option<CString>, ClientError> {
  Ok(block_on(client.server_info())?.default_sink_name)
}

/// The stream's samples into the capture, on the connection's thread. Dropped with the stream,
/// which a lost connection ends too.
struct Sink {
  feeder: Feeder,
  samples: Vec<f32>,
}

impl RecordSink for Sink {
  fn write(&mut self, data: &[u8]) {
    let (samples, _) = data.as_chunks::<4>();
    self.samples.clear();
    self.samples.extend(samples.iter().map(|b| f32::from_le_bytes(*b)));
    self.feeder.put(&self.samples);
  }
}

impl Drop for Sink {
  fn drop(&mut self) {
    self.feeder.fail(t!("the sound server ended the recording").to_string());
  }
}
