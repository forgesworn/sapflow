//! Bounded, sans-IO RTMP publishing over a caller-owned ordered byte stream.
//!
//! The caller owns TCP, TLS (including certificate/hostname validation),
//! socket write deadlines and reconnection policy. Drain [`Publisher::take_output`]
//! into a separately bounded socket queue; taking bytes is an ownership transfer,
//! not evidence that they reached the peer. Never retry an input after `feed`
//! fails. Media backpressure is retryable and changes no protocol state.
//!
//! This client implements the original version-3 handshake and checks S2's
//! time/random echo. Digest handshakes are explicitly refused, not accepted
//! without validation. The deterministic handshake filler is not cryptography;
//! RTMP itself supplies no confidentiality or server authentication.

use std::collections::VecDeque;

use crate::TrackSet;

use super::amf0::{self, Amf0Error, Value};
use super::chunk::{ChunkError, ChunkReader, ChunkWriter, MAX_HEADER, Message, Read};
use super::handshake::PACKET;

const OUT_CHUNK: u32 = 4096;
const MAX_WIRE_MESSAGE: usize = 0x00ff_ffff;
const MAX_CONFIG_STRING: usize = 4096;
const MIN_ACK_WINDOW: u32 = 4096;

/// Per-connection payload bounds, excluding output transferred to the caller.
/// Input includes incomplete chunks and all partially assembled messages.
/// Allocator capacities and chunk-header state are additional costs.
#[derive(Clone)]
pub struct PublisherConfig {
    /// The RTMP application name (the `app` property of `connect`).
    pub app: String,
    /// Stream name/key, including any destination-authorised query parameters.
    pub stream_key: String,
    /// The destination's RTMP(S) application URL. This module does not open it.
    pub tc_url: String,
    /// Most bytes held from the peer, counting incomplete chunks and partial
    /// messages. Default 1 MiB; at least one handshake (3073 bytes) and at most
    /// 16 MiB.
    pub max_input_bytes: usize,
    /// Most bytes queued for the transport. Media that would pass it fails with
    /// [`ClientError::Backpressure`]. Default 4 MiB; 8 KiB to 64 MiB.
    pub max_output_bytes: usize,
    /// Largest media message, its FLV tag header included. Default 1 MiB; at
    /// most 16 MiB less one byte.
    pub max_media_bytes: usize,
    /// Deadline for the complete handshake/connect/createStream/publish exchange.
    pub startup_timeout_ms: u64,
    /// Maximum residence of media wire bytes still owned by this publisher.
    /// Drive `next_deadline_ms` with a real timer, including after publication.
    pub max_output_age_ms: u64,
    /// Optional receive-idle deadline after publication. Some origins send no
    /// unsolicited controls, so the default is disabled.
    pub receive_idle_timeout_ms: Option<u64>,
}

impl PublisherConfig {
    /// A configuration for the given destination with the default limits and
    /// timeouts: 15 s to start up, media output at most 1 s old, no
    /// receive-idle timeout.
    pub fn new(app: String, stream_key: String, tc_url: String) -> Self {
        Self {
            app,
            stream_key,
            tc_url,
            max_input_bytes: 1 << 20,
            max_output_bytes: 4 << 20,
            max_media_bytes: 1 << 20,
            startup_timeout_ms: 15_000,
            max_output_age_ms: 1000,
            receive_idle_timeout_ms: None,
        }
    }
}

/// Where a [`Publisher`] has got to.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum PublisherState {
    /// C0 and C1 are sent; waiting for S0, S1 and S2.
    Handshaking,
    /// `connect` is sent; waiting for its `_result`.
    Connecting,
    /// `createStream` is sent; waiting for its `_result`.
    CreatingStream,
    /// `publish` is sent; waiting for `NetStream.Publish.Start`.
    AwaitingPublish,
    /// The server accepted the publish: media may be sent.
    Publishing,
    /// `closeStream` is queued; the server's reply is optional.
    Finishing,
    /// Ended by [`Publisher::cancel`] or by the server; nothing more is sent
    /// or accepted.
    Closed,
    /// Stopped by an error, a timeout or a disconnect.
    Failed,
}

/// Why a [`Publisher`] call failed or the publish ended.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum ClientError {
    /// A [`PublisherConfig`] string is empty, over 4096 bytes or contains NUL,
    /// or a limit or timeout is out of range.
    InvalidConfig,
    /// The server's S0 version is not 3; carries the version it sent.
    UnsupportedVersion(u8),
    /// The server answered with a digest-form handshake, which this client does
    /// not support.
    UnsupportedDigestHandshake,
    /// S2 did not echo C1's time and random bytes.
    InvalidHandshakeEcho,
    /// The chunk layer refused the server's input.
    Chunk(ChunkError),
    /// A command from the server could not be decoded.
    Amf0(Amf0Error),
    /// A message of this type id was malformed: a control message of the wrong
    /// size or on the wrong chunk stream, or a bad command wrapper.
    Malformed(u8),
    /// A command or response that does not fit the current step.
    UnexpectedResponse,
    /// The server refused or ended the publish (`_error`, or `onStatus` at
    /// level `error`). Carries the status code, or `remote error` if it gave
    /// none, cut to 256 characters.
    Refused(String),
    /// Input from the server would pass `max_input_bytes`, or it asked for a
    /// chunk size too large for that budget.
    InputOverBudget,
    /// Media was not queued. Drain output and retry or drop by media policy.
    Backpressure,
    /// A media message passed `max_media_bytes` or the 16 MiB wire limit.
    MediaTooLarge,
    /// Empty data, a sample sent before its sequence header, or a composition
    /// offset outside the signed 24-bit range.
    InvalidMedia,
    /// Media or [`Publisher::finish`] before the server accepted the publish.
    NotPublishing,
    /// The publisher is closed, failed or finishing.
    Closed,
    /// The transport ended ([`Publisher::disconnected`]), or the server ended
    /// the stream with a Stream EOF event.
    Disconnected,
    /// A deadline from [`Publisher::next_deadline_ms`] passed.
    Timeout,
    /// A time passed in was earlier than a previous one; all times must come
    /// from one monotonic clock.
    TimeWentBackwards,
}

impl std::fmt::Display for ClientError {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        match self {
            Self::InvalidConfig => f.write_str("invalid RTMP publisher configuration"),
            Self::UnsupportedVersion(v) => write!(f, "unsupported RTMP version {v}"),
            Self::UnsupportedDigestHandshake => f.write_str("digest server handshake unsupported"),
            Self::InvalidHandshakeEcho => f.write_str("invalid RTMP server handshake echo"),
            Self::Chunk(e) => write!(f, "{e}"),
            Self::Amf0(e) => write!(f, "{e}"),
            Self::Malformed(t) => write!(f, "malformed RTMP message type {t}"),
            Self::UnexpectedResponse => f.write_str("unexpected RTMP response"),
            Self::Refused(code) => write!(f, "RTMP publication refused: {code}"),
            Self::InputOverBudget => f.write_str("RTMP input budget exceeded"),
            Self::Backpressure => f.write_str("RTMP output budget exhausted"),
            Self::MediaTooLarge => f.write_str("RTMP media message too large"),
            Self::InvalidMedia => f.write_str("invalid RTMP media"),
            Self::NotPublishing => f.write_str("RTMP publish not yet accepted"),
            Self::Closed => f.write_str("RTMP publisher closed"),
            Self::Disconnected => f.write_str("RTMP transport disconnected"),
            Self::Timeout => f.write_str("RTMP publisher timed out"),
            Self::TimeWentBackwards => f.write_str("RTMP monotonic clock went backwards"),
        }
    }
}

impl std::error::Error for ClientError {}

impl From<ChunkError> for ClientError {
    fn from(value: ChunkError) -> Self {
        Self::Chunk(value)
    }
}

impl From<Amf0Error> for ClientError {
    fn from(value: Amf0Error) -> Self {
        Self::Amf0(value)
    }
}

/// One RTMP publish to a server: handshake, `connect`, `createStream` and
/// `publish`, then media as FLV tag bodies. Sans-IO: the caller moves bytes
/// with [`Publisher::feed`] and [`Publisher::take_output`].
pub struct Publisher {
    config: PublisherConfig,
    state: PublisherState,
    reader: ChunkReader,
    writer: ChunkWriter,
    input: Vec<u8>,
    output: Vec<u8>,
    pending_output: VecDeque<PendingOutput>,
    pending_bytes: usize,
    retained_pending_bytes: usize,
    handshake_output_bytes: usize,
    sent: u64,
    peer_acknowledged: u64,
    peer_limit_type: Option<u8>,
    blocked_since_ms: Option<u64>,
    media_output_since_ms: Option<u64>,
    c1: Option<Box<[u8; PACKET]>>,
    stream_id: u32,
    started_ms: u64,
    last_now_ms: u64,
    last_received_ms: u64,
    received: u64,
    acknowledged_at: u64,
    ack_window: Option<u32>,
    peer_bandwidth: Option<u32>,
    peer_acknowledgement: u32,
    avc_configured: bool,
    aac_configured: bool,
    ex_video_fourcc: Option<[u8; 4]>,
    ex_audio_fourcc: Option<[u8; 4]>,
    tracks: Option<TrackSet>,
}

struct PendingOutput {
    bytes: Vec<u8>,
    position: usize,
}

impl Publisher {
    /// Starts C0/C1 immediately. `now_ms` and later times use one monotonic clock.
    pub fn new(config: PublisherConfig, seed: u64, now_ms: u64) -> Result<Self, ClientError> {
        if [&config.app, &config.stream_key, &config.tc_url]
            .iter()
            .any(|s| s.is_empty() || s.len() > MAX_CONFIG_STRING || s.contains('\0'))
            || !(1 + 2 * PACKET..=16 << 20).contains(&config.max_input_bytes)
            || !(8192..=64 << 20).contains(&config.max_output_bytes)
            || !(1..=MAX_WIRE_MESSAGE).contains(&config.max_media_bytes)
            || config.startup_timeout_ms == 0
            || config.max_output_age_ms == 0
            || config.receive_idle_timeout_ms == Some(0)
        {
            return Err(ClientError::InvalidConfig);
        }
        let mut c1 = Box::new([0u8; PACKET]);
        let mut rng = seed;
        for part in c1[8..].chunks_mut(8) {
            rng = rng.wrapping_add(0x9e37_79b9_7f4a_7c15);
            let mut z = rng;
            z = (z ^ (z >> 30)).wrapping_mul(0xbf58_476d_1ce4_e5b9);
            z = (z ^ (z >> 27)).wrapping_mul(0x94d0_49bb_1331_11eb);
            z ^= z >> 31;
            part.copy_from_slice(&z.to_le_bytes()[..part.len()]);
        }
        let mut output = Vec::with_capacity(PACKET + 1);
        output.push(3);
        output.extend_from_slice(c1.as_slice());
        Ok(Self {
            reader: ChunkReader::new(config.max_input_bytes),
            config,
            state: PublisherState::Handshaking,
            writer: ChunkWriter::default(),
            input: Vec::new(),
            output,
            pending_output: VecDeque::new(),
            pending_bytes: 0,
            retained_pending_bytes: 0,
            handshake_output_bytes: PACKET + 1,
            sent: 0,
            peer_acknowledged: 0,
            peer_limit_type: None,
            blocked_since_ms: None,
            media_output_since_ms: None,
            c1: Some(c1),
            stream_id: 0,
            started_ms: now_ms,
            last_now_ms: now_ms,
            last_received_ms: now_ms,
            received: 0,
            acknowledged_at: 0,
            ack_window: None,
            peer_bandwidth: None,
            peer_acknowledgement: 0,
            avc_configured: false,
            aac_configured: false,
            ex_video_fourcc: None,
            ex_audio_fourcc: None,
            tracks: None,
        })
    }

    /// Where the publish has got to.
    pub fn state(&self) -> PublisherState {
        self.state
    }

    /// One immutable, explicit track set, before any codec configuration or
    /// media. Omitting this call preserves the legacy wire output. A declaration
    /// made before acceptance is emitted immediately after Publish.Start; one
    /// made after acceptance is committed only after its bounded output fits.
    pub fn declare_tracks(&mut self, tracks: TrackSet) -> Result<(), ClientError> {
        if matches!(
            self.state,
            PublisherState::Closed | PublisherState::Failed | PublisherState::Finishing
        ) {
            return Err(ClientError::Closed);
        }
        if let Some(current) = self.tracks {
            return if current == tracks {
                Ok(())
            } else {
                Err(ClientError::InvalidConfig)
            };
        }
        if self.avc_configured || self.aac_configured {
            return Err(ClientError::InvalidConfig);
        }
        if self.state == PublisherState::Publishing {
            self.track_metadata(tracks)?;
        }
        self.tracks = Some(tracks);
        Ok(())
    }

    fn track_metadata(&mut self, tracks: TrackSet) -> Result<(), ClientError> {
        let mut properties = vec![
            ("hasVideo".into(), Value::Boolean(tracks.has_video())),
            ("hasAudio".into(), Value::Boolean(tracks.has_audio())),
        ];
        if tracks.has_video() {
            properties.push(("videocodecid".into(), Value::Number(7.0)));
        }
        if tracks.has_audio() {
            properties.push(("audiocodecid".into(), Value::Number(10.0)));
        }
        // Only fixed keys/scalars enter this cold message. No caller strings,
        // credentials or payloads are copied into metadata.
        let mut body = Vec::with_capacity(128);
        for value in [
            Value::String("@setDataFrame".into()),
            Value::String("onMetaData".into()),
            Value::Object(properties),
        ] {
            amf0::encode(&value, &mut body);
        }
        if body.len() > 256 {
            return Err(ClientError::InvalidConfig);
        }
        self.write(5, 18, self.stream_id, 0, &body)?;
        self.media_output_since_ms.get_or_insert(self.last_now_ms);
        Ok(())
    }

    /// Bytes queued for the transport that [`Publisher::take_output`] has not
    /// yet handed out, handshake included.
    pub fn queued_output_bytes(&self) -> usize {
        self.output.len() + self.pending_bytes
    }

    /// Bytes held from the server: input not yet parsed, plus partial messages.
    pub fn buffered_input_bytes(&self) -> usize {
        self.input.len().saturating_add(self.reader.buffered())
    }

    /// Last peer acknowledgement sequence, modulo 2^32; this is not a delivery
    /// acknowledgement for a particular media sample.
    pub fn peer_acknowledgement(&self) -> u32 {
        self.peer_acknowledgement
    }

    /// Validated cumulative post-handshake peer byte progress, not playback.
    pub fn peer_acknowledged_bytes(&self) -> u64 {
        self.peer_acknowledged
    }
    /// Absolute end of FIFO output in the acknowledgement byte coordinate.
    /// None on overflow; handshake bytes are excluded.
    pub fn output_end_position(&self) -> Option<u64> {
        self.sent.checked_add(
            self.queued_output_bytes()
                .checked_sub(self.handshake_output_bytes)? as u64,
        )
    }

    /// Wire bytes transferred after the handshake and not yet cumulatively
    /// acknowledged. Neither transfer nor RTMP acknowledgement proves playback.
    pub fn outstanding_output_bytes(&self) -> u64 {
        self.sent - self.peer_acknowledged
    }

    /// The window the server set with Set Peer Bandwidth: the most bytes that
    /// may be unacknowledged after the handshake. `None` until it sets one.
    pub fn peer_output_window(&self) -> Option<u32> {
        self.peer_bandwidth
    }

    /// Absolute monotonic deadline. Refresh transport time with `tick` before
    /// queueing media; arm one timer after each operation, cancelling it on None.
    /// A window-blocked publisher needs this even when the origin is silent.
    pub fn next_deadline_ms(&self) -> Option<u64> {
        if matches!(self.state, PublisherState::Closed | PublisherState::Failed) {
            return None;
        }
        let startup = (!matches!(
            self.state,
            PublisherState::Publishing | PublisherState::Finishing
        ))
        .then(|| {
            self.started_ms
                .saturating_add(self.config.startup_timeout_ms)
        });
        let blocked = self
            .blocked_since_ms
            .map(|since| since.saturating_add(self.config.startup_timeout_ms));
        let media = self
            .media_output_since_ms
            .map(|since| since.saturating_add(self.config.max_output_age_ms));
        let idle = (self.state == PublisherState::Publishing)
            .then_some(self.config.receive_idle_timeout_ms)
            .flatten()
            .map(|limit| self.last_received_ms.saturating_add(limit));
        [startup, blocked, media, idle].into_iter().flatten().min()
    }

    /// Transfer only bytes admitted by the peer's outstanding-byte window.
    /// Empty output with queued bytes means wait for an acknowledgement. The
    /// caller keeps one write in flight and must drive `tick` while blocked.
    /// Handshake bytes precede RTMP acknowledgement accounting. Partial takes
    /// add one wire copy; retained segment prefixes remain in the local budget
    /// until their segment is released, avoiding repeated buffer compaction.
    pub fn take_output(&mut self) -> Vec<u8> {
        let credit = self.peer_bandwidth.map_or(usize::MAX, |window| {
            u64::from(window).saturating_sub(self.sent - self.peer_acknowledged) as usize
        });
        let limit = credit.saturating_add(self.handshake_output_bytes);
        if self.queued_output_bytes() == 0 {
            self.blocked_since_ms = None;
            self.media_output_since_ms = None;
            return Vec::new();
        }
        if limit == 0 {
            self.blocked_since_ms.get_or_insert(self.last_now_ms);
            return Vec::new();
        }
        let mut result = Vec::new();
        while result.len() < limit {
            if self.pending_output.is_empty() {
                if self.output.len() <= limit - result.len() {
                    if result.is_empty() {
                        result = std::mem::take(&mut self.output);
                    } else {
                        result.append(&mut self.output);
                    }
                    break;
                }
                let bytes = std::mem::take(&mut self.output);
                self.pending_bytes += bytes.len();
                self.retained_pending_bytes += bytes.len();
                self.pending_output
                    .push_back(PendingOutput { bytes, position: 0 });
            }
            let Some(front) = self.pending_output.front_mut() else {
                break;
            };
            let count = (front.bytes.len() - front.position).min(limit - result.len());
            result.extend_from_slice(&front.bytes[front.position..front.position + count]);
            front.position += count;
            self.pending_bytes -= count;
            if front.position == front.bytes.len()
                && let Some(done) = self.pending_output.pop_front()
            {
                self.retained_pending_bytes -= done.bytes.len();
            }
        }
        let handshake = result.len().min(self.handshake_output_bytes);
        self.handshake_output_bytes -= handshake;
        let Some(sent) = self.sent.checked_add((result.len() - handshake) as u64) else {
            self.release(PublisherState::Failed);
            return Vec::new();
        };
        self.sent = sent;
        if self.queued_output_bytes() == 0 {
            self.media_output_since_ms = None;
        }
        if self.queued_output_bytes() > 0
            && self
                .peer_bandwidth
                .is_some_and(|window| self.sent - self.peer_acknowledged >= u64::from(window))
        {
            self.blocked_since_ms.get_or_insert(self.last_now_ms);
        } else {
            self.blocked_since_ms = None;
        }
        result
    }

    fn retained_output_bytes(&self) -> usize {
        self.output.len() + self.retained_pending_bytes
    }

    /// Return a fully written output buffer for reuse. The caller must retain
    /// any partially written buffer itself. Oversized/unused buffers are dropped.
    /// This avoids a fresh chunk-output allocation per sample when the transport
    /// can return ownership after writes. Returns whether the buffer was retained.
    pub fn recycle_output(&mut self, mut buffer: Vec<u8>) -> bool {
        if matches!(self.state, PublisherState::Closed | PublisherState::Failed)
            || !self.output.is_empty()
            || buffer.capacity() > self.config.max_output_bytes
            || buffer.capacity() <= self.output.capacity()
        {
            return false;
        }
        buffer.clear();
        self.output = buffer;
        true
    }

    /// Feed an ordered transport read. Protocol/control failures close the client
    /// and discard all queued media, including a refusal after Publish.Start.
    pub fn feed(&mut self, bytes: &[u8], now_ms: u64) -> Result<(), ClientError> {
        self.tick(now_ms)?;
        let result = self.feed_inner(bytes, now_ms);
        if result.is_err() {
            self.release(PublisherState::Failed);
        }
        result
    }

    fn feed_inner(&mut self, bytes: &[u8], now_ms: u64) -> Result<(), ClientError> {
        if bytes.len().saturating_add(self.buffered_input_bytes()) > self.config.max_input_bytes {
            return Err(ClientError::InputOverBudget);
        }
        self.input.extend_from_slice(bytes);
        if !bytes.is_empty() {
            self.last_received_ms = now_ms;
        }
        // Count post-handshake bytes, matching the existing server session.
        let mut incoming = bytes.len();
        if self.state == PublisherState::Handshaking {
            if let Some(&version) = self.input.first()
                && version != 3
            {
                return Err(ClientError::UnsupportedVersion(version));
            }
            if self.input.len() < 1 + 2 * PACKET {
                return Ok(());
            }
            let s1 = &self.input[1..1 + PACKET];
            let s2 = &self.input[1 + PACKET..1 + 2 * PACKET];
            if s1[4..8] != [0, 0, 0, 0] {
                return Err(ClientError::UnsupportedDigestHandshake);
            }
            let c1 = self.c1.as_ref().ok_or(ClientError::UnexpectedResponse)?;
            // The second time field is the peer's receipt time and may differ.
            if s2[..4] != c1[..4] || s2[8..] != c1[8..] {
                return Err(ClientError::InvalidHandshakeEcho);
            }
            if self.retained_output_bytes().saturating_add(PACKET) > self.config.max_output_bytes {
                return Err(ClientError::Backpressure);
            }
            self.output.extend_from_slice(s1);
            self.handshake_output_bytes += PACKET;
            self.input.drain(..1 + 2 * PACKET);
            self.c1 = None;
            incoming = self.input.len();
            self.control(1, &OUT_CHUNK.to_be_bytes())?;
            self.writer.set_chunk_size(OUT_CHUNK);
            self.command(
                0,
                &[
                    Value::String("connect".into()),
                    Value::Number(1.0),
                    Value::Object(vec![
                        ("app".into(), Value::String(self.config.app.clone())),
                        ("tcUrl".into(), Value::String(self.config.tc_url.clone())),
                        ("type".into(), Value::String("nonprivate".into())),
                        (
                            "flashVer".into(),
                            Value::String("FMLE/3.0 (compatible; Sapflow)".into()),
                        ),
                        ("objectEncoding".into(), Value::Number(0.0)),
                    ]),
                ],
            )?;
            self.state = PublisherState::Connecting;
        }
        self.received = self.received.wrapping_add(incoming as u64);
        let mut pos = 0;
        loop {
            match self.reader.read(&self.input[pos..])? {
                Read::NeedMore => break,
                Read::Chunk { consumed, message } => {
                    pos += consumed;
                    if let Some(message) = message {
                        self.message(message)?;
                        if self.state == PublisherState::Closed {
                            return Ok(());
                        }
                    }
                }
            }
        }
        self.input.drain(..pos);
        if let Some(window) = self.ack_window
            && self.received.wrapping_sub(self.acknowledged_at) >= u64::from(window)
        {
            self.control(3, &(self.received as u32).to_be_bytes())?;
            self.acknowledged_at = self.received;
        }
        Ok(())
    }

    /// Drive the startup/optional receive-idle deadline even when no bytes arrive.
    pub fn tick(&mut self, now_ms: u64) -> Result<(), ClientError> {
        if matches!(self.state, PublisherState::Closed | PublisherState::Failed) {
            return Err(ClientError::Closed);
        }
        let error = if now_ms < self.last_now_ms {
            Some(ClientError::TimeWentBackwards)
        } else if self
            .next_deadline_ms()
            .is_some_and(|deadline| now_ms >= deadline)
        {
            Some(ClientError::Timeout)
        } else {
            None
        };
        self.last_now_ms = now_ms;
        if let Some(error) = error {
            self.release(PublisherState::Failed);
            return Err(error);
        }
        Ok(())
    }

    /// Immediate cancellation. The caller closes its transport and drops any
    /// separately held output; no buffered media or handshake remains here.
    pub fn cancel(&mut self) {
        self.release(PublisherState::Closed);
    }

    /// Report socket EOF/reset. A new transport requires a new publisher.
    pub fn disconnected(&mut self) -> Result<(), ClientError> {
        if matches!(self.state, PublisherState::Closed | PublisherState::Failed) {
            return Err(ClientError::Closed);
        }
        self.release(PublisherState::Failed);
        Err(ClientError::Disconnected)
    }

    /// Queue closeStream after all already queued media. Backpressure is retryable.
    /// On success, drain the final output before closing the transport. A matching
    /// optional reply transitions Finishing to Closed; origins need not reply.
    pub fn finish(&mut self) -> Result<(), ClientError> {
        self.require_publishing()?;
        self.command(
            self.stream_id,
            &[
                Value::String("closeStream".into()),
                Value::Number(3.0),
                Value::Null,
            ],
        )?;
        self.state = PublisherState::Finishing;
        self.started_ms = self.last_now_ms;
        Ok(())
    }

    /// AVCDecoderConfigurationRecord to an FLV AVC sequence header.
    pub fn send_avc_config(&mut self, data: &[u8]) -> Result<(), ClientError> {
        self.send_avc_config_at(0, data)
    }

    /// Resend a changed/repeated AVC configuration at the current wrapping DTS,
    /// before the next access unit using it. The client does not rewrite timestamps.
    pub fn send_avc_config_at(&mut self, timestamp: u32, data: &[u8]) -> Result<(), ClientError> {
        self.require_track(true)?;
        if data.is_empty() {
            return Err(ClientError::InvalidMedia);
        }
        self.media(6, 9, timestamp, &[0x17, 0, 0, 0, 0], data)?;
        self.avc_configured = true;
        Ok(())
    }

    /// AAC AudioSpecificConfig to an FLV AAC sequence header.
    pub fn send_aac_config(&mut self, data: &[u8]) -> Result<(), ClientError> {
        self.send_aac_config_at(0, data)
    }

    /// Resend AudioSpecificConfig at the current wrapping timestamp before the
    /// next access unit using it. The platform owns codec-change detection.
    pub fn send_aac_config_at(&mut self, timestamp: u32, data: &[u8]) -> Result<(), ClientError> {
        self.require_track(false)?;
        if data.is_empty() {
            return Err(ClientError::InvalidMedia);
        }
        self.media(4, 8, timestamp, &[0xaf, 0], data)?;
        self.aac_configured = true;
        Ok(())
    }

    /// Length-prefixed AVC access unit (AVCC, not Annex B). Timestamp is DTS;
    /// composition offset is signed milliseconds in the FLV 24-bit range.
    pub fn send_avc(
        &mut self,
        timestamp: u32,
        composition_ms: i32,
        keyframe: bool,
        data: &[u8],
    ) -> Result<(), ClientError> {
        self.require_track(true)?;
        if !self.avc_configured
            || data.is_empty()
            || !(-8_388_608..=8_388_607).contains(&composition_ms)
        {
            return Err(ClientError::InvalidMedia);
        }
        let offset = composition_ms.to_be_bytes();
        self.media(
            6,
            9,
            timestamp,
            &[
                if keyframe { 0x17 } else { 0x27 },
                1,
                offset[1],
                offset[2],
                offset[3],
            ],
            data,
        )
    }

    /// A raw AAC access unit without ADTS framing.
    pub fn send_aac(&mut self, timestamp: u32, data: &[u8]) -> Result<(), ClientError> {
        self.require_track(false)?;
        if !self.aac_configured || data.is_empty() {
            return Err(ClientError::InvalidMedia);
        }
        self.media(4, 8, timestamp, &[0xaf, 1], data)
    }

    /// Enhanced RTMP video sequence start (`IsExHeader`, `PacketType = 0`).
    /// Supports FourCCs `avc1`, `hvc1` and `av01`.
    pub fn send_ex_video_config_at(
        &mut self,
        fourcc: [u8; 4],
        timestamp: u32,
        data: &[u8],
    ) -> Result<(), ClientError> {
        self.require_track(true)?;
        if data.is_empty() || !matches!(&fourcc, b"avc1" | b"hvc1" | b"av01") {
            return Err(ClientError::InvalidMedia);
        }
        let header = [0x90, fourcc[0], fourcc[1], fourcc[2], fourcc[3]];
        self.media(6, 9, timestamp, &header, data)?;
        self.ex_video_fourcc = Some(fourcc);
        Ok(())
    }

    /// Enhanced RTMP video coded frame (`IsExHeader`, `PacketType = 1` or `3`).
    pub fn send_ex_video(
        &mut self,
        fourcc: [u8; 4],
        timestamp: u32,
        composition_ms: i32,
        keyframe: bool,
        data: &[u8],
    ) -> Result<(), ClientError> {
        self.require_track(true)?;
        if self.ex_video_fourcc != Some(fourcc)
            || data.is_empty()
            || !(-8_388_608..=8_388_607).contains(&composition_ms)
        {
            return Err(ClientError::InvalidMedia);
        }
        let ft = if keyframe { 1u8 } else { 2u8 };
        if &fourcc == b"av01" {
            let header = [
                0x80 | (ft << 4) | 1,
                fourcc[0],
                fourcc[1],
                fourcc[2],
                fourcc[3],
            ];
            return self.media(6, 9, timestamp, &header, data);
        }
        let ptype = if composition_ms == 0 { 3u8 } else { 1u8 };
        if ptype == 3 {
            let header = [
                0x80 | (ft << 4) | 3,
                fourcc[0],
                fourcc[1],
                fourcc[2],
                fourcc[3],
            ];
            self.media(6, 9, timestamp, &header, data)
        } else {
            let offset = composition_ms.to_be_bytes();
            let header = [
                0x80 | (ft << 4) | 1,
                fourcc[0],
                fourcc[1],
                fourcc[2],
                fourcc[3],
                offset[1],
                offset[2],
                offset[3],
            ];
            self.media(6, 9, timestamp, &header, data)
        }
    }

    /// Enhanced RTMP audio sequence start (`SoundFormat = 9`, `PacketType = 0`).
    /// Supports FourCCs `mp4a` and `Opus`.
    pub fn send_ex_audio_config_at(
        &mut self,
        fourcc: [u8; 4],
        timestamp: u32,
        data: &[u8],
    ) -> Result<(), ClientError> {
        self.require_track(false)?;
        if data.is_empty() || !matches!(&fourcc, b"mp4a" | b"Opus") {
            return Err(ClientError::InvalidMedia);
        }
        let header = [0x90, fourcc[0], fourcc[1], fourcc[2], fourcc[3]];
        self.media(4, 8, timestamp, &header, data)?;
        self.ex_audio_fourcc = Some(fourcc);
        Ok(())
    }

    /// Enhanced RTMP audio frame (`SoundFormat = 9`, `PacketType = 1`).
    pub fn send_ex_audio(
        &mut self,
        fourcc: [u8; 4],
        timestamp: u32,
        data: &[u8],
    ) -> Result<(), ClientError> {
        self.require_track(false)?;
        if self.ex_audio_fourcc != Some(fourcc) || data.is_empty() {
            return Err(ClientError::InvalidMedia);
        }
        let header = [0x91, fourcc[0], fourcc[1], fourcc[2], fourcc[3]];
        self.media(4, 8, timestamp, &header, data)
    }

    fn require_track(&self, video: bool) -> Result<(), ClientError> {
        self.require_publishing()?;
        if self.tracks.is_some_and(|tracks| {
            if video {
                !tracks.has_video()
            } else {
                !tracks.has_audio()
            }
        }) {
            return Err(ClientError::InvalidMedia);
        }
        Ok(())
    }

    fn require_publishing(&self) -> Result<(), ClientError> {
        match self.state {
            PublisherState::Publishing => Ok(()),
            PublisherState::Closed | PublisherState::Failed | PublisherState::Finishing => {
                Err(ClientError::Closed)
            }
            _ => Err(ClientError::NotPublishing),
        }
    }

    fn release(&mut self, state: PublisherState) {
        self.state = state;
        self.input = Vec::new();
        self.output = Vec::new();
        self.pending_output.clear();
        self.pending_bytes = 0;
        self.retained_pending_bytes = 0;
        self.handshake_output_bytes = 0;
        self.blocked_since_ms = None;
        self.media_output_since_ms = None;
        self.c1 = None;
        self.reader = ChunkReader::new(self.config.max_input_bytes);
        self.config.stream_key = String::new();
        self.avc_configured = false;
        self.aac_configured = false;
    }

    fn message(&mut self, message: Message) -> Result<(), ClientError> {
        let p = message.payload.as_slice();
        match message.type_id {
            1..=6 if message.csid != 2 || message.stream_id != 0 => {
                return Err(ClientError::Malformed(message.type_id));
            }
            1 => {
                let size = exact_u32(p).ok_or(ClientError::Malformed(1))?;
                if size as usize > self.config.max_input_bytes.saturating_sub(MAX_HEADER) {
                    return Err(ClientError::InputOverBudget);
                }
                self.reader.set_chunk_size(size)?;
            }
            2 => self
                .reader
                .abort(exact_u32(p).ok_or(ClientError::Malformed(2))?),
            3 => {
                let sequence = exact_u32(p).ok_or(ClientError::Malformed(3))?;
                let advance = u64::from(sequence.wrapping_sub(self.peer_acknowledged as u32));
                if advance > self.sent - self.peer_acknowledged {
                    return Err(ClientError::Malformed(3));
                }
                self.peer_acknowledged += advance;
                self.peer_acknowledgement = sequence;
                if advance != 0 {
                    self.blocked_since_ms = None;
                }
            }
            4 => {
                let [a, b, rest @ ..] = p else {
                    return Err(ClientError::Malformed(4));
                };
                let event = u16::from_be_bytes([*a, *b]);
                match event {
                    6 => {
                        let value = exact_u32(rest).ok_or(ClientError::Malformed(4))?;
                        let mut reply = [0u8; 6];
                        reply[..2].copy_from_slice(&7u16.to_be_bytes());
                        reply[2..].copy_from_slice(&value.to_be_bytes());
                        self.control(4, &reply)?;
                    }
                    0 | 1 | 2 | 4 | 7 => {
                        let id = exact_u32(rest).ok_or(ClientError::Malformed(4))?;
                        if event == 1
                            && id == self.stream_id
                            && self.state == PublisherState::Publishing
                        {
                            return Err(ClientError::Disconnected);
                        }
                    }
                    3 if rest.len() != 8 => return Err(ClientError::Malformed(4)),
                    _ => {}
                }
            }
            5 => {
                self.ack_window = Some(
                    exact_u32(p)
                        .filter(|v| *v != 0)
                        .ok_or(ClientError::Malformed(5))?
                        .max(MIN_ACK_WINDOW),
                )
            }
            6 => {
                let [a, b, c, d, limit] = p else {
                    return Err(ClientError::Malformed(6));
                };
                if *limit > 2 {
                    return Err(ClientError::Malformed(6));
                }
                let bandwidth = u32::from_be_bytes([*a, *b, *c, *d]);
                if bandwidth == 0 {
                    return Err(ClientError::Malformed(6));
                }
                // Adobe RTMP 5.4.5: Soft narrows the current window; Dynamic
                // acts as Hard only after Hard. Ignored Dynamic changes no state.
                let effective = match *limit {
                    0 => Some((bandwidth, 0)),
                    1 => Some((
                        self.peer_bandwidth
                            .map_or(bandwidth, |old| old.min(bandwidth)),
                        1,
                    )),
                    2 if self.peer_limit_type == Some(0) => Some((bandwidth, 0)),
                    _ => None,
                };
                if let Some((window, kind)) = effective {
                    if self.peer_bandwidth != Some(window) {
                        self.control(5, &window.to_be_bytes())?;
                        self.peer_bandwidth = Some(window);
                    }
                    self.peer_limit_type = Some(kind);
                }
            }
            17 | 20 => {
                let body = if message.type_id == 17 {
                    p.strip_prefix(&[0]).ok_or(ClientError::Malformed(17))?
                } else {
                    p
                };
                self.command_in(message.stream_id, &amf0::decode_all(body)?)?;
            }
            _ => {}
        }
        Ok(())
    }

    fn command_in(&mut self, stream: u32, values: &[Value]) -> Result<(), ClientError> {
        let name = values
            .first()
            .and_then(Value::as_str)
            .ok_or(ClientError::UnexpectedResponse)?;
        let txn = values
            .get(1)
            .and_then(Value::as_number)
            .ok_or(ClientError::UnexpectedResponse)?;
        let status = values.get(3);
        let code = status.and_then(|s| s.get("code")).and_then(Value::as_str);
        if name == "_error"
            || (name == "onStatus"
                && status.and_then(|s| s.get("level")).and_then(Value::as_str) == Some("error"))
        {
            return Err(ClientError::Refused(
                code.unwrap_or("remote error").chars().take(256).collect(),
            ));
        }
        match (name, self.state) {
            (
                "closeStream" | "FCUnpublish" | "onFCUnpublish",
                PublisherState::Publishing | PublisherState::Finishing,
            ) if stream == self.stream_id || (stream == 0 && name != "closeStream") => {
                self.release(PublisherState::Closed);
            }
            ("_result", PublisherState::Finishing)
                if txn == 3.0 && (stream == 0 || stream == self.stream_id) =>
            {
                self.release(PublisherState::Closed);
            }
            // Some origins acknowledge a transaction-zero publish command after
            // sending Publish.Start. It cannot open the media gate by itself.
            ("_result", PublisherState::Publishing)
                if txn == 0.0 && (stream == 0 || stream == self.stream_id) => {}
            ("_result", PublisherState::Connecting) if txn == 1.0 && stream == 0 => {
                if code != Some("NetConnection.Connect.Success") {
                    return Err(ClientError::UnexpectedResponse);
                }
                self.command(
                    0,
                    &[
                        Value::String("createStream".into()),
                        Value::Number(2.0),
                        Value::Null,
                    ],
                )?;
                self.state = PublisherState::CreatingStream;
            }
            ("_result", PublisherState::CreatingStream) if txn == 2.0 && stream == 0 => {
                let id = status
                    .and_then(Value::as_number)
                    .filter(|n| {
                        n.is_finite() && *n >= 1.0 && *n <= f64::from(u32::MAX) && n.fract() == 0.0
                    })
                    .ok_or(ClientError::UnexpectedResponse)? as u32;
                self.command(
                    id,
                    &[
                        Value::String("publish".into()),
                        Value::Number(0.0),
                        Value::Null,
                        Value::String(self.config.stream_key.clone()),
                        Value::String("live".into()),
                    ],
                )?;
                self.stream_id = id;
                self.state = PublisherState::AwaitingPublish;
            }
            ("onStatus", PublisherState::AwaitingPublish) if stream == self.stream_id => {
                if code != Some("NetStream.Publish.Start") {
                    return Err(ClientError::UnexpectedResponse);
                }
                self.state = PublisherState::Publishing;
                if let Some(tracks) = self.tracks {
                    self.track_metadata(tracks)?;
                }
                self.config.stream_key = String::new();
            }
            ("onStatus", PublisherState::Publishing | PublisherState::Finishing)
                if stream == self.stream_id =>
            {
                if matches!(
                    code,
                    Some("NetStream.Unpublish.Success" | "NetStream.Publish.Stop")
                ) || (code == Some("NetStream.Publish.Notify")
                    && txn == 0.0
                    && status.is_some_and(sf1_stop))
                {
                    self.release(PublisherState::Closed);
                } else if code != Some("NetStream.Publish.Start") {
                    return Err(ClientError::UnexpectedResponse);
                }
            }
            ("_result", _) | ("onStatus", _) => return Err(ClientError::UnexpectedResponse),
            _ => {}
        }
        Ok(())
    }

    fn control(&mut self, kind: u8, data: &[u8]) -> Result<(), ClientError> {
        self.write(2, kind, 0, 0, data)
    }

    fn command(&mut self, stream: u32, values: &[Value]) -> Result<(), ClientError> {
        let mut data = Vec::new();
        for value in values {
            amf0::encode(value, &mut data);
        }
        self.write(3, 20, stream, 0, &data)
    }

    fn wire_size(&self, size: usize, timestamp: u32) -> usize {
        let chunk = if self.state == PublisherState::Handshaking {
            128
        } else {
            OUT_CHUNK as usize
        };
        let extension = if timestamp >= 0x00ff_ffff { 4 } else { 0 };
        12 + extension + size + size.saturating_sub(1) / chunk * (1 + extension)
    }

    fn write(
        &mut self,
        csid: u8,
        kind: u8,
        stream: u32,
        timestamp: u32,
        data: &[u8],
    ) -> Result<(), ClientError> {
        if data.len() > MAX_WIRE_MESSAGE {
            return Err(ClientError::MediaTooLarge);
        }
        if self
            .retained_output_bytes()
            .saturating_add(self.wire_size(data.len(), timestamp))
            > self.config.max_output_bytes
        {
            return Err(ClientError::Backpressure);
        }
        self.writer
            .write(&mut self.output, csid, kind, stream, timestamp, data);
        Ok(())
    }

    fn media(
        &mut self,
        csid: u8,
        kind: u8,
        timestamp: u32,
        prefix: &[u8],
        data: &[u8],
    ) -> Result<(), ClientError> {
        let size = data.len().saturating_add(prefix.len());
        if size > self.config.max_media_bytes || size > MAX_WIRE_MESSAGE {
            return Err(ClientError::MediaTooLarge);
        }
        if self
            .retained_output_bytes()
            .saturating_add(self.wire_size(size, timestamp))
            > self.config.max_output_bytes
        {
            return Err(ClientError::Backpressure);
        }
        self.writer.write_parts(
            &mut self.output,
            csid,
            kind,
            self.stream_id,
            timestamp,
            (prefix, data),
        );
        self.media_output_since_ms.get_or_insert(self.last_now_ms);
        Ok(())
    }
}

// Notify by itself is not a stop. Recognise Sapflow's terminal status on
// this publish only. This client neither credits media nor retains a receipt.
fn sf1_stop(status: &Value) -> bool {
    if status.properties().is_none_or(|fields| fields.len() != 3)
        || status.get("level").and_then(Value::as_str) != Some("status")
    {
        return false;
    }
    let Some((epoch, count)) = status
        .get("description")
        .and_then(Value::as_str)
        .and_then(|s| s.strip_prefix("Stopped publishing. SF1:"))
        .and_then(|s| s.split_once(':'))
    else {
        return false;
    };
    epoch.len() == 32
        && epoch
            .bytes()
            .all(|b| b.is_ascii_hexdigit() && !b.is_ascii_uppercase())
        && count.len() <= 20
        && (count == "0" || !count.starts_with('0'))
        && count.bytes().all(|b| b.is_ascii_digit())
        && count.parse::<u64>().is_ok()
}

fn exact_u32(bytes: &[u8]) -> Option<u32> {
    let [a, b, c, d] = bytes else {
        return None;
    };
    Some(u32::from_be_bytes([*a, *b, *c, *d]))
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::{Connection, Event, Form};

    fn config() -> PublisherConfig {
        PublisherConfig::new(
            "live".into(),
            "event?token=placeholder".into(),
            "rtmps://origin.invalid/live".into(),
        )
    }

    fn client() -> Publisher {
        Publisher::new(config(), 42, 0).expect("valid config")
    }

    // Independent original-handshake peer: S2 echoes C1 except receipt time.
    fn original_response(c0c1: &[u8]) -> Vec<u8> {
        assert_eq!(c0c1.len(), PACKET + 1);
        assert_eq!(c0c1[0], 3);
        let mut response = vec![0x53; 1 + 2 * PACKET];
        response[0] = 3;
        response[1..5].copy_from_slice(&123u32.to_be_bytes());
        response[5..9].fill(0);
        response[1 + PACKET..].copy_from_slice(&c0c1[1..]);
        response[1 + PACKET + 4..1 + PACKET + 8].copy_from_slice(&456u32.to_be_bytes());
        response
    }

    fn handshake(client: &mut Publisher, fragment: usize) {
        let response = original_response(&client.take_output());
        for bytes in response.chunks(fragment) {
            client.feed(bytes, 1).expect("original handshake");
        }
        assert_eq!(client.state(), PublisherState::Connecting);
        let output = client.take_output();
        assert_eq!(&output[..PACKET], &response[1..1 + PACKET]);
    }

    // Test peer writes fmt-0 headers itself. It does not use ChunkWriter.
    fn wire(kind: u8, stream: u32, body: &[u8], chunk: usize) -> Vec<u8> {
        let mut bytes = vec![if kind <= 6 { 2 } else { 3 }, 0, 0, 0];
        bytes.extend_from_slice(&(body.len() as u32).to_be_bytes()[1..]);
        bytes.push(kind);
        bytes.extend_from_slice(&stream.to_le_bytes());
        for (index, part) in body.chunks(chunk).enumerate() {
            if index != 0 {
                bytes.push(0xc0 | if kind <= 6 { 2 } else { 3 });
            }
            bytes.extend_from_slice(part);
        }
        bytes
    }

    // Independently specified AMF0 scalar/object fixture construction.
    fn string(out: &mut Vec<u8>, value: &str) {
        out.push(2);
        out.extend_from_slice(&(value.len() as u16).to_be_bytes());
        out.extend_from_slice(value.as_bytes());
    }

    fn number(out: &mut Vec<u8>, value: f64) {
        out.push(0);
        out.extend_from_slice(&value.to_be_bytes());
    }

    fn response(name: &str, txn: f64, code: Option<(&str, &str)>, id: Option<f64>) -> Vec<u8> {
        let mut body = Vec::new();
        string(&mut body, name);
        number(&mut body, txn);
        body.push(5); // null command object
        if let Some(id) = id {
            number(&mut body, id);
        } else if let Some((code, level)) = code {
            body.push(3); // object
            for (key, value) in [("level", level), ("code", code)] {
                body.extend_from_slice(&(key.len() as u16).to_be_bytes());
                body.extend_from_slice(key.as_bytes());
                string(&mut body, value);
            }
            body.extend_from_slice(&[0, 0, 9]);
        }
        body
    }

    fn publish_independently(client: &mut Publisher, fragment: usize) {
        handshake(client, fragment);
        for (body, stream, expected) in [
            (
                response(
                    "_result",
                    1.0,
                    Some(("NetConnection.Connect.Success", "status")),
                    None,
                ),
                0,
                PublisherState::CreatingStream,
            ),
            (
                response("_result", 2.0, None, Some(7.0)),
                0,
                PublisherState::AwaitingPublish,
            ),
            (
                response(
                    "onStatus",
                    0.0,
                    Some(("NetStream.Publish.Start", "status")),
                    None,
                ),
                7,
                PublisherState::Publishing,
            ),
        ] {
            for bytes in wire(20, stream, &body, 128).chunks(fragment) {
                client.feed(bytes, 2).expect("valid command response");
            }
            assert_eq!(client.state(), expected);
            client.take_output();
        }
    }

    fn ready_with_tracks(tracks: Option<TrackSet>) -> (Publisher, Connection) {
        let mut publisher = client();
        if let Some(tracks) = tracks {
            publisher.declare_tracks(tracks).expect("cold declaration");
        }
        let mut server = Connection::new(73);
        for _ in 0..12 {
            server.feed(&publisher.take_output()).expect("peer input");
            while let Some(event) = server.poll().expect("peer event") {
                if matches!(event, Event::Publish { .. }) {
                    server.accept_publish();
                }
            }
            publisher
                .feed(&server.take_output(), 1)
                .expect("accepted exchange");
            if publisher.state() == PublisherState::Publishing {
                return (publisher, server);
            }
        }
        panic!("publish did not finish");
    }

    #[test]
    fn explicit_tracks_emit_once_before_codecs_for_early_and_late_declarations() {
        for tracks in [
            TrackSet::AudioOnly,
            TrackSet::VideoOnly,
            TrackSet::AudioVideo,
        ] {
            for early in [false, true] {
                let (mut publisher, mut peer) = ready_with_tracks(early.then_some(tracks));
                publisher
                    .declare_tracks(tracks)
                    .expect("idempotent or late cold declaration");
                let metadata = publisher.take_output();
                assert!(metadata.len() <= 256 + 12);
                assert_eq!(metadata[0], 5);
                assert_eq!(metadata[7], 18);
                assert_eq!(&metadata[8..12], &1u32.to_le_bytes());
                let values =
                    amf0::decode_all(&metadata[12..]).expect("bounded single-chunk metadata");
                assert_eq!(values[0], Value::String("@setDataFrame".into()));
                assert_eq!(values[1], Value::String("onMetaData".into()));
                assert_eq!(
                    values[2].get("hasVideo"),
                    Some(&Value::Boolean(tracks.has_video()))
                );
                assert_eq!(
                    values[2].get("hasAudio"),
                    Some(&Value::Boolean(tracks.has_audio()))
                );
                assert_eq!(
                    values[2].get("videocodecid"),
                    tracks.has_video().then_some(&Value::Number(7.0))
                );
                assert_eq!(
                    values[2].get("audiocodecid"),
                    tracks.has_audio().then_some(&Value::Number(10.0))
                );
                peer.feed(&metadata).expect("metadata input");
                assert_eq!(
                    peer.poll().expect("metadata event"),
                    Some(Event::Tracks { tracks })
                );
                publisher.declare_tracks(tracks).expect("same declaration");
                assert!(publisher.take_output().is_empty(), "no duplicate metadata");
                if tracks.has_video() {
                    publisher
                        .send_avc_config(&[1])
                        .expect("declared video config");
                    publisher.send_avc(0, 0, true, &[1]).expect("declared IDR");
                } else {
                    assert_eq!(
                        publisher.send_avc_config(&[1]),
                        Err(ClientError::InvalidMedia)
                    );
                    assert_eq!(
                        publisher.send_avc(0, 0, true, &[1]),
                        Err(ClientError::InvalidMedia)
                    );
                }
                if tracks.has_audio() {
                    publisher
                        .send_aac_config(&[0x11, 0x88])
                        .expect("declared AAC config");
                    publisher
                        .send_aac(0, &[1])
                        .expect("AAC needs no video keyframe");
                } else {
                    assert_eq!(
                        publisher.send_aac_config(&[0x11, 0x88]),
                        Err(ClientError::InvalidMedia)
                    );
                    assert_eq!(publisher.send_aac(0, &[1]), Err(ClientError::InvalidMedia));
                }
                peer.feed(&publisher.take_output()).expect("media input");
                assert!(peer.poll().expect("first media").is_some());
                publisher
                    .declare_tracks(tracks)
                    .expect("same topology remains idempotent after media");
                assert!(publisher.take_output().is_empty());
                assert_eq!(
                    publisher.declare_tracks(if tracks == TrackSet::AudioOnly {
                        TrackSet::VideoOnly
                    } else {
                        TrackSet::AudioOnly
                    }),
                    Err(ClientError::InvalidConfig)
                );
                assert!(publisher.take_output().is_empty());
            }
        }
    }

    #[test]
    fn full_output_cannot_commit_or_partially_write_a_late_track_declaration() {
        let (mut publisher, _) = ready_with_tracks(None);
        publisher.config.max_output_bytes = 8192;
        publisher
            .write(2, 5, 0, 0, &vec![0; 8179])
            .expect("exact bounded queue fill");
        assert_eq!(publisher.queued_output_bytes(), 8192);
        let before = publisher.output.clone();
        let deadline = publisher.next_deadline_ms();
        assert_eq!(
            publisher.declare_tracks(TrackSet::AudioOnly),
            Err(ClientError::Backpressure)
        );
        assert_eq!(publisher.tracks, None);
        assert_eq!(publisher.output, before);
        assert_eq!(publisher.next_deadline_ms(), deadline);
        publisher.take_output();
        publisher
            .declare_tracks(TrackSet::VideoOnly)
            .expect("failed declaration left no topology");
        assert_eq!(publisher.tracks, Some(TrackSet::VideoOnly));
    }

    #[test]
    fn legacy_omission_emits_no_metadata_and_cannot_be_redeclared_after_configuration() {
        let (mut publisher, mut peer) = ready_with_tracks(None);
        assert!(publisher.take_output().is_empty());
        publisher
            .send_aac_config(&[0x11, 0x88])
            .expect("legacy AAC");
        let before = publisher.output.clone();
        assert_eq!(
            publisher.declare_tracks(TrackSet::AudioOnly),
            Err(ClientError::InvalidConfig)
        );
        assert_eq!(publisher.output, before);
        assert_eq!(
            before[7], 8,
            "first message stays the legacy AAC sequence header"
        );
        peer.feed(&publisher.take_output()).expect("legacy media");
        assert!(matches!(
            peer.poll().expect("legacy event"),
            Some(Event::Audio { .. })
        ));
        publisher.cancel();
        assert_eq!(
            publisher.declare_tracks(TrackSet::AudioOnly),
            Err(ClientError::Closed)
        );
    }

    #[test]
    fn original_handshake_and_publish_against_our_ingest_preserves_auth_gate() {
        for fragment in [1, 7, 1536, 4096] {
            let mut publisher = client();
            let mut server = Connection::new(73);
            let mut requested = false;
            for _ in 0..12 {
                for bytes in publisher.take_output().chunks(fragment) {
                    server.feed(bytes).expect("server feed");
                }
                if !requested {
                    while let Some(event) = server.poll().expect("server poll") {
                        if let Event::Publish { app, key } = event {
                            assert_eq!(app, "live");
                            assert_eq!(key, "event?token=placeholder");
                            requested = true;
                            assert_eq!(publisher.state(), PublisherState::AwaitingPublish);
                            assert_eq!(
                                publisher.send_avc_config(&[1]),
                                Err(ClientError::NotPublishing)
                            );
                            assert_eq!(publisher.queued_output_bytes(), 0);
                            assert!(server.poll().is_err(), "server still awaits authorisation");
                            server.accept_publish();
                            break;
                        }
                    }
                }
                for bytes in server.take_output().chunks(fragment) {
                    publisher.feed(bytes, 1).expect("client feed");
                }
                if publisher.state() == PublisherState::Publishing {
                    break;
                }
            }
            assert!(requested);
            assert_eq!(server.handshake_form(), Some(Form::Original));
            assert_eq!(publisher.state(), PublisherState::Publishing);
            publisher
                .send_avc_config(&[1, 100, 0, 31])
                .expect("AVC config");
            publisher
                .send_aac_config(&[0x12, 0x10])
                .expect("AAC config");
            publisher
                .send_avc(0x0100_0000, -12, true, &[0, 0, 0, 1, 0x65])
                .expect("video");
            publisher.send_aac(99, &[1, 2, 3]).expect("audio");
            publisher.finish().expect("finish");
            for bytes in publisher.take_output().chunks(fragment) {
                server.feed(bytes).expect("media feed");
            }
            let mut events = Vec::new();
            while let Some(event) = server.poll().expect("media poll") {
                events.push(event);
            }
            assert_eq!(
                events,
                vec![
                    Event::Video {
                        timestamp: 0,
                        data: vec![0x17, 0, 0, 0, 0, 1, 100, 0, 31]
                    },
                    Event::Audio {
                        timestamp: 0,
                        data: vec![0xaf, 0, 0x12, 0x10]
                    },
                    Event::Video {
                        timestamp: 0x0100_0000,
                        data: vec![0x17, 1, 0xff, 0xff, 0xf4, 0, 0, 0, 1, 0x65]
                    },
                    Event::Audio {
                        timestamp: 99,
                        data: vec![0xaf, 1, 1, 2, 3]
                    },
                    Event::Finished,
                ]
            );
        }
    }

    #[test]
    fn independent_fragmented_commands_and_controls() {
        for fragment in [1, 7, 4096] {
            let mut publisher = client();
            publish_independently(&mut publisher, fragment);
            let mut bytes = wire(5, 0, &4096u32.to_be_bytes(), 128);
            bytes.extend(wire(1, 0, &2u32.to_be_bytes(), 128));
            bytes.extend(wire(4, 0, &[0, 6, 0x12, 0x34, 0x56, 0x78], 2));
            let acknowledged = publisher.sent as u32;
            bytes.extend(wire(3, 0, &acknowledged.to_be_bytes(), 2));
            for part in bytes.chunks(fragment) {
                publisher.feed(part, 3).expect("fragmented controls");
            }
            assert_eq!(publisher.peer_acknowledgement(), acknowledged);
            assert_eq!(
                publisher.take_output(),
                wire(4, 0, &[0, 7, 0x12, 0x34, 0x56, 0x78], 4096)
            );
            // A 4096-byte unknown message makes the receive counter cross the
            // negotiated window. The test peer uses two-byte chunk fragments.
            let body = vec![0x55; 4096];
            let bytes = wire(18, 7, &body, 2);
            for part in bytes.chunks(fragment) {
                publisher.feed(part, 4).expect("acknowledged bytes");
            }
            let ack = publisher.take_output();
            let mut reader = ChunkReader::new(8192);
            assert!(matches!(
                reader.read(&ack),
                Ok(Read::Chunk {
                    message: Some(Message { type_id: 3, .. }),
                    ..
                })
            ));
        }
    }

    #[test]
    fn refuses_digest_bad_echo_and_version_without_queuing_commands() {
        for error in [
            ClientError::UnsupportedVersion(6),
            ClientError::UnsupportedDigestHandshake,
            ClientError::InvalidHandshakeEcho,
        ] {
            let mut publisher = client();
            let mut response = original_response(&publisher.take_output());
            match error {
                ClientError::UnsupportedVersion(_) => response[0] = 6,
                ClientError::UnsupportedDigestHandshake => response[5] = 1,
                _ => {
                    let last = response.len() - 1;
                    response[last] ^= 1;
                }
            }
            assert_eq!(publisher.feed(&response, 1), Err(error));
            assert_eq!(publisher.state(), PublisherState::Failed);
            assert!(publisher.take_output().is_empty());
            assert_eq!(publisher.buffered_input_bytes(), 0);
        }
    }

    #[test]
    fn refusal_and_unsolicited_status_cannot_open_media_gate() {
        let mut publisher = client();
        handshake(&mut publisher, 1);
        let denied = response(
            "_error",
            1.0,
            Some(("NetConnection.Connect.Rejected", "error")),
            None,
        );
        assert_eq!(
            publisher.feed(&wire(20, 0, &denied, 128), 2),
            Err(ClientError::Refused(
                "NetConnection.Connect.Rejected".into()
            ))
        );
        assert_eq!(publisher.send_aac_config(&[1]), Err(ClientError::Closed));

        let mut publisher = client();
        handshake(&mut publisher, 1);
        let early = response(
            "onStatus",
            0.0,
            Some(("NetStream.Publish.Start", "status")),
            None,
        );
        assert_eq!(
            publisher.feed(&wire(20, 7, &early, 128), 2),
            Err(ClientError::UnexpectedResponse)
        );
        assert_eq!(publisher.state(), PublisherState::Failed);

        let mut publisher = client();
        publish_independently(&mut publisher, 1);
        let refused = response(
            "onStatus",
            0.0,
            Some(("NetStream.Publish.BadName", "error")),
            None,
        );
        publisher.send_aac_config(&[1]).expect("queued media");
        assert!(matches!(
            publisher.feed(&wire(20, 7, &refused, 128), 3),
            Err(ClientError::Refused(_))
        ));
        assert!(publisher.take_output().is_empty());
    }

    #[test]
    fn hostile_lengths_controls_and_stream_ids_fail_closed() {
        let mut publisher = client();
        let huge = vec![0u8; publisher.config.max_input_bytes + 1];
        assert_eq!(publisher.feed(&huge, 1), Err(ClientError::InputOverBudget));
        for (kind, payload) in [
            (1, vec![0, 0, 0, 0]),
            (3, vec![0; 3]),
            (4, vec![0, 6, 0]),
            (5, vec![0; 4]),
            (6, vec![0; 5]),
            (17, vec![1]),
        ] {
            let mut publisher = client();
            handshake(&mut publisher, 1);
            assert!(publisher.feed(&wire(kind, 0, &payload, 128), 2).is_err());
            assert_eq!(publisher.state(), PublisherState::Failed);
            assert!(publisher.take_output().is_empty());
        }
        for id in [
            0.0,
            -1.0,
            1.5,
            f64::NAN,
            f64::INFINITY,
            f64::from(u32::MAX) + 1.0,
        ] {
            let mut publisher = client();
            handshake(&mut publisher, 7);
            let connected = response(
                "_result",
                1.0,
                Some(("NetConnection.Connect.Success", "status")),
                None,
            );
            publisher
                .feed(&wire(20, 0, &connected, 128), 2)
                .expect("connect result");
            let created = response("_result", 2.0, None, Some(id));
            assert_eq!(
                publisher.feed(&wire(20, 0, &created, 128), 3),
                Err(ClientError::UnexpectedResponse)
            );
        }
    }

    #[test]
    fn saturation_is_bounded_and_media_retry_is_atomic() {
        let mut config = config();
        config.max_output_bytes = 8192;
        let mut publisher = Publisher::new(config, 1, 0).expect("config");
        publish_independently(&mut publisher, 1);
        publisher.send_avc_config(&[1]).expect("config");
        publisher.take_output();
        let media = vec![0x65; 8000];
        publisher.send_avc(1, 0, true, &media).expect("first fits");
        let queued = publisher.queued_output_bytes();
        assert_eq!(
            publisher.send_avc(2, 0, true, &media),
            Err(ClientError::Backpressure)
        );
        assert_eq!(publisher.queued_output_bytes(), queued);
        assert!(queued <= 8192);
        publisher.take_output();
        publisher
            .send_avc(2, 0, true, &media)
            .expect("retry after drain");
        assert_eq!(
            publisher.send_avc(3, 0, true, &vec![0; 1 << 20]),
            Err(ClientError::MediaTooLarge)
        );
        publisher.cancel();
        assert_eq!(publisher.state(), PublisherState::Closed);
        assert_eq!(publisher.queued_output_bytes(), 0);
        assert_eq!(publisher.buffered_input_bytes(), 0);
        assert_eq!(publisher.send_avc_config(&[1]), Err(ClientError::Closed));
    }

    #[test]
    fn control_output_saturation_is_terminal_and_discards_media() {
        let mut config = config();
        config.max_output_bytes = 8192;
        let mut publisher = Publisher::new(config, 1, 0).expect("config");
        publish_independently(&mut publisher, 7);
        let ping = wire(4, 0, &[0, 6, 0, 0, 0, 1], 128);
        let bytes = ping.repeat(500);
        assert_eq!(publisher.feed(&bytes, 3), Err(ClientError::Backpressure));
        assert_eq!(publisher.state(), PublisherState::Failed);
        assert_eq!(publisher.queued_output_bytes(), 0);
    }

    #[test]
    fn disconnect_timeout_and_clock_regression_release_state() {
        let mut publisher = client();
        assert_eq!(publisher.disconnected(), Err(ClientError::Disconnected));
        assert_eq!(publisher.state(), PublisherState::Failed);
        assert_eq!(publisher.queued_output_bytes(), 0);
        let mut publisher = client();
        assert_eq!(publisher.tick(15_000), Err(ClientError::Timeout));
        assert_eq!(publisher.queued_output_bytes(), 0);
        let mut publisher = client();
        publisher.tick(10).expect("forward");
        assert_eq!(publisher.feed(&[], 9), Err(ClientError::TimeWentBackwards));
        let mut config = config();
        config.receive_idle_timeout_ms = Some(100);
        let mut publisher = Publisher::new(config, 1, 0).expect("config");
        publish_independently(&mut publisher, 1);
        assert_eq!(publisher.tick(102), Err(ClientError::Timeout));
        assert_eq!(publisher.buffered_input_bytes(), 0);
    }

    #[test]
    fn independent_command_ordering_and_optional_close_reply() {
        for (txn, stream, body) in [
            (2.0, 0, response("_result", 2.0, None, Some(7.0))),
            (
                1.0,
                7,
                response(
                    "_result",
                    1.0,
                    Some(("NetConnection.Connect.Success", "status")),
                    None,
                ),
            ),
        ] {
            let mut publisher = client();
            handshake(&mut publisher, 7);
            assert_eq!(
                publisher.feed(&wire(20, stream, &body, 128), 2),
                Err(ClientError::UnexpectedResponse),
                "transaction {txn} on stream {stream}"
            );
            assert_eq!(publisher.send_aac_config(&[1]), Err(ClientError::Closed));
        }
        let mut publisher = client();
        handshake(&mut publisher, 7);
        let connected = response(
            "_result",
            1.0,
            Some(("NetConnection.Connect.Success", "status")),
            None,
        );
        publisher
            .feed(&wire(20, 0, &connected, 128), 2)
            .expect("connect");
        let mut expected = Vec::new();
        string(&mut expected, "createStream");
        number(&mut expected, 2.0);
        expected.push(5);
        assert_eq!(publisher.take_output(), wire(20, 0, &expected, 4096));
        let created = response("_result", 2.0, None, Some(7.0));
        publisher
            .feed(&wire(20, 0, &created, 128), 3)
            .expect("created");
        expected.clear();
        string(&mut expected, "publish");
        number(&mut expected, 0.0);
        expected.push(5);
        string(&mut expected, "event?token=placeholder");
        string(&mut expected, "live");
        assert_eq!(publisher.take_output(), wire(20, 7, &expected, 4096));
        let start = response(
            "onStatus",
            0.0,
            Some(("NetStream.Publish.Start", "status")),
            None,
        );
        publisher
            .feed(&wire(20, 7, &start, 128), 4)
            .expect("publish start");
        let optional = response("_result", 0.0, None, None);
        publisher
            .feed(&wire(20, 0, &optional, 128), 4)
            .expect("optional publish result");
        publisher.finish().expect("finish");
        assert_eq!(publisher.state(), PublisherState::Finishing);
        assert_eq!(publisher.send_aac_config(&[1]), Err(ClientError::Closed));
        expected.clear();
        string(&mut expected, "closeStream");
        number(&mut expected, 3.0);
        expected.push(5);
        assert_eq!(publisher.take_output(), wire(20, 7, &expected, 4096));
        publisher
            .feed(&wire(20, 0, &response("_result", 3.0, None, None), 128), 5)
            .expect("close reply");
        assert_eq!(publisher.state(), PublisherState::Closed);
    }

    #[test]
    fn sf1_stop_closes_only_the_active_stream_without_crediting_media() {
        fn notify(stream: u32, txn: f64, level: &str, description: &str) -> Vec<u8> {
            let mut body = response(
                "onStatus",
                txn,
                Some(("NetStream.Publish.Notify", level)),
                None,
            );
            body.truncate(body.len() - 3);
            body.extend_from_slice(b"\0\x0bdescription");
            string(&mut body, description);
            body.extend_from_slice(&[0, 0, 9]);
            wire(20, stream, &body, 128)
        }
        let prefix = "Stopped publishing. SF1:0123456789abcdef0123456789abcdef:";
        for finishing in [false, true] {
            let mut publisher = client();
            publish_independently(&mut publisher, 7);
            publisher
                .send_aac_config(&[0x11, 0x90])
                .expect("queued config");
            if finishing {
                publisher.finish().expect("local close");
            }
            let count = if finishing { 0 } else { u64::MAX };
            let bytes = notify(7, 0., "status", &format!("{prefix}{count}"));
            for byte in bytes.chunks(1) {
                publisher.feed(byte, 3).expect("fragmented stop");
            }
            assert_eq!(publisher.state(), PublisherState::Closed);
            assert_eq!(publisher.queued_output_bytes(), 0);
            assert_eq!(publisher.buffered_input_bytes(), 0);
            assert_eq!(publisher.peer_acknowledged_bytes(), 0);
            assert_eq!(publisher.next_deadline_ms(), None);
        }
        let valid = format!("{prefix}1");
        for bytes in [
            notify(0, 0., "status", &valid),
            notify(8, 0., "status", &valid),
            notify(7, 3., "status", &valid),
            notify(7, 0., "warning", &valid),
            notify(7, 0., "status", "Publisher is still sending"),
            notify(7, 0., "status", "Stopped publishing. SF1:0000:1"),
            notify(7, 0., "status", &valid.replace('a', "A")),
            notify(7, 0., "status", prefix),
            notify(7, 0., "status", &format!("{prefix}+1")),
            notify(7, 0., "status", &format!("{prefix}01")),
            notify(7, 0., "status", &format!("{prefix}18446744073709551616")),
        ] {
            let mut publisher = client();
            publish_independently(&mut publisher, 7);
            assert_eq!(
                publisher.feed(&bytes, 3),
                Err(ClientError::UnexpectedResponse)
            );
            assert_eq!(publisher.state(), PublisherState::Failed);
        }
    }

    #[test]
    fn remote_unpublish_discards_queued_media_and_cannot_be_reopened() {
        for (name, stream) in [("FCUnpublish", 0), ("onFCUnpublish", 0), ("closeStream", 7)] {
            let mut publisher = client();
            publish_independently(&mut publisher, 7);
            publisher.send_avc_config(&[1]).expect("queued config");
            publisher
                .send_avc(1, 0, true, &[0, 0, 0, 1, 0x65])
                .expect("queued media");
            let stop = response(name, 0.0, None, None);
            let mut bytes = wire(20, stream, &stop, 128);
            // A status coalesced behind the stop must not revive the session.
            bytes.extend(wire(
                20,
                7,
                &response(
                    "onStatus",
                    0.0,
                    Some(("NetStream.Publish.Start", "status")),
                    None,
                ),
                128,
            ));
            publisher.feed(&bytes, 3).expect("remote stop");
            assert_eq!(publisher.state(), PublisherState::Closed);
            assert!(publisher.take_output().is_empty());
            assert_eq!(publisher.buffered_input_bytes(), 0);
            assert_eq!(publisher.feed(&[], 4), Err(ClientError::Closed));
        }
    }

    fn media_wire(csid: u8, kind: u8, timestamp: u32, body: &[u8]) -> Vec<u8> {
        let mut bytes = vec![csid];
        bytes.extend_from_slice(&timestamp.min(0x00ff_ffff).to_be_bytes()[1..]);
        bytes.extend_from_slice(&(body.len() as u32).to_be_bytes()[1..]);
        bytes.push(kind);
        bytes.extend_from_slice(&7u32.to_le_bytes());
        if timestamp >= 0x00ff_ffff {
            bytes.extend_from_slice(&timestamp.to_be_bytes());
        }
        bytes.extend_from_slice(body);
        bytes
    }

    #[test]
    fn oldest_wire_media_deadline_is_not_renewed_by_ack_trickle() {
        let mut publisher = client();
        assert_eq!(publisher.next_deadline_ms(), Some(15_000));
        publish_independently(&mut publisher, 7);
        assert_eq!(publisher.next_deadline_ms(), None);
        publisher
            .tick(20_000)
            .expect("silent published origin is allowed");
        let base = publisher.sent as u32;
        publisher
            .feed(&wire(3, 0, &base.to_be_bytes(), 128), 20_000)
            .expect("ACK");
        publisher
            .feed(&wire(6, 0, &[0, 0, 0, 1, 0], 128), 20_000)
            .expect("tiny window");
        publisher
            .send_aac_config(&[0x11, 0x88])
            .expect("media config");
        assert_eq!(publisher.next_deadline_ms(), Some(21_000));
        let mut sequence = base;
        for now in [20_100, 20_400, 20_900] {
            assert_eq!(publisher.take_output().len(), 1);
            sequence = sequence.wrapping_add(1);
            publisher
                .feed(&wire(3, 0, &sequence.to_be_bytes(), 128), now)
                .expect("trickle");
            assert_eq!(publisher.next_deadline_ms(), Some(21_000));
        }
        publisher.tick(20_999).expect("before residence deadline");
        assert_eq!(publisher.tick(21_000), Err(ClientError::Timeout));
        assert_eq!(publisher.queued_output_bytes(), 0);
        assert_eq!(publisher.next_deadline_ms(), None);
    }

    #[test]
    fn draining_media_cancels_its_timer_and_finish_uses_no_old_startup_deadline() {
        let mut publisher = client();
        publish_independently(&mut publisher, 7);
        publisher.tick(20_000).expect("silent publication");
        publisher.send_aac_config(&[0x11, 0x88]).expect("config");
        assert_eq!(publisher.next_deadline_ms(), Some(21_000));
        assert!(!publisher.take_output().is_empty());
        assert_eq!(publisher.next_deadline_ms(), None);
        publisher.finish().expect("finish");
        publisher.take_output();
        publisher
            .tick(60_000)
            .expect("caller owns final close deadline");
        assert_eq!(publisher.state(), PublisherState::Finishing);
        assert_eq!(publisher.next_deadline_ms(), None);
    }

    #[test]
    fn own_origin_acknowledges_multiple_full_windows_without_stalling() {
        let mut publisher = client();
        let mut server = Connection::new(73);
        let mut accepted = false;
        for _ in 0..12 {
            server.feed(&publisher.take_output()).expect("setup feed");
            while let Some(event) = server.poll().expect("setup poll") {
                if matches!(event, Event::Publish { .. }) {
                    server.accept_publish();
                    accepted = true;
                    break;
                }
            }
            publisher
                .feed(&server.take_output(), 1)
                .expect("setup reply");
            if publisher.state() == PublisherState::Publishing {
                break;
            }
        }
        assert!(accepted);
        assert_eq!(publisher.state(), PublisherState::Publishing);
        publisher.send_aac_config(&[0x11, 0x88]).expect("config");
        let payload = vec![0x55; 64 * 1024];
        let mut audio_events = 0;
        for sequence in 0..100 {
            publisher.send_aac(sequence * 22, &payload).expect("media");
            while publisher.queued_output_bytes() != 0 {
                let bytes = publisher.take_output();
                assert!(!bytes.is_empty(), "origin must ACK by the exhausted window");
                assert!(publisher.outstanding_output_bytes() <= 2_500_000);
                for read in bytes.chunks(16 * 1024) {
                    server.feed(read).expect("bounded read");
                    while let Some(event) = server.poll().expect("media poll") {
                        if matches!(event, Event::Audio { .. }) {
                            audio_events += 1;
                        }
                    }
                    publisher
                        .feed(&server.take_output(), 3)
                        .expect("origin ACK");
                }
            }
        }
        assert_eq!(audio_events, 101);
        assert!(publisher.peer_acknowledged >= 5_000_000);
    }

    #[test]
    fn tiny_peer_windows_fragment_wire_without_reordering_or_exempt_controls() {
        for window in [1u32, 7, 16, 4096] {
            let mut publisher = client();
            publish_independently(&mut publisher, 3);
            let base = publisher.sent;
            publisher
                .feed(&wire(3, 0, &(base as u32).to_be_bytes(), 128), 3)
                .expect("ack commands");
            let mut bandwidth = window.to_be_bytes().to_vec();
            bandwidth.push(0);
            publisher
                .feed(&wire(6, 0, &bandwidth, 128), 3)
                .expect("hard window");
            publisher
                .send_aac_config(&[0x11, 0x88])
                .expect("AAC config");
            publisher.send_aac(10, &[0x55; 80]).expect("AAC media");
            publisher
                .feed(&wire(4, 0, &[0, 6, 1, 2, 3, 4], 128), 3)
                .expect("ping");
            let mut expected = wire(5, 0, &window.to_be_bytes(), 4096);
            expected.extend(media_wire(4, 8, 0, &[0xaf, 0, 0x11, 0x88]));
            let mut payload = vec![0xaf, 1];
            payload.extend_from_slice(&[0x55; 80]);
            expected.extend(media_wire(4, 8, 10, &payload));
            expected.extend(wire(4, 0, &[0, 7, 1, 2, 3, 4], 4096));
            let mut got = Vec::new();
            while publisher.queued_output_bytes() != 0 {
                let part = publisher.take_output();
                assert!(!part.is_empty());
                assert!(part.len() <= window as usize);
                got.extend(part);
                assert!(publisher.outstanding_output_bytes() <= u64::from(window));
                if publisher.queued_output_bytes() != 0 {
                    assert!(
                        publisher.take_output().is_empty(),
                        "controls have no bypass"
                    );
                }
                let ack = (base + got.len() as u64) as u32;
                publisher
                    .feed(&wire(3, 0, &ack.to_be_bytes(), 128), 3)
                    .expect("independent ACK");
            }
            assert_eq!(got, expected);
            assert_eq!(publisher.outstanding_output_bytes(), 0);
            assert_eq!(publisher.retained_output_bytes(), 0);
        }
    }

    #[test]
    fn peer_window_limit_types_follow_hard_soft_dynamic_order() {
        let mut publisher = client();
        publish_independently(&mut publisher, 7);
        for (window, kind, expected, effective_kind) in [
            (99u32, 2u8, None, None),
            (4096, 0, Some(4096), Some(0)),
            (8192, 1, Some(4096), Some(1)),
            (2048, 1, Some(2048), Some(1)),
            (1024, 2, Some(2048), Some(1)),
            (512, 0, Some(512), Some(0)),
            (1024, 2, Some(1024), Some(0)),
            (2048, 2, Some(2048), Some(0)),
        ] {
            let mut payload = window.to_be_bytes().to_vec();
            payload.push(kind);
            publisher
                .feed(&wire(6, 0, &payload, 128), 3)
                .expect("bandwidth");
            assert_eq!(publisher.peer_bandwidth, expected);
            assert_eq!(publisher.peer_limit_type, effective_kind);
        }
    }

    #[test]
    fn absolute_watermark_positions_exclude_handshake_and_survive_partial_window_and_wrap() {
        let mut publisher = client();
        assert_eq!(publisher.output_end_position(), Some(0));
        assert_eq!(publisher.take_output().len(), 1537);
        assert_eq!(publisher.output_end_position(), Some(0));
        // Use a separately completed handshake fixture, then put the accounting
        // coordinate just before its specified 32-bit ACK rollover.
        let mut publisher = client();
        publish_independently(&mut publisher, 7);
        publisher.sent = (1u64 << 32) - 8;
        publisher.peer_acknowledged = publisher.sent;
        publisher.peer_bandwidth = Some(1);
        publisher
            .send_aac_config(&[0x11, 0x90])
            .expect("configuration");
        publisher.send_aac(0, &[1, 2, 3]).expect("media");
        let target = publisher.output_end_position().expect("bounded output end");
        assert!(target > 1u64 << 32);
        while publisher.queued_output_bytes() != 0 {
            assert_eq!(publisher.take_output().len(), 1);
            assert_eq!(publisher.output_end_position(), Some(target));
            let transferred = publisher.sent;
            publisher
                .feed(&wire(3, 0, &(transferred as u32).to_be_bytes(), 128), 3)
                .expect("valid independent ACK");
            assert_eq!(publisher.peer_acknowledged_bytes(), transferred);
            assert_eq!(publisher.output_end_position(), Some(target));
        }
        assert_eq!(publisher.peer_acknowledged_bytes(), target);
    }

    #[test]
    fn peer_acknowledgements_wrap_and_reject_future_or_stale_sequences() {
        for invalid in [7u32, 17] {
            let mut publisher = client();
            publish_independently(&mut publisher, 1);
            publisher.sent = (1u64 << 32) + 16;
            publisher.peer_acknowledged = (1u64 << 32) - 8;
            publisher
                .feed(&wire(3, 0, &8u32.to_be_bytes(), 128), 3)
                .expect("wrapped ACK");
            assert_eq!(publisher.peer_acknowledged, (1u64 << 32) + 8);
            assert_eq!(publisher.outstanding_output_bytes(), 8);
            publisher
                .feed(&wire(3, 0, &8u32.to_be_bytes(), 128), 3)
                .expect("duplicate ACK");
            publisher
                .send_aac_config(&[0x11, 0x88])
                .expect("queued media");
            assert_eq!(
                publisher.feed(&wire(3, 0, &invalid.to_be_bytes(), 128), 3),
                Err(ClientError::Malformed(3))
            );
            assert_eq!(publisher.state(), PublisherState::Failed);
            assert_eq!(publisher.queued_output_bytes(), 0);
        }
    }

    #[test]
    fn stalled_peer_window_preserves_budget_and_times_out_without_ack_bypass() {
        let mut config = config();
        config.max_output_bytes = 8192;
        let mut publisher = Publisher::new(config, 42, 0).expect("publisher");
        publish_independently(&mut publisher, 7);
        let base = publisher.sent as u32;
        publisher
            .feed(&wire(3, 0, &base.to_be_bytes(), 128), 3)
            .expect("command ACK");
        publisher
            .feed(&wire(6, 0, &[0, 0, 0, 1, 0], 128), 3)
            .expect("one byte window");
        publisher.send_aac_config(&[0x11, 0x88]).expect("config");
        publisher.send_aac(0, &[0x55; 8000]).expect("bounded media");
        assert_eq!(publisher.take_output().len(), 1);
        let retained = publisher.retained_output_bytes();
        let queued = publisher.queued_output_bytes();
        assert_eq!(retained, queued + 1);
        assert!(retained <= 8192);
        assert_eq!(
            publisher.send_aac(1, &[0; 256]),
            Err(ClientError::Backpressure)
        );
        assert_eq!(publisher.retained_output_bytes(), retained);
        assert!(publisher.take_output().is_empty());
        publisher
            .feed(&wire(3, 0, &base.to_be_bytes(), 128), 4)
            .expect("duplicate cannot renew deadline");
        assert_eq!(publisher.tick(15_003), Err(ClientError::Timeout));
        assert_eq!(publisher.queued_output_bytes(), 0);
        assert_eq!(publisher.retained_output_bytes(), 0);
    }

    #[test]
    fn timestamp_rollover_configuration_resend_and_buffer_reuse() {
        let mut publisher = client();
        publish_independently(&mut publisher, 7);
        assert_eq!(
            publisher.send_avc(0, 0, true, &[1]),
            Err(ClientError::InvalidMedia)
        );
        assert_eq!(publisher.send_aac(0, &[1]), Err(ClientError::InvalidMedia));
        publisher
            .send_avc_config_at(0xffff_ffe0, &[1, 2])
            .expect("config");
        publisher
            .send_aac_config_at(0xffff_ffe0, &[0x12, 0x10])
            .expect("config");
        publisher
            .send_avc(0xffff_fff0, 2, true, &[3, 4])
            .expect("pre-rollover");
        publisher
            .send_avc_config_at(10, &[5, 6])
            .expect("changed config");
        publisher
            .send_avc(20, -2, false, &[7, 8])
            .expect("post-rollover");
        let mut expected = media_wire(6, 9, 0xffff_ffe0, &[0x17, 0, 0, 0, 0, 1, 2]);
        expected.extend(media_wire(4, 8, 0xffff_ffe0, &[0xaf, 0, 0x12, 0x10]));
        expected.extend(media_wire(6, 9, 0xffff_fff0, &[0x17, 1, 0, 0, 2, 3, 4]));
        expected.extend(media_wire(6, 9, 10, &[0x17, 0, 0, 0, 0, 5, 6]));
        expected.extend(media_wire(6, 9, 20, &[0x27, 1, 0xff, 0xff, 0xfe, 7, 8]));
        let output = publisher.take_output();
        assert_eq!(output, expected);
        let capacity = output.capacity();
        assert!(publisher.recycle_output(output));
        assert_eq!(publisher.output.capacity(), capacity);
        publisher.send_avc(21, 0, false, &[1, 2]).expect("reuse");
        assert_eq!(publisher.output.capacity(), capacity);
        publisher.cancel();
        assert_eq!(publisher.output.capacity(), 0);
        assert!(!publisher.recycle_output(Vec::with_capacity(16)));
    }

    #[test]
    fn enhanced_rtmp_client_round_trips_hevc_av1_and_opus_tags() {
        let mut wire_pub = client();
        publish_independently(&mut wire_pub, 7);
        wire_pub
            .send_ex_video_config_at(*b"hvc1", 0, &[1, 2, 3])
            .expect("hvc1 config");
        wire_pub
            .send_ex_video(*b"hvc1", 10, 5, true, &[4, 5])
            .expect("hvc1 frame with cts");
        wire_pub
            .send_ex_audio_config_at(*b"Opus", 0, b"OpusHead\x01\x02")
            .expect("opus config");
        wire_pub
            .send_ex_audio(*b"Opus", 20, &[0x7c, 1, 2])
            .expect("opus frame");
        let mut expected = media_wire(6, 9, 0, &[0x90, b'h', b'v', b'c', b'1', 1, 2, 3]);
        expected.extend(media_wire(
            6,
            9,
            10,
            &[0x91, b'h', b'v', b'c', b'1', 0, 0, 5, 4, 5],
        ));
        expected.extend(media_wire(4, 8, 0, b"\x90OpusOpusHead\x01\x02"));
        expected.extend(media_wire(4, 8, 20, b"\x91Opus\x7c\x01\x02"));
        assert_eq!(wire_pub.take_output(), expected);

        let (mut publisher, mut peer) = ready_with_tracks(None);
        publisher
            .send_ex_video_config_at(*b"hvc1", 0, &[1, 2, 3])
            .expect("hvc1 config");
        publisher
            .send_ex_video(*b"hvc1", 10, 5, true, &[4, 5])
            .expect("hvc1 frame with cts");
        publisher
            .send_ex_video_config_at(*b"av01", 15, &[0x81, 0x04])
            .expect("av01 config");
        publisher
            .send_ex_video(*b"av01", 25, 0, true, &[0x32, 0x02, 0x10, 0x00])
            .expect("av01 frame without cts");
        publisher
            .send_ex_audio_config_at(*b"Opus", 0, b"OpusHead\x01\x02")
            .expect("opus config");
        publisher
            .send_ex_audio(*b"Opus", 20, &[0x7c, 1, 2])
            .expect("opus frame");
        let wire = publisher.take_output();
        peer.feed(&wire).expect("session parses ex rtmp");
        assert!(matches!(
            peer.poll().expect("hvc1 seq"),
            Some(Event::Video { .. })
        ));
        assert!(matches!(
            peer.poll().expect("hvc1 frame"),
            Some(Event::Video { .. })
        ));
        assert!(matches!(
            peer.poll().expect("av01 seq"),
            Some(Event::Video { .. })
        ));
        assert!(matches!(
            peer.poll().expect("av01 frame"),
            Some(Event::Video { .. })
        ));
        assert!(matches!(
            peer.poll().expect("a seq"),
            Some(Event::Audio { .. })
        ));
        assert!(matches!(
            peer.poll().expect("a frame"),
            Some(Event::Audio { .. })
        ));
    }

    #[test]
    #[ignore = "bounded manual microbenchmark; run in release with --ignored --nocapture"]
    fn publisher_media_microbenchmark() {
        use std::{hint::black_box, time::Instant};

        const ITERATIONS: u32 = 10_000;

        #[derive(Clone, Copy)]
        enum Kind {
            Aac,
            Avc { keyframe: bool },
        }
        #[derive(Clone, Copy)]
        struct Workload {
            name: &'static str,
            kind: Kind,
            payload_bytes: usize,
        }
        struct Measurement {
            elapsed_ns: u128,
            output_bytes: u64,
            checksum: u64,
        }

        fn stream_header(output: &mut impl std::io::Write, name: &str, iterations: u32) {
            output.write_all(b"WORK").expect("workload tag");
            output
                .write_all(
                    &u32::try_from(name.len())
                        .expect("bounded name")
                        .to_be_bytes(),
                )
                .expect("name length");
            output.write_all(name.as_bytes()).expect("name");
            output
                .write_all(&iterations.to_be_bytes())
                .expect("sample count");
        }

        fn stream_record(
            output: &mut impl std::io::Write,
            sequence: u32,
            chunk: u32,
            bytes: &[u8],
        ) {
            output.write_all(&sequence.to_be_bytes()).expect("sequence");
            output.write_all(&chunk.to_be_bytes()).expect("chunk index");
            output
                .write_all(
                    &u32::try_from(bytes.len())
                        .expect("bounded chunk")
                        .to_be_bytes(),
                )
                .expect("chunk length");
            output.write_all(bytes).expect("complete output chunk");
        }

        fn stream_footer(output: &mut impl std::io::Write, bytes: u64, chunks: u64) {
            output.write_all(b"DONE").expect("workload end");
            output.write_all(&bytes.to_be_bytes()).expect("byte count");
            output
                .write_all(&chunks.to_be_bytes())
                .expect("chunk count");
        }

        fn verify_stream(workload: Workload, output: &mut impl std::io::Write) {
            let mut publisher = client();
            publish_independently(&mut publisher, 7);
            publisher.send_avc_config(&[1, 2]).expect("AVC config");
            publisher
                .send_aac_config(&[0x12, 0x10])
                .expect("AAC config");
            let setup = publisher.take_output();
            assert!(publisher.recycle_output(setup));
            let payload: Vec<u8> = (0..workload.payload_bytes)
                .map(|i| (i as u8).wrapping_mul(31).wrapping_add(7))
                .collect();
            stream_header(output, workload.name, ITERATIONS);
            let mut output_bytes = 0u64;
            for sequence in 0..ITERATIONS {
                match workload.kind {
                    Kind::Aac => publisher.send_aac(sequence, &payload).expect("AAC media"),
                    Kind::Avc { keyframe } => publisher
                        .send_avc(sequence, 0, keyframe, &payload)
                        .expect("AVC media"),
                }
                let wire = publisher.take_output();
                let prefix = match workload.kind {
                    Kind::Aac => 2,
                    Kind::Avc { .. } => 5,
                };
                assert_eq!(
                    wire.len(),
                    publisher.wire_size(payload.len() + prefix, sequence)
                );
                assert!(!wire.is_empty());
                stream_record(output, sequence, 0, &wire);
                stream_record(output, sequence, 1, &[]);
                output_bytes += wire.len() as u64;
                assert!(publisher.recycle_output(wire));
            }
            stream_footer(output, output_bytes, u64::from(ITERATIONS));
            println!(
                "{{\"kind\":\"verification_workload\",\"component\":\"rtmp\",\"workload\":\"{}\",\"samples\":{},\"output_bytes\":{},\"chunks\":{}}}",
                workload.name, ITERATIONS, output_bytes, ITERATIONS,
            );
        }

        fn checksum(bytes: &[u8]) -> u64 {
            bytes.iter().fold(0xcbf29ce484222325, |hash, byte| {
                (hash ^ u64::from(*byte)).wrapping_mul(0x100000001b3)
            })
        }

        fn measure(workload: Workload, iterations: u32) -> Measurement {
            let mut publisher = client();
            publish_independently(&mut publisher, 7);
            publisher.send_avc_config(&[1, 2]).expect("AVC config");
            publisher
                .send_aac_config(&[0x12, 0x10])
                .expect("AAC config");
            let setup = publisher.take_output();
            assert!(publisher.recycle_output(setup));
            let payload: Vec<u8> = (0..workload.payload_bytes)
                .map(|i| (i as u8).wrapping_mul(31).wrapping_add(7))
                .collect();
            let message_size = payload.len()
                + match workload.kind {
                    Kind::Aac => 2,
                    Kind::Avc { .. } => 5,
                };
            let expected_wire = publisher.wire_size(message_size, iterations - 1);
            let started = Instant::now();
            let mut output_bytes = 0u64;
            let mut last = Vec::new();
            for sequence in 0..iterations {
                match workload.kind {
                    Kind::Aac => publisher
                        .send_aac(black_box(sequence), black_box(&payload))
                        .expect("AAC media"),
                    Kind::Avc { keyframe } => publisher
                        .send_avc(black_box(sequence), 0, keyframe, black_box(&payload))
                        .expect("AVC media"),
                }
                let output = publisher.take_output();
                output_bytes += black_box(output.len()) as u64;
                if sequence + 1 == iterations {
                    last = output;
                } else {
                    assert!(publisher.recycle_output(output));
                }
            }
            let elapsed_ns = started.elapsed().as_nanos();
            assert_eq!(last.len(), expected_wire, "complete final wire message");
            assert_eq!(
                output_bytes,
                expected_wire as u64 * u64::from(iterations),
                "all wire messages"
            );
            let checksum = checksum(&last);
            assert!(publisher.recycle_output(last));
            Measurement {
                elapsed_ns,
                output_bytes,
                checksum,
            }
        }

        let workloads = [
            Workload {
                name: "aac-32",
                kind: Kind::Aac,
                payload_bytes: 32,
            },
            Workload {
                name: "avc-8500",
                kind: Kind::Avc { keyframe: false },
                payload_bytes: 8_500,
            },
            Workload {
                name: "avc-idr-524288",
                kind: Kind::Avc { keyframe: true },
                payload_bytes: 512 * 1024,
            },
        ];

        if let Some(mode) = std::env::var_os("SAPFLOW_BENCH_VERIFY_STREAM") {
            assert_eq!(mode, "1", "verification mode must be exactly 1");
            use std::io::Write;
            let stderr = std::io::stderr();
            let mut output = std::io::BufWriter::with_capacity(65536, stderr.lock());
            output.write_all(b"SFPERF1R").expect("stream magic");
            for workload in workloads {
                verify_stream(workload, &mut output);
            }
            output.write_all(b"END!").expect("stream end");
            output.flush().expect("complete verification stream");
            println!(
                "{{\"kind\":\"verification_complete\",\"component\":\"rtmp\",\"workloads\":3,\"samples_per_workload\":10000,\"architecture\":\"{}\",\"debug_assertions\":{}}}",
                std::env::consts::ARCH,
                cfg!(debug_assertions)
            );
            return;
        }

        println!(
            "{{\"kind\":\"method\",\"synthetic_payloads\":true,\"architecture\":\"{}\",\"debug_assertions\":{},\"iterations\":{},\"timing\":\"sum of fresh-instance inner batches; send, take and recycle; excludes setup, payload generation, warm-up and checksum\"}}",
            std::env::consts::ARCH,
            cfg!(debug_assertions),
            ITERATIONS,
        );
        for workload in workloads {
            black_box(measure(workload, 16));
            let batches: u32 = match workload.kind {
                Kind::Aac => 2048,
                Kind::Avc { keyframe: false } => 256,
                Kind::Avc { keyframe: true } => 4,
            };
            let mut batch_elapsed_ns = Vec::with_capacity(batches as usize);
            let mut summed_elapsed_ns = 0u128;
            let mut total_output_bytes = 0u64;
            let mut per_batch = None;
            for _ in 0..batches {
                let measured = measure(workload, ITERATIONS);
                let signature = (measured.output_bytes, measured.checksum);
                if let Some(expected) = per_batch {
                    assert_eq!(signature, expected, "repeat fresh deterministic batch");
                }
                per_batch = Some(signature);
                batch_elapsed_ns.push(measured.elapsed_ns);
                summed_elapsed_ns += measured.elapsed_ns;
                total_output_bytes += measured.output_bytes;
            }
            let (output_bytes_per_batch, last_checksum) = per_batch.expect("positive batches");
            let operations = u64::from(ITERATIONS) * u64::from(batches);
            println!(
                "{{\"workload\":\"{}\",\"iterations_per_batch\":{},\"batches\":{},\"operations\":{},\"elapsed_ns\":{},\"ns_per_message\":{:.3},\"output_bytes\":{},\"output_bytes_per_batch\":{},\"last_fnv1a64\":\"{:016x}\",\"batch_elapsed_ns\":{:?}}}",
                workload.name,
                ITERATIONS,
                batches,
                operations,
                summed_elapsed_ns,
                summed_elapsed_ns as f64 / operations as f64,
                total_output_bytes,
                output_bytes_per_batch,
                last_checksum,
                batch_elapsed_ns,
            );
        }
    }
}
