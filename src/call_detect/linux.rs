// Copyright (c) vladkens | MIT License | https://github.com/vladkens/wavo-app

//! Linux: the sound server's streams through the PulseAudio protocol, which PipeWire speaks too
//! (`pipewire-pulse`), with no microphone opened: a source output not paused records, unless from
//! an output's monitor (the sound of the system, as OBS records it), a sink input not paused plays,
//! each its process's binary's, told by the stream or else by its client (PipeWire names an ALSA
//! app's process only there). A stream of no app, a loopback or a filter, is left out. A connection
//! of its own, as the crate's client ([crate::system_audio]) lists none of them.

use std::ffi::CStr;
use std::io::BufReader;
use std::os::unix::net::UnixStream;
use std::thread;
use std::time::Instant;

use anyhow::{Context, Result, ensure};
use pulseaudio::protocol::{
  self, AuthParams, AuthReply, ClientInfoList, Command, CommandReply, Prop, Props,
  SetClientNameReply, SinkInputInfoList, SourceInfoList, SourceOutputInfoList,
};

use super::{POLL, Sample, by_app, poll};

/// On a thread of its own for the app's life: `send` gets the apps that record or play, at each
/// look, and tells whether a call is on.
pub fn watch(send: impl Fn(Instant, Vec<Sample>) -> bool + Send + 'static) -> Result<()> {
  let mut server = None;
  thread::Builder::new()
    .name("calls".into())
    .spawn(move || poll(|| streams(&mut server), &send))?;
  Ok(())
}

/// The apps whose streams record or play, but Wavo's, through the connection, made again once lost.
fn streams(server: &mut Option<Server>) -> Result<Vec<Sample>> {
  let s = match server {
    Some(s) => s,
    None => server.insert(Server::connect()?),
  };
  let read = s.streams();
  if read.is_err() {
    *server = None;
  }

  read
}

/// A blocking connection that asks one thing at a time.
struct Server {
  socket: BufReader<UnixStream>,
  version: u16,
  seq: u32,
}

impl Server {
  fn connect() -> Result<Self> {
    let path = pulseaudio::socket_path_from_env().context("no sound server")?;
    let socket = UnixStream::connect(&path).with_context(|| format!("{}", path.display()))?;
    socket.set_read_timeout(Some(POLL))?;
    let cookie = pulseaudio::cookie_path_from_env().and_then(|p| std::fs::read(p).ok());
    let auth = AuthParams {
      version: protocol::MAX_VERSION,
      supports_shm: false,
      supports_memfd: false,
      cookie: cookie.unwrap_or_default(),
    };

    let mut server =
      Self { socket: BufReader::new(socket), version: protocol::MAX_VERSION, seq: 0 };
    let reply: AuthReply = server.ask(Command::Auth(auth))?;
    server.version = reply.version.min(protocol::MAX_VERSION);
    let mut props = Props::new();
    props.set(Prop::ApplicationName, c"Wavo");
    let _: SetClientNameReply = server.ask(Command::SetClientName(props))?;
    Ok(server)
  }

  fn ask<R: CommandReply>(&mut self, cmd: Command) -> Result<R> {
    self.seq += 1;
    protocol::write_command_message(self.socket.get_mut(), self.seq, &cmd, self.version)?;
    let (seq, reply) = protocol::read_reply_message(&mut self.socket, self.version)?;
    ensure!(seq == self.seq, "the sound server answered {seq}, not {}", self.seq);
    Ok(reply)
  }

  fn streams(&mut self) -> Result<Vec<Sample>> {
    let records: SourceOutputInfoList = self.ask(Command::GetSourceOutputInfoList)?;
    let plays: SinkInputInfoList = self.ask(Command::GetSinkInputInfoList)?;
    let clients: ClientInfoList = self.ask(Command::GetClientInfoList)?;
    let sources: SourceInfoList = self.ask(Command::GetSourceInfoList)?;
    let client = |i: Option<u32>| clients.iter().find(|c| Some(c.index) == i).map(|c| &c.props);
    let monitor = |i| sources.iter().any(|s| s.index == i && s.monitor_of_sink_index.is_some());
    let records = records.iter().filter(|s| !s.corked && !monitor(s.source_index));
    let records = records.map(|s| (&s.props, s.client_index, true));
    let plays = plays.iter().filter(|s| !s.corked).map(|s| (&s.props, s.client_index, false));
    let samples = records.chain(plays).filter_map(|(props, c, input)| {
      Some(Sample { app: app(props, client(c))?, input, output: !input })
    });
    Ok(by_app(samples))
  }
}

/// A stream's app: its process's binary, else the name it gave, from the stream or else its
/// `client`; none for Wavo's own or a stream that names none.
fn app(stream: &Props, client: Option<&Props>) -> Option<String> {
  let prop = |key| {
    [Some(stream), client].into_iter().flatten().find_map(|props| {
      let value = CStr::from_bytes_until_nul(props.get(key)?).ok()?.to_string_lossy();
      (!value.is_empty()).then(|| value.into_owned())
    })
  };
  let pid = prop(Prop::ApplicationProcessId);
  if pid.as_deref() == Some(std::process::id().to_string().as_str()) {
    return None;
  }

  let named = prop(Prop::ApplicationProcessBinary).or_else(|| prop(Prop::ApplicationName));
  named.or_else(|| pid.map(|p| format!("pid {p}")))
}

#[cfg(test)]
mod tests {
  use std::sync::{Arc, Mutex};
  use std::time::Duration;

  use super::*;
  use crate::call_detect::Calls;

  fn props(pairs: &[(Prop, &CStr)]) -> Props {
    let mut props = Props::new();
    for &(key, value) in pairs {
      props.set(key, value);
    }

    props
  }

  /// The binary, from the stream or its client, as PipeWire's ALSA streams have it; Wavo's own
  /// and a loopback's streams are no app's.
  #[test]
  fn a_stream_is_its_binarys() {
    let me = std::ffi::CString::new(std::process::id().to_string()).unwrap();
    let app = |stream: &[(Prop, &CStr)], client: Option<&[(Prop, &CStr)]>| {
      app(&props(stream), client.map(props).as_ref())
    };
    let firefox =
      [(Prop::ApplicationProcessBinary, c"firefox"), (Prop::ApplicationName, c"Firefox")];
    assert_eq!(app(&firefox, None).as_deref(), Some("firefox"));
    assert_eq!(app(&[(Prop::ApplicationName, c"Zoom")], None).as_deref(), Some("Zoom"));
    assert_eq!(app(&[(Prop::ApplicationProcessId, c"42")], None).as_deref(), Some("pid 42"));
    let alsa = [(Prop::ApplicationName, c"PipeWire ALSA [fakecall]")];
    let alsa_client = [(Prop::ApplicationProcessBinary, c"fakecall"), alsa[0]];
    assert_eq!(app(&alsa, Some(&alsa_client)).as_deref(), Some("fakecall"));
    let wavo = [(Prop::ApplicationProcessId, me.as_c_str()), alsa_client[0]];
    assert_eq!(app(&alsa, Some(&wavo)), None);
    assert_eq!(app(&[(Prop::ApplicationProcessId, &me), firefox[0]], None), None);
    assert_eq!(app(&[(Prop::MediaName, c"loopback")], None), None);
  }

  /// This machine's streams as the detector sees them for 10 s, each look through the rule (no
  /// meeting). Reading opens no microphone.
  #[test]
  #[ignore = "reads this machine's sound server"]
  fn reads_this_machines_streams() {
    println!("recording or playing, Wavo left out: {:?}", streams(&mut None));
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
