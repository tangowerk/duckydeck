//! Audio client: speaks the PulseAudio protocol (served by PipeWire's
//! `pipewire-pulse` or PulseAudio) over its socket, without spawning
//! `pactl`/`wpctl`.
//!
//! One connection per user; requests run one after another. Server events
//! that arrive meanwhile are queued for [`Pulse::event`].

use std::collections::VecDeque;
use std::ffi::{CStr, CString};
use std::io::Cursor;

use pulseaudio::protocol::{self as pa, Command, CommandReply, Volume};
use tokio::io::{AsyncReadExt, AsyncWriteExt};
use tokio::net::UnixStream;
use tokio::net::unix::OwnedWriteHalf;
use tokio::sync::mpsc;

use crate::app_audio::Stream;
use crate::dial::{AudioOp, Levels};

const SINK: &CStr = c"@DEFAULT_SINK@";
const SOURCE: &CStr = c"@DEFAULT_SOURCE@";
/// `PA_NATIVE_COOKIE_LENGTH`.
const COOKIE_LEN: usize = 256;

#[derive(Debug, thiserror::Error)]
pub enum PulseError {
    #[error("no PulseAudio socket (is pipewire-pulse running?)")]
    NoSocket,
    #[error("audio server connection closed")]
    Closed,
    #[error(transparent)]
    Io(#[from] std::io::Error),
    #[error("audio protocol: {0}")]
    Protocol(#[from] pa::ProtocolError),
}

pub type Result<T> = std::result::Result<T, PulseError>;

/// Which part of the server changed.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Event {
    /// A sink, source or the server (default devices).
    Device,
    /// A playback stream came, changed or left.
    Stream,
}

pub struct Pulse {
    writer: OwnedWriteHalf,
    frames: mpsc::UnboundedReceiver<Vec<u8>>,
    version: u16,
    seq: u32,
    events: VecDeque<Event>,
}

/// What a frame from the server is.
enum Frame {
    Reply(u32),
    Event(Option<Event>),
    Other,
}

impl Pulse {
    /// Connects and authenticates; the socket and cookie come from the
    /// environment (`PULSE_SERVER`, `$XDG_RUNTIME_DIR/pulse/native`).
    pub async fn connect(client_name: &CStr) -> Result<Self> {
        let path = socket_path().ok_or(PulseError::NoSocket)?;
        // The server rejects a cookie of the wrong length; PipeWire ignores
        // its content, so a missing one is sent as zeros.
        let cookie = pulseaudio::cookie_path_from_env()
            .and_then(|p| std::fs::read(p).ok())
            .filter(|c| c.len() == COOKIE_LEN)
            .unwrap_or_else(|| vec![0; COOKIE_LEN]);
        let (mut reader, writer) = UnixStream::connect(path).await?.into_split();
        let (tx, frames) = mpsc::unbounded_channel();
        // Reads whole frames, so a caller dropping a wait loses nothing.
        tokio::spawn(async move {
            let mut desc = [0u8; pa::DESCRIPTOR_SIZE];
            while reader.read_exact(&mut desc).await.is_ok() {
                let Ok(d) = pa::read_descriptor(&mut Cursor::new(&desc[..])) else {
                    break;
                };
                let mut frame = desc.to_vec();
                frame.resize(pa::DESCRIPTOR_SIZE + d.length as usize, 0);
                if reader
                    .read_exact(&mut frame[pa::DESCRIPTOR_SIZE..])
                    .await
                    .is_err()
                {
                    break;
                }
                // Memblocks (streams) are never asked for.
                if d.channel == u32::MAX && tx.send(frame).is_err() {
                    break;
                }
            }
        });
        let mut p = Self {
            writer,
            frames,
            version: pa::MAX_VERSION,
            seq: 0,
            events: VecDeque::new(),
        };
        let auth: pa::AuthReply = p
            .request(Command::Auth(pa::AuthParams {
                version: pa::MAX_VERSION,
                supports_shm: false,
                supports_memfd: false,
                cookie,
            }))
            .await?;
        p.version = p.version.min(auth.version);
        let mut props = pa::Props::new();
        props.set(pa::Prop::ApplicationName, client_name);
        let _: pa::SetClientNameReply = p.request(Command::SetClientName(props)).await?;
        Ok(p)
    }

    /// Asks for events on devices, the server and playback streams.
    pub async fn subscribe(&mut self) -> Result<()> {
        let mask = pa::SubscriptionMask::SINK
            | pa::SubscriptionMask::SOURCE
            | pa::SubscriptionMask::SINK_INPUT
            | pa::SubscriptionMask::SERVER;
        self.ack(Command::Subscribe(mask)).await
    }

    /// Next server event (after [`Self::subscribe`]). Cancel-safe.
    pub async fn event(&mut self) -> Result<Event> {
        loop {
            if let Some(e) = self.events.pop_front() {
                return Ok(e);
            }
            let frame = self.frames.recv().await.ok_or(PulseError::Closed)?;
            self.classify(&frame);
        }
    }

    /// Events already received, without waiting.
    pub fn take_events(&mut self) -> Vec<Event> {
        while let Ok(frame) = self.frames.try_recv() {
            self.classify(&frame);
        }
        self.events.drain(..).collect()
    }

    /// Volume, mute and name of the default devices, and the streams.
    pub async fn read(&mut self, levels: &mut Levels) -> Result<()> {
        match self
            .request::<pa::SinkInfo>(Command::GetSinkInfo(pa::GetSinkInfo {
                index: None,
                name: Some(SINK.into()),
            }))
            .await
            .map_or_else(none_if_missing, |s| Ok(Some(s)))?
        {
            Some(sink) => {
                levels.volume = percent(&sink.cvolume);
                levels.muted = Some(sink.muted);
                levels.output = sink_name(&sink);
            }
            None => (levels.volume, levels.muted, levels.output) = (None, None, None),
        }
        match self
            .request::<pa::SourceInfo>(Command::GetSourceInfo(pa::GetSourceInfo {
                index: None,
                name: Some(SOURCE.into()),
            }))
            .await
            .map_or_else(none_if_missing, |s| Ok(Some(s)))?
        {
            Some(src) => {
                levels.mic_volume = percent(&src.cvolume);
                levels.mic_muted = Some(src.muted);
            }
            None => (levels.mic_volume, levels.mic_muted) = (None, None),
        }
        levels.streams = self.streams().await?;
        Ok(())
    }

    /// All playback streams.
    pub async fn streams(&mut self) -> Result<Vec<Stream>> {
        let inputs: pa::SinkInputInfoList = self.request(Command::GetSinkInputInfoList).await?;
        let mut streams: Vec<(Stream, Option<u32>)> =
            inputs.iter().map(|i| (stream(i), i.client_index)).collect();
        // ALSA and some native PipeWire apps name their binary only on
        // the client.
        if streams.iter().any(|(s, _)| s.binary.is_none()) {
            let clients: pa::ClientInfoList = self.request(Command::GetClientInfoList).await?;
            for (s, client) in streams.iter_mut().filter(|(s, _)| s.binary.is_none()) {
                s.binary = client
                    .and_then(|c| clients.iter().find(|i| i.index == c))
                    .and_then(|c| prop(&c.props, c"application.process.binary"));
            }
        }
        Ok(streams.into_iter().map(|(s, _)| s).collect())
    }

    pub async fn apply(&mut self, op: &AudioOp) -> Result<()> {
        match *op {
            AudioOp::SinkVolume(delta) => {
                let sink: pa::SinkInfo = self
                    .request(Command::GetSinkInfo(pa::GetSinkInfo {
                        index: None,
                        name: Some(SINK.into()),
                    }))
                    .await?;
                let volume = map_channels(&sink.cvolume, |v| step(v, delta));
                self.ack(Command::SetSinkVolume(pa::SetDeviceVolumeParams {
                    device_index: None,
                    device_name: Some(SINK.into()),
                    volume,
                }))
                .await
            }
            AudioOp::SinkMuteToggle => {
                let sink: pa::SinkInfo = self
                    .request(Command::GetSinkInfo(pa::GetSinkInfo {
                        index: None,
                        name: Some(SINK.into()),
                    }))
                    .await?;
                self.ack(Command::SetSinkMute(pa::SetDeviceMuteParams {
                    device_index: None,
                    device_name: Some(SINK.into()),
                    mute: !sink.muted,
                }))
                .await
            }
            AudioOp::SourceMuteToggle => {
                let src: pa::SourceInfo = self
                    .request(Command::GetSourceInfo(pa::GetSourceInfo {
                        index: None,
                        name: Some(SOURCE.into()),
                    }))
                    .await?;
                self.ack(Command::SetSourceMute(pa::SetDeviceMuteParams {
                    device_index: None,
                    device_name: Some(SOURCE.into()),
                    mute: !src.muted,
                }))
                .await
            }
            AudioOp::StreamVolume { index, percent } => {
                let info: pa::SinkInputInfo =
                    self.request(Command::GetSinkInputInfo(index)).await?;
                let volume = map_channels(&info.cvolume, |_| from_percent(percent));
                self.ack(Command::SetSinkInputVolume(pa::SetStreamVolumeParams {
                    index,
                    volume,
                }))
                .await
            }
            AudioOp::StreamMute { index, mute } => {
                self.ack(Command::SetSinkInputMute(pa::SetStreamMuteParams {
                    index,
                    mute,
                }))
                .await
            }
            AudioOp::NextSink => {
                let server: pa::ServerInfo = self.request(Command::GetServerInfo).await?;
                let sinks: pa::SinkInfoList = self.request(Command::GetSinkInfoList).await?;
                let names: Vec<&CStr> = sinks.iter().map(|s| s.name.as_c_str()).collect();
                match next_sink(&names, server.default_sink_name.as_deref()) {
                    Some(next) => self.ack(Command::SetDefaultSink(next.to_owned())).await,
                    None => Ok(()),
                }
            }
        }
    }

    async fn send(&mut self, cmd: Command) -> Result<u32> {
        let seq = self.seq;
        self.seq = self.seq.wrapping_add(1);
        let mut buf = Vec::new();
        pa::write_command_message(&mut buf, seq, &cmd, self.version)?;
        self.writer.write_all(&buf).await?;
        Ok(seq)
    }

    /// Waits for the reply to `seq`; events on the way are queued.
    async fn reply(&mut self, seq: u32) -> Result<Vec<u8>> {
        loop {
            let frame = self.frames.recv().await.ok_or(PulseError::Closed)?;
            if let Frame::Reply(s) = self.classify(&frame)
                && s == seq
            {
                return Ok(frame);
            }
        }
    }

    async fn request<R: CommandReply>(&mut self, cmd: Command) -> Result<R> {
        let seq = self.send(cmd).await?;
        let frame = self.reply(seq).await?;
        let (_, r) = pa::read_reply_message::<R>(&mut Cursor::new(frame), self.version)?;
        Ok(r)
    }

    async fn ack(&mut self, cmd: Command) -> Result<()> {
        let seq = self.send(cmd).await?;
        let frame = self.reply(seq).await?;
        pa::read_ack_message(&mut Cursor::new(frame))?;
        Ok(())
    }

    /// Sorts a frame; queues it when it is an event.
    fn classify(&mut self, frame: &[u8]) -> Frame {
        let kind = match pa::read_command_message(&mut Cursor::new(frame), self.version) {
            Ok((seq, Command::Reply | Command::Error(_))) => Frame::Reply(seq),
            Ok((_, Command::SubscribeEvent(e))) => Frame::Event(match e.event_facility {
                pa::SubscriptionEventFacility::SinkInput => Some(Event::Stream),
                pa::SubscriptionEventFacility::Sink
                | pa::SubscriptionEventFacility::Source
                | pa::SubscriptionEventFacility::Server => Some(Event::Device),
                _ => None,
            }),
            Ok(_) => Frame::Other,
            Err(e) => {
                tracing::debug!(error = %e, "unreadable audio frame");
                Frame::Other
            }
        };
        if let Frame::Event(Some(e)) = kind {
            self.events.push_back(e);
        }
        kind
    }
}

/// The sink after `current` in server order, wrapping around; the first
/// one when `current` is unknown. `None` without another sink to switch to.
fn next_sink<'a>(sinks: &[&'a CStr], current: Option<&CStr>) -> Option<&'a CStr> {
    let next = match sinks.iter().position(|s| Some(*s) == current) {
        Some(i) => sinks[(i + 1) % sinks.len()],
        None => *sinks.first()?,
    };
    (Some(next) != current).then_some(next)
}

/// The server socket: `PULSE_SERVER` (`unix:` only), then
/// `$PULSE_RUNTIME_PATH/native`, then `$XDG_RUNTIME_DIR/pulse/native`; the
/// first that exists. (The crate's own lookup stops at the first missing
/// one.)
fn socket_path() -> Option<std::path::PathBuf> {
    use std::path::PathBuf;
    let var = |k: &str| std::env::var_os(k).filter(|v| !v.is_empty());
    let server = std::env::var("PULSE_SERVER")
        .ok()
        .and_then(|s| s.strip_prefix("unix:").map(PathBuf::from));
    let runtime = var("PULSE_RUNTIME_PATH").map(|d| PathBuf::from(d).join("native"));
    let xdg = var("XDG_RUNTIME_DIR").map(|d| PathBuf::from(d).join("pulse/native"));
    [server, runtime, xdg]
        .into_iter()
        .flatten()
        .find(|p| p.exists())
}

/// A missing default device (e.g. no microphone) is no error.
fn none_if_missing<T>(e: PulseError) -> Result<Option<T>> {
    match e {
        PulseError::Protocol(pa::ProtocolError::ServerError(pa::PulseError::NoEntity)) => Ok(None),
        e => Err(e),
    }
}

fn map_channels(v: &pa::ChannelVolume, f: impl Fn(Volume) -> Volume) -> pa::ChannelVolume {
    let mut out = pa::ChannelVolume::empty();
    for c in v.channels() {
        out.push(f(*c));
    }
    out
}

/// First channel in percent, over-amplified shown full.
fn percent(v: &pa::ChannelVolume) -> Option<u8> {
    let raw = u64::from(v.channels().first()?.as_u32());
    let norm = u64::from(Volume::NORM.as_u32());
    Some(((raw * 100 + norm / 2) / norm).min(100) as u8)
}

fn from_percent(p: u8) -> Volume {
    let raw = u64::from(Volume::NORM.as_u32()) * u64::from(p.min(100)) / 100;
    Volume::from_u32_clamped(u32::try_from(raw).unwrap_or(u32::MAX))
}

/// `v` moved by `delta` percent; turning up stops at 100 % (an already
/// louder channel stays where it is).
fn step(v: Volume, delta: i32) -> Volume {
    let norm = i64::from(Volume::NORM.as_u32());
    let raw = i64::from(v.as_u32());
    let moved = raw + i64::from(delta) * norm / 100;
    let target = if delta > 0 {
        moved.min(norm.max(raw))
    } else {
        moved.max(0)
    };
    Volume::from_u32_clamped(u32::try_from(target).unwrap_or(0))
}

fn prop(props: &pa::Props, key: &CStr) -> Option<String> {
    let bytes = props.get_bytes(key)?;
    let s = CStr::from_bytes_until_nul(bytes)
        .map(CStr::to_bytes)
        .unwrap_or(bytes);
    let s = String::from_utf8_lossy(s).trim().to_owned();
    (!s.is_empty()).then_some(s)
}

fn stream(i: &pa::SinkInputInfo) -> Stream {
    let p = |k: &CStr| prop(&i.props, k);
    Stream {
        index: i.index,
        name: p(c"application.name"),
        binary: p(c"application.process.binary"),
        ids: [c"application.icon_name", c"application.id"]
            .into_iter()
            .filter_map(p)
            .collect(),
        volume: percent(&i.cvolume).unwrap_or(0),
        muted: i.muted,
    }
}

/// Short name of a sink: node nick (e.g. "USB-C Audio" or the monitor
/// name for HDMI), else its description.
fn sink_name(s: &pa::SinkInfo) -> Option<String> {
    prop(&s.props, c"node.nick")
        .or_else(|| prop(&s.props, c"device.description"))
        .or_else(|| {
            s.description
                .as_deref()
                .map(|d| d.to_string_lossy().into_owned())
        })
        .filter(|n| !n.is_empty())
}

/// A name for the connection as the server shows it.
pub fn client_name(name: &str) -> CString {
    CString::new(name).unwrap_or_default()
}

#[cfg(test)]
mod tests {
    use super::*;

    fn pct(p: u8) -> Volume {
        from_percent(p)
    }

    #[test]
    fn next_sink_wraps() {
        let sinks = [c"a", c"b", c"c"];
        assert_eq!(next_sink(&sinks, Some(c"a")), Some(c"b"));
        assert_eq!(next_sink(&sinks, Some(c"c")), Some(c"a"));
        assert_eq!(next_sink(&sinks, Some(c"gone")), Some(c"a"));
        assert_eq!(next_sink(&sinks, None), Some(c"a"));
        assert_eq!(next_sink(&[c"a"], Some(c"a")), None);
        assert_eq!(next_sink(&[], None), None);
    }

    #[test]
    fn steps_volume() {
        let mut cv = pa::ChannelVolume::empty();
        cv.push(pct(68));
        assert_eq!(percent(&cv), Some(68));
        assert_eq!(percent(&pa::ChannelVolume::empty()), None);
        let p = |v: Volume| {
            let mut c = pa::ChannelVolume::empty();
            c.push(v);
            percent(&c).unwrap()
        };
        assert_eq!(p(step(pct(50), 5)), 55);
        assert_eq!(p(step(pct(98), 5)), 100);
        assert_eq!(p(step(pct(3), -5)), 0);
        // Over-amplified: up keeps it, down lowers it.
        let loud = Volume::from_u32_clamped(Volume::NORM.as_u32() * 3 / 2);
        assert_eq!(step(loud, 5), loud);
        assert!(step(loud, -5).as_u32() < loud.as_u32());
        assert_eq!(from_percent(100), Volume::NORM);
        assert_eq!(from_percent(0).as_u32(), 0);
    }

    #[test]
    fn reads_props() {
        let mut props = pa::Props::new();
        props.set(pa::Prop::ApplicationName, c"Spotify");
        props.set_bytes(c"application.id", b"  \0");
        assert_eq!(
            prop(&props, c"application.name").as_deref(),
            Some("Spotify")
        );
        assert_eq!(prop(&props, c"application.id"), None);
        assert_eq!(prop(&props, c"missing"), None);
    }

    /// `cargo test -p luneodeck-core live_audio -- --ignored`
    #[tokio::test]
    #[ignore = "needs a running audio server; changes levels and restores them"]
    async fn live_audio() -> Result<()> {
        use std::time::Duration;
        let mut p = Pulse::connect(&client_name("luneodeck-test")).await?;
        p.subscribe().await?;
        let mut before = Levels::default();
        p.read(&mut before).await?;
        assert!(before.volume.is_some() && before.output.is_some());
        let down = if before.volume >= Some(50) { -5 } else { 5 };
        p.apply(&AudioOp::SinkVolume(down)).await?;
        let ev = tokio::time::timeout(Duration::from_secs(2), p.event()).await;
        assert!(matches!(ev, Ok(Ok(Event::Device))), "{ev:?}");
        let mut mid = Levels::default();
        p.read(&mut mid).await?;
        assert_eq!(
            i32::from(mid.volume.unwrap()),
            i32::from(before.volume.unwrap()) + down
        );
        p.apply(&AudioOp::SinkVolume(-down)).await?;
        if before.mic_muted.is_some() {
            p.apply(&AudioOp::SourceMuteToggle).await?;
            let mut m = Levels::default();
            p.read(&mut m).await?;
            assert_eq!(m.mic_muted, before.mic_muted.map(|b| !b));
            p.apply(&AudioOp::SourceMuteToggle).await?;
        }
        let mut after = Levels::default();
        p.read(&mut after).await?;
        assert_eq!(after, before);
        assert!(!p.take_events().is_empty() || p.event().await.is_ok());
        Ok(())
    }
}
