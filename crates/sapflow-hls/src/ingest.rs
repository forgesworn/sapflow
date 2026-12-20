//! MPEG-TS in, muxer out.
//!
//! TS and PES parsing come from `mpeg2ts`. Its reader pulls from a
//! `std::io::Read` and treats some stream errors as fatal, so it is fed one
//! 188-byte packet at a time from a buffer we own: a bad packet is dropped
//! and the next one parsed, and running out of input is reported as an error
//! that leaves the reader's state intact for the next push.

use std::collections::{HashMap, VecDeque};
use std::io::{self, Read};
use std::sync::atomic::{AtomicU64, Ordering};
use std::sync::{Arc, Mutex};
use std::time::SystemTime;

use bytes::Bytes;
use mpeg2ts::es::StreamType;
use mpeg2ts::pes::{PesHeader, PesPacket, PesPacketReader, ReadPesPacket};
use mpeg2ts::ts::{Pid, ReadTsPacket, TsPacket, TsPacketReader, TsPayload};

use crate::codec::{self, AAC_FRAME_SAMPLES, AacConfig, AudioConfig, H264Config, OpusConfig};
use crate::muxer::{ConcertFallback, MuxError, Muxer, MuxerConfig, Update};

use crate::TrackSet;
use crate::time::{Unwrapper, signed_delta};

const TS_SIZE: usize = 188;
const SYNC: u8 = 0x47;
/// Cap on unconsumed input (a few seconds at stage bitrates).
const MAX_BUFFER: usize = 8 * 1024 * 1024;
// Limits on assembled payload lengths and bounded PES reservation requests,
// not Vec capacity, allocator overhead, retained HLS data or whole-process RSS.
const MAX_PES_BYTES: usize = 8 * 1024 * 1024;
const MAX_PENDING_PES_BYTES: usize = 16 * 1024 * 1024;
// Separate from the optional video/parameter queue and TS/PES allocations.
const STARTUP_AUDIO_BYTES: usize = 64 * 1024;
const STARTUP_AUDIO_FRAMES: usize = 64;
const STARTUP_AUDIO_TICKS: i64 = 90_000;
const CONCERT_LOOKAHEAD: i64 = 160 * 90;
const CONCERT_STEADY_TICKS: i64 = 10 * 90_000;
const CONCERT_REPEAT_TICKS: i64 = 120 * 90_000;

#[cfg(test)]
#[path = "pes_limits_tests.rs"]
mod pes_limits_tests;

#[cfg(test)]
#[path = "startup_ts_tests.rs"]
mod startup_ts_tests;

#[cfg(test)]
#[path = "transport_gap_tests.rs"]
mod transport_gap_tests;

#[cfg(test)]
#[path = "sps_change_tests.rs"]
mod sps_change_tests;

#[cfg(test)]
#[path = "interrupt_flush_tests.rs"]
mod interrupt_flush_tests;

#[derive(Clone, Copy)]
struct StartupLimits {
    aus: usize,
    bytes: usize,
    ticks: i64,
}
impl Default for StartupLimits {
    fn default() -> Self {
        Self {
            aus: 64,
            bytes: 1024 * 1024,
            ticks: 90_000,
        }
    }
}
struct StartupVideo {
    dts: i64,
    pts: i64,
    au: codec::AccessUnit,
    now: SystemTime,
}

fn startup_au_bytes(au: &codec::AccessUnit) -> usize {
    au.data
        .capacity()
        .saturating_add(au.sps.as_ref().map_or(0, Vec::capacity))
        .saturating_add(au.pps.as_ref().map_or(0, Vec::capacity))
}

/// Why an ingest cannot carry on with the publisher's media.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum IngestError {
    /// The shared encoded fragment-backing budget is exhausted.
    FragmentLimit,
    /// The program carries a video codec other than H.264.
    UnsupportedVideo,
    /// The held presentation expired before new media recovered it.
    PresentationExpired,
    /// A segment or unsealed media retention exceeded a resource limit.
    SegmentTooLarge,
    /// No supported non-empty track topology can be initialized.
    InvalidTracks,
    /// Media contradicts this connection's explicit immutable declaration.
    TrackConflict,
    /// The audio configuration is unsupported or changes within the
    /// connection (including a change of codec), or an Opus packet is
    /// malformed (RFC 6716 section 3.4).
    InvalidAudio,
    /// An audio timestamp cannot be represented on the supported timeline.
    InvalidTimestamp,
    /// This connection has explicitly finished; resume with a new ingest.
    InputFinished,
    /// Unread transport input or pending PES exceeds policy.
    /// No more input is accepted; `finish` still seals the accepted prefix.
    InputLimitExceeded,
}

impl std::fmt::Display for IngestError {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        match self {
            Self::FragmentLimit => f.write_str("shared encoded fragment budget exhausted"),
            Self::PresentationExpired => f.write_str("presentation reconnect deadline expired"),
            Self::UnsupportedVideo => f.write_str("video is not H.264"),
            Self::SegmentTooLarge => f.write_str("segment or unsealed media exceeds media limit"),
            Self::InvalidTracks => f.write_str("invalid track set"),
            Self::TrackConflict => f.write_str("track set changed within a connection"),
            Self::InvalidAudio => f.write_str("unsupported or changed AAC configuration"),
            Self::InvalidTimestamp => f.write_str("audio timestamp outside supported range"),
            Self::InputFinished => f.write_str("transport input already finished"),
            Self::InputLimitExceeded => f.write_str("TS input or PES retention limit exceeded"),
        }
    }
}

impl std::error::Error for IngestError {}

impl From<MuxError> for IngestError {
    fn from(value: MuxError) -> Self {
        match value {
            MuxError::FragmentLimit => Self::FragmentLimit,
            MuxError::SegmentTooLarge => Self::SegmentTooLarge,
            MuxError::InvalidTracks => Self::InvalidTracks,
            MuxError::InvalidAudio => Self::InvalidAudio,
            MuxError::Timestamp => Self::InvalidTimestamp,
        }
    }
}

#[derive(Debug, Default, Clone, Copy)]
struct Program {
    seen: bool,
    h264: bool,
    other_video: bool,
    aac: bool,
}

/// The one transport packet [`Feed`] has handed to the maintained reader.
struct Slot {
    /// Counts the packets posted, so the reader knows when its copy is stale
    /// without taking the lock.
    posted: AtomicU64,
    packet: Mutex<[u8; TS_SIZE]>,
}

/// The posting side of a [`Slot`].
#[derive(Clone)]
struct SlotWriter(Arc<Slot>);

impl SlotWriter {
    /// Replaces whatever the reader had, read or not, with `packet`.
    fn post(&self, packet: &[u8; TS_SIZE]) -> Option<()> {
        let mut held = self.0.packet.lock().ok()?;
        *held = *packet;
        self.0.posted.fetch_add(1, Ordering::Release);
        Some(())
    }
}

/// The reading side of a [`Slot`]: the maintained reader's byte stream.
///
/// That reader takes a packet in many small reads. Each is served from this
/// side's own copy of the packet; the lock is taken once per packet, to
/// fetch a newly posted one.
struct SlotReader {
    slot: Arc<Slot>,
    /// The value of [`Slot::posted`] `packet` was copied at.
    seen: u64,
    packet: [u8; TS_SIZE],
    /// Bytes of `packet` posted so far (none before the first post).
    len: usize,
    pos: usize,
}

impl SlotReader {
    fn new() -> (SlotWriter, Self) {
        let slot = Arc::new(Slot {
            posted: AtomicU64::new(0),
            packet: Mutex::new([0; TS_SIZE]),
        });
        let reader = Self {
            slot: slot.clone(),
            seen: 0,
            packet: [0; TS_SIZE],
            len: 0,
            pos: 0,
        };
        (SlotWriter(slot), reader)
    }
}

impl Read for SlotReader {
    fn read(&mut self, out: &mut [u8]) -> io::Result<usize> {
        if self.slot.posted.load(Ordering::Acquire) != self.seen {
            let held = self.slot.packet.lock().map_err(|_| io::ErrorKind::Other)?;
            self.packet = *held;
            self.seen = self.slot.posted.load(Ordering::Acquire);
            self.len = TS_SIZE;
            self.pos = 0;
        }
        let n = out.len().min(self.len - self.pos);
        let start = self.pos;
        out[..n].copy_from_slice(&self.packet[start..start + n]);
        self.pos += n;
        Ok(n)
    }
}

#[derive(Default)]
struct Input {
    buf: Vec<u8>,
    start: usize,
    starved: bool,
    program: Program,
    dropped: u64,
    reset_pes: bool,
    clock_cut: bool,
    terminal: bool,
    ended: bool,
    limit_exceeded: bool,
}

// Scalar/header metadata only: never a second copy of elementary payloads.
// PID limits the table to the finite transport PID space. Completed multi-TS
// bounded PES leave the table immediately; START-only PES await real EOF.
struct PesBoundary {
    header: PesHeader,
    expected: Option<usize>,
    received: usize,
    reserved: usize,
}

struct Feed {
    input: Arc<Mutex<Input>>,
    slot: SlotWriter,
    inner: TsPacketReader<SlotReader>,
    continuity: HashMap<Pid, (u8, [u8; TS_SIZE])>,
    pending: Option<Box<TsPacket>>,
    boundaries: HashMap<Pid, PesBoundary>,
    pending_bytes: usize,
}

impl Feed {
    fn normalize_pes_length(packet: &mut TsPacket, raw: &[u8; TS_SIZE]) -> bool {
        let Some(TsPayload::PesStart(pes)) = &mut packet.payload else {
            return true;
        };
        if !(0xc0..=0xef).contains(&pes.header.stream_id.as_u8()) {
            return true;
        }
        // The maintained TS reader validates the optional header and consumes
        // FF stuffing, but PesHeader does not retain header_data_length. Its
        // PES reader reconstructs only the minimum header length. Preserve the
        // advertised raw payload length by subtracting stuffing from the parsed
        // packet_len before that reader assembles payloads. No payload parsing
        // or copying is introduced here, and unbounded video stays unbounded.
        let at = if raw[3] & 0x20 != 0 {
            5 + usize::from(raw[4])
        } else {
            4
        };
        let Some(&length) = raw.get(at + 8) else {
            return false;
        };
        let actual = 3 + u16::from(length);
        let minimum = 3
            + u16::from(pes.header.pts.is_some()) * 5
            + u16::from(pes.header.dts.is_some()) * 5
            + u16::from(pes.header.escr.is_some()) * 6;
        let Some(stuffing) = actual.checked_sub(minimum) else {
            return false;
        };
        if pes.pes_packet_len != 0 {
            if pes.pes_packet_len < actual {
                return false;
            }
            pes.pes_packet_len -= stuffing;
        }
        true
    }

    // Check BEFORE handing a packet to PesPacketReader: bounded START allocates
    // its advertised size immediately, while an unbounded continuation appends
    // indefinitely. Only scalar accounting is added, never payload copies or a
    // second parser. HashMap keys remain bounded by the transport PID space.
    fn observe_boundary(&mut self, packet: &TsPacket) -> bool {
        let pid = packet.header.pid;
        match &packet.payload {
            Some(TsPayload::PesStart(pes)) => {
                // normalize_pes_length already accounts for raw stuffing;
                // subtracting this retained minimum now gives the exact raw
                // advertised payload length, not a guessed header extent.
                let header_len = 3
                    + usize::from(pes.header.pts.is_some()) * 5
                    + usize::from(pes.header.dts.is_some()) * 5
                    + usize::from(pes.header.escr.is_some()) * 6;
                if pes.pes_packet_len != 0 && usize::from(pes.pes_packet_len) < header_len {
                    // Upstream rejects this START BEFORE allocating/inserting
                    // its replacement. Special stream IDs omit the optional
                    // wire header, so normalize_pes_length does not reject
                    // them. Preserve the old owner's accounting exactly and
                    // let the maintained reader report its existing error.
                    return true;
                }
                let expected = (pes.pes_packet_len != 0)
                    .then(|| usize::from(pes.pes_packet_len).checked_sub(header_len))
                    .flatten();
                let reserved = expected.unwrap_or(0).max(pes.data.len());
                let Some(transient) = self.pending_bytes.checked_add(reserved) else {
                    return false;
                };
                // Upstream allocates the new packet BEFORE releasing the old
                // packet on this PID. Both reservations must fit transiently.
                if reserved > MAX_PES_BYTES || transient > MAX_PENDING_PES_BYTES {
                    return false;
                }
                let old = self.boundaries.insert(
                    pid,
                    PesBoundary {
                        header: pes.header.clone(),
                        expected,
                        received: pes.data.len(),
                        reserved,
                    },
                );
                self.pending_bytes = transient - old.map_or(0, |b| b.reserved);
            }
            Some(TsPayload::PesContinuation(data)) => {
                if let Some(boundary) = self.boundaries.get_mut(&pid) {
                    let Some(received) = boundary.received.checked_add(data.len()) else {
                        return false;
                    };
                    let reserved = boundary.expected.unwrap_or(0).max(received);
                    let Some(total) = self
                        .pending_bytes
                        .checked_sub(boundary.reserved)
                        .and_then(|other| other.checked_add(reserved))
                    else {
                        return false;
                    };
                    if reserved > MAX_PES_BYTES || total > MAX_PENDING_PES_BYTES {
                        return false;
                    }
                    boundary.received = received;
                    boundary.reserved = reserved;
                    self.pending_bytes = total;
                    if boundary.expected.is_some_and(|n| boundary.received >= n) {
                        // The PES reader returns a complete bounded packet (or
                        // rejects an overrun) in this very continuation call.
                        self.pending_bytes -= reserved;
                        self.boundaries.remove(&pid);
                    }
                }
            }
            _ => {}
        }
        true
    }

    fn retention_limit(&self) -> mpeg2ts::Error {
        if let Ok(mut input) = self.input.lock() {
            input.limit_exceeded = true;
            input.dropped = input.dropped.saturating_add(1);
        }
        io::Error::new(io::ErrorKind::InvalidData, "PES retention limit exceeded").into()
    }

    fn terminal_aac(&self, pes: &PesPacket<Vec<u8>>) -> bool {
        // The upstream EOF path also returns unbounded video. Only a pending,
        // exactly bounded audio packet may cross our terminal boundary. Reject
        // ambiguous same-header streams rather than guess their PID identity.
        let mut matches = self
            .boundaries
            .iter()
            .filter(|(_, b)| b.header == pes.header);
        let Some((_, boundary)) = matches.next() else {
            return false;
        };
        matches.next().is_none()
            && (0xc0..=0xdf).contains(&pes.header.stream_id.as_u8())
            && boundary.expected == Some(pes.data.len())
            && boundary.received == pes.data.len()
    }
}

impl ReadTsPacket for Feed {
    fn read_ts_packet(&mut self) -> mpeg2ts::Result<Option<TsPacket>> {
        if let Some(packet) = self.pending.take() {
            if !self.observe_boundary(&packet) {
                return Err(self.retention_limit());
            }
            return Ok(Some(*packet));
        }
        loop {
            let packet = {
                let mut input = self.input.lock().map_err(|_| starved())?;
                let Input { buf, start, .. } = &mut *input;
                // Resynchronise on the sync byte if the stream slipped.
                let before = *start;
                match buf[*start..].iter().position(|&b| b == SYNC) {
                    Some(skip) => *start += skip,
                    None => *start = buf.len(),
                }
                let skipped = input.start != before;
                if skipped {
                    input.dropped = input.dropped.saturating_add(1);
                    input.reset_pes = true;
                    return Err(
                        io::Error::new(io::ErrorKind::InvalidData, "transport sync lost").into(),
                    );
                }
                let remaining = input.buf.len() - input.start;
                if remaining < TS_SIZE {
                    if input.terminal {
                        if remaining != 0 {
                            input.dropped = input.dropped.saturating_add(1);
                            input.start = input.buf.len();
                        }
                        input.ended = true;
                        return Ok(None);
                    }
                    input.starved = true;
                    return Err(starved());
                }
                let mut p = [0; TS_SIZE];
                p.copy_from_slice(&input.buf[input.start..input.start + TS_SIZE]);
                input.start += TS_SIZE;
                p
            };
            self.slot.post(&packet).ok_or_else(starved)?;
            match self.inner.read_ts_packet() {
                Ok(Some(mut p)) => {
                    if !Self::normalize_pes_length(&mut p, &packet) {
                        if let Ok(mut input) = self.input.lock() {
                            input.dropped = input.dropped.saturating_add(1);
                            input.reset_pes = true;
                        }
                        return Err(io::Error::new(
                            io::ErrorKind::InvalidData,
                            "invalid PES header length",
                        )
                        .into());
                    }
                    let pid = p.header.pid;
                    let carries_pes = matches!(
                        p.payload,
                        Some(TsPayload::PesStart(_) | TsPayload::PesContinuation(_))
                    );
                    let discontinuity = p
                        .adaptation_field
                        .as_ref()
                        .is_some_and(|field| field.discontinuity_indicator);
                    let previous = self.continuity.get(&pid);
                    let counter = p.header.continuity_counter.as_u8();
                    let gap = carries_pes
                        && previous.is_some_and(|(last, _)| counter != ((last + 1) & 0x0f));
                    // An identical retransmission must not append its payload
                    // twice, including at the start of an unbounded video PES.
                    if carries_pes
                        && !discontinuity
                        && !p.header.transport_error_indicator
                        && previous.is_some_and(|(_, bytes)| *bytes == packet)
                    {
                        continue;
                    }
                    // The first packet after an SRT hole may also mark an
                    // explicit clock cut. Its PID counter was just reset.
                    let clock_cut = discontinuity
                        && (previous.is_some()
                            || self.input.lock().is_ok_and(|input| input.dropped > 0));
                    let reset = p.header.transport_error_indicator || gap || clock_cut;
                    if carries_pes || (discontinuity && previous.is_some()) {
                        self.continuity.insert(pid, (counter, packet));
                    }
                    if reset {
                        // mpeg2ts does not check continuity and cannot validate
                        // the length of an unbounded video PES. Reset its PES
                        // assembly before a truncated frame can be returned.
                        // Keep its TS/PMT reader and the first clean packet.
                        self.pending = (!p.header.transport_error_indicator).then(|| Box::new(p));
                        if let Ok(mut input) = self.input.lock() {
                            input.reset_pes = true;
                            input.clock_cut |= clock_cut;
                            input.dropped += 1;
                        }
                        return Err(io::Error::new(
                            io::ErrorKind::InvalidData,
                            "transport continuity lost",
                        )
                        .into());
                    }
                    if let Some(TsPayload::Pmt(pmt)) = &p.payload
                        && let Ok(mut input) = self.input.lock()
                    {
                        let mut program = Program {
                            seen: true,
                            ..Program::default()
                        };
                        for es in &pmt.es_info {
                            match es.stream_type {
                                StreamType::H264 => program.h264 = true,
                                StreamType::AdtsAac => program.aac = true,
                                StreamType::H265
                                | StreamType::Mpeg1Video
                                | StreamType::Mpeg2Video
                                | StreamType::Mpeg4H263BasedVideo => program.other_video = true,
                                _ => {}
                            }
                        }
                        input.program = program;
                    }
                    if !self.observe_boundary(&p) {
                        return Err(self.retention_limit());
                    }
                    return Ok(Some(p));
                }
                Ok(None) => {}
                Err(_) => {
                    if let Ok(mut input) = self.input.lock() {
                        input.dropped += 1;
                        input.reset_pes = true;
                    }
                    return Err(io::Error::new(
                        io::ErrorKind::InvalidData,
                        "malformed transport packet",
                    )
                    .into());
                }
            }
        }
    }
}

/// Whether `config` was built from these parameter sets ([`same_nal`]).
fn same_parameter_sets(config: &H264Config, sps: &[u8], pps: &[u8]) -> bool {
    same_nal(&config.sps, sps) && same_nal(&config.pps, pps)
}

/// Two NAL units are the same once trailing zero bytes, which a byte
/// stream may add after a NAL unit, are ignored.
fn same_nal(a: &[u8], b: &[u8]) -> bool {
    let trim = |x: &[u8]| x.len() - x.iter().rev().take_while(|&&b| b == 0).count();
    a.get(..trim(a)) == b.get(..trim(b))
}

fn starved() -> mpeg2ts::Error {
    io::Error::new(io::ErrorKind::WouldBlock, "need more input").into()
}

/// Elementary streams in, muxer out: shared by the TS (SRT) and FLV (RTMP)
/// front ends, and by any caller with H.264 access units and AAC frames or
/// Opus packets. Timestamps are 90 kHz on one monotonic timeline. One
/// connection carries one audio codec: AAC through [`EsIngest::audio_config`],
/// [`EsIngest::audio_at`] and [`EsIngest::audio`], or Opus through
/// [`EsIngest::opus_config`], [`EsIngest::opus_at`] and [`EsIngest::opus`].
///
/// A change of H.264 parameter sets mid-stream (a new resolution or
/// profile) takes effect at the next IDR: [`EsIngest::video`] starts a new
/// codec epoch on the same muxer, with the new SPS and PPS in a new init
/// segment, after a discontinuity, and the update says `restarted`, so the
/// recording rolls to a new file. Samples carry no parameter sets of their
/// own (they live in the init segment), so frames after a change are only
/// decodable under an init that has it.
pub struct EsIngest {
    cfg: MuxerConfig,
    origin: Option<i64>,
    sps: Option<Vec<u8>>,
    pps: Option<Vec<u8>>,
    audio: Option<AudioConfig>,
    /// Whether to hold the first keyframe until the audio config is known.
    expect_audio: bool,
    declared: Option<TrackSet>,
    muxer: Option<Muxer>,
    fragment_quota: Option<Arc<sapflow_core::fragment::FragmentQuota>>,
    retention_pool: Option<Arc<sapflow_core::fragment::FragmentQuota>>,
    /// The last changed SPS that did not parse, so it is reported once.
    unusable_sps: Option<Vec<u8>>,
}

impl EsIngest {
    /// An ingest with no muxer yet. Audio is expected, so the first keyframe
    /// waits for an audio configuration: AAC, or Opus from
    /// [`EsIngest::opus_config`] or the first packet (see
    /// [`EsIngest::set_expect_audio`]).
    pub fn new(cfg: MuxerConfig) -> Self {
        Self {
            cfg,
            origin: None,
            sps: None,
            pps: None,
            audio: None,
            expect_audio: true,
            declared: None,
            muxer: None,
            fragment_quota: None,
            retention_pool: None,
            unusable_sps: None,
        }
    }

    /// Carries on another connection's stream (see [`Muxer::interrupt`]).
    /// The first supported media decides: with the same parameter sets and audio
    /// config, its media continues the stream after a discontinuity;
    /// otherwise it starts a new initialization epoch on the retained muxer
    /// and the update says `restarted` (for recording rollover).
    pub fn resume(cfg: MuxerConfig, mut muxer: Muxer) -> Self {
        let fragment_quota = muxer.fragment_quota();
        let retention_pool = muxer.shared_retention_pool();
        muxer.resume_fragment_admission();
        Self {
            muxer: Some(muxer),
            fragment_quota,
            retention_pool,
            ..Self::new(cfg)
        }
    }

    /// Uses one shared encoded-backing budget for every codec epoch.
    pub fn with_fragment_quota(
        cfg: MuxerConfig,
        quota: Arc<sapflow_core::fragment::FragmentQuota>,
    ) -> Self {
        Self {
            fragment_quota: Some(quota),
            ..Self::new(cfg)
        }
    }

    /// [`EsIngest::with_fragment_quota`], with the retention pool its muxer
    /// charges kept media to ([`Muxer::with_retention_pool`]).
    pub fn with_fragment_budget(
        cfg: MuxerConfig,
        quota: Arc<sapflow_core::fragment::FragmentQuota>,
        retention: Arc<sapflow_core::fragment::FragmentQuota>,
    ) -> Self {
        Self {
            fragment_quota: Some(quota),
            retention_pool: Some(retention),
            ..Self::new(cfg)
        }
    }

    /// Turns on retention, with `pool`, for every muxer this ingest makes
    /// ([`Muxer::with_retention_pool`]). Without one, media leaves with the
    /// window, as in 0.2.0-rc.1.
    pub fn with_retention_pool(mut self, pool: Arc<sapflow_core::fragment::FragmentQuota>) -> Self {
        self.set_retention_pool(pool);
        self
    }

    pub(crate) fn set_retention_pool(&mut self, pool: Arc<sapflow_core::fragment::FragmentQuota>) {
        self.retention_pool = Some(pool);
    }

    /// A new muxer, given this ingest's retention pool.
    fn pooled(&self, muxer: Muxer) -> Muxer {
        match &self.retention_pool {
            Some(pool) => muxer.with_retention_pool(pool.clone()),
            None => muxer,
        }
    }

    /// The muxer, once a video keyframe or explicitly declared audio-only frame
    /// has created one.
    pub fn muxer(&self) -> Option<&Muxer> {
        self.muxer.as_ref()
    }

    /// Mutable access to the muxer after the first supported media creates it.
    pub fn muxer_mut(&mut self) -> Option<&mut Muxer> {
        self.muxer.as_mut()
    }

    /// A resumed parser can already own the previous connection's muxer
    /// while it is still waiting for its own first usable IDR.
    pub(crate) fn waiting_for_idr(&self) -> bool {
        self.origin.is_none() && self.declared != Some(TrackSet::AudioOnly)
    }

    /// Removes and returns the muxer and forgets the timeline origin, for
    /// [`EsIngest::resume`] on a later connection.
    pub fn take_muxer(&mut self) -> Option<Muxer> {
        self.origin = None;
        self.muxer.take()
    }

    /// Only an authoritative PMT or explicit RTMP declaration may select
    /// audio-only. Missing video metadata and early AAC do not imply radio.
    /// A declaration alone creates no muxer or servable media.
    pub fn declare_tracks(
        &mut self,
        tracks: TrackSet,
        _now: SystemTime,
    ) -> Result<Update, IngestError> {
        if self.declared.is_some_and(|old| old != tracks)
            || (self.origin.is_some() && self.muxer.as_ref().is_some_and(|m| m.tracks() != tracks))
        {
            return Err(IngestError::TrackConflict);
        }
        self.declared = Some(tracks);
        self.expect_audio = tracks.has_audio();
        Ok(Update::default())
    }

    /// The explicitly declared topology, or `None` for legacy video-led ingest.
    pub fn declared_tracks(&self) -> Option<TrackSet> {
        self.declared
    }

    /// Sets whether the first video keyframe waits for an audio configuration
    /// before fixing the init segment. An explicit track declaration takes
    /// precedence.
    pub fn set_expect_audio(&mut self, expect: bool) {
        if self.declared.is_none() {
            self.expect_audio = expect;
        }
    }

    /// Allow a one-second keyframe request to land a little early, for
    /// example on the preceding frame of a browser capture. Otherwise
    /// waiting for the next sync sample can double the segment duration.
    /// Leave other cadences, custom minima and existing muxers alone.
    pub fn set_keyframe_interval_hint(&mut self, interval: std::time::Duration) {
        if self.muxer.is_none()
            && interval == std::time::Duration::from_secs(1)
            && self.cfg.segment_min == interval
        {
            self.cfg.segment_min = std::time::Duration::from_millis(900);
        }
    }

    /// Parameter sets from out of band (RTMP's sequence header) or in band.
    /// The latest of each is kept; a change takes effect at the next IDR,
    /// as a new codec epoch ([`EsIngest::video`]).
    pub fn parameter_sets(&mut self, sps: Option<Vec<u8>>, pps: Option<Vec<u8>>) {
        if let Some(sps) = sps {
            self.sps = Some(sps);
        }
        if let Some(pps) = pps {
            self.pps = Some(pps);
        }
    }

    /// The AAC configuration, once one has been seen; `None` for Opus (see
    /// [`EsIngest::known_audio_config`]).
    pub fn known_audio(&self) -> Option<AacConfig> {
        self.audio.and_then(|audio| audio.aac().copied())
    }

    /// The audio configuration, AAC or Opus, once one has been seen.
    pub fn known_audio_config(&self) -> Option<AudioConfig> {
        self.audio
    }

    /// Records the AAC configuration; only the first is kept. A muxer that has
    /// no audio track and nothing servable yet is discarded, so the next
    /// keyframe starts one with both tracks.
    pub fn audio_config(&mut self, config: AacConfig) {
        self.record_audio(AudioConfig::Aac(config));
    }

    /// Records the negotiated Opus configuration: pass
    /// [`OpusConfig::STEREO`] when `stereo=1` was negotiated. Mono is what a
    /// stream without negotiated stereo is, and then the first Opus packet
    /// decides ([`OpusConfig::for_first_packet`]), so [`OpusConfig::MONO`]
    /// records nothing. Any count but 1 or 2 is refused with
    /// [`IngestError::InvalidAudio`] and records nothing. Only the first
    /// audio configuration of either codec is kept, as for AAC, and a
    /// video-only muxer with nothing servable yet is discarded so the next
    /// keyframe starts one with both tracks.
    pub fn opus_config(&mut self, config: OpusConfig) -> Result<(), IngestError> {
        if !config.is_supported() {
            return Err(IngestError::InvalidAudio);
        }
        if config != OpusConfig::MONO {
            self.record_audio(AudioConfig::Opus(config));
        }
        Ok(())
    }

    fn record_audio(&mut self, config: AudioConfig) {
        if self.audio.is_none() {
            if let Some(muxer) = &self.muxer
                && muxer.audio_config().is_none()
            {
                if muxer.has_content() {
                    // A served init segment and the recorder's track identity
                    // cannot acquire a new track in place.
                    match config {
                        AudioConfig::Aac(_) => tracing::warn!(
                            "AAC configuration arrived after video-only content became servable; audio cannot be added to this init segment"
                        ),
                        AudioConfig::Opus(_) => tracing::warn!(
                            "Opus audio arrived after video-only content became servable; audio cannot be added to this init segment"
                        ),
                    }
                } else {
                    // Separate hardware encoders may deliver AVC + first IDR
                    // before AAC's sequence header. No content was published,
                    // so discard the provisional video-only muxer and start
                    // with both tracks at the next IDR.
                    self.muxer = None;
                    self.origin = None;
                }
            }
            self.audio = Some(config);
        }
    }

    /// One access unit, already length-prefixed (4 bytes).
    pub fn video(
        &mut self,
        dts: i64,
        pts: i64,
        au: codec::AccessUnit,
        now: SystemTime,
    ) -> Result<Update, IngestError> {
        if self.declared == Some(TrackSet::AudioOnly) {
            return Err(IngestError::TrackConflict);
        }
        self.parameter_sets(au.sps, au.pps);
        if au.data.is_empty() {
            return Ok(Update::default());
        }
        self.video_sample(dts, pts, au.idr, Bytes::from(au.data), now)
    }

    pub(crate) fn video_sample(
        &mut self,
        dts: i64,
        pts: i64,
        idr: bool,
        data: Bytes,
        now: SystemTime,
    ) -> Result<Update, IngestError> {
        let mut restarted = false;
        // What a new epoch's interrupt reported: the old epoch's last part
        // and segment, and any media it could not seal.
        let mut reconfigured = Update::default();
        if let Some(origin) = self.origin
            && idr
            && let Some(update) = self.change_parameter_sets(dts - origin, now)?
        {
            reconfigured.merge(update);
            restarted = true;
        }
        if self.origin.is_none() {
            if !idr {
                return Ok(Update::default());
            }
            let (Some(sps), Some(pps)) = (&self.sps, &self.pps) else {
                return Ok(Update::default());
            };
            let Some(video) = H264Config::new(sps, pps) else {
                return Ok(Update::default());
            };
            // If audio is expected, wait for its config before the init
            // segment is fixed (or compared); the next keyframe will do.
            if self.expect_audio && self.audio.is_none() {
                return Ok(Update::default());
            }
            let audio = if self.expect_audio { self.audio } else { None };
            if let Some(m) = &mut self.muxer
                && (!m.video().is_some_and(|v| same_parameter_sets(v, sps, pps))
                    || m.audio_config().copied() != audio)
            {
                tracing::warn!(
                    "reconnected encoder changed configuration; starting a new codec epoch on the existing timeline"
                );
                reconfigured.merge(m.reconfigure_with_audio(Some(video.clone()), audio, now)?);
                restarted = true;
            }
            if self.muxer.is_none() {
                let muxer = match (&self.fragment_quota, audio) {
                    (Some(quota), audio) => {
                        Muxer::with_audio_config(self.cfg, Some(video), audio, Some(quota.clone()))?
                    }
                    (None, Some(AudioConfig::Opus(_))) => {
                        Muxer::with_audio_config(self.cfg, Some(video), audio, None)?
                    }
                    (None, audio) => {
                        Muxer::new(self.cfg, video, audio.and_then(|a| a.aac().copied()))
                    }
                };
                self.muxer = Some(self.pooled(muxer));
            }
            self.origin = Some(dts);
        }
        let (Some(muxer), Some(origin)) = (self.muxer.as_mut(), self.origin) else {
            return Ok(Update::default());
        };
        let mut update = muxer
            .push_video(dts - origin, pts - origin, idr, data, now)
            .map_err(IngestError::from)?;
        update.restarted |= restarted;
        update.merge(reconfigured);
        Ok(update)
    }

    /// At an IDR on a running timeline: if the latest SPS or PPS differs
    /// from the current epoch's, starts a new codec epoch with them, keeping
    /// the audio track, and returns the interrupt's update (the old epoch's
    /// last part and segment, and `media_loss` if it could not seal them).
    ///
    /// - Parameter sets compare byte for byte, after trailing zero bytes,
    ///   which belong to the byte stream rather than the NAL unit (H.264
    ///   7.4.1). An encoder that repeats its sets in band at every IDR
    ///   starts nothing.
    /// - A PPS change alone starts an epoch too: the PPS is in the init
    ///   segment, not in the samples, and slices decoded under the old one
    ///   (another entropy coder or quantiser, say) are corrupt.
    /// - A changed SPS that does not parse keeps the current epoch, reported
    ///   once: its frames will not decode under the old init, but nothing
    ///   better can be built.
    /// - A change seen on a frame that is not an IDR waits for the next IDR,
    ///   since the new epoch's first sample must be a keyframe.
    fn change_parameter_sets(
        &mut self,
        dts: i64,
        now: SystemTime,
    ) -> Result<Option<Update>, IngestError> {
        let (Some(sps), Some(pps), Some(muxer)) = (&self.sps, &self.pps, &mut self.muxer) else {
            return Ok(None);
        };
        let Some(current) = muxer.video() else {
            return Ok(None);
        };
        if same_parameter_sets(current, sps, pps) {
            return Ok(None);
        }
        let Some(video) = H264Config::new(sps, pps) else {
            if self.unusable_sps.as_ref() != Some(sps) {
                tracing::warn!(
                    "encoder changed its SPS mid-stream to one that does not parse; keeping the current codec epoch"
                );
                self.unusable_sps = Some(sps.clone());
            }
            return Ok(None);
        };
        let (from, to) = (
            format!("{}x{}", current.width, current.height),
            format!("{}x{}", video.width, video.height),
        );
        let first = muxer.epoch_first_part_id();
        let audio = muxer.audio_config().copied();
        // The sender's clock carries on: the old run ends at this keyframe.
        let update = muxer.reconfigure_with_audio_at(Some(video), audio, dts, now)?;
        // Parts the ended epoch produced, counted after the interrupt, which
        // seals an open part with video once part timing is known. Zero only
        // while timing is still being learnt: that epoch is never served.
        let previous_parts = muxer.epoch_first_part_id().saturating_sub(first);
        tracing::info!(
            from,
            to,
            previous_parts,
            "encoder changed its parameter sets mid-stream; starting a new codec epoch"
        );
        self.unusable_sps = None;
        Ok(Some(update))
    }

    /// One raw AAC frame plus caller-owned wall time. The returned update is
    /// essential for waking audio-only playlists and beginning origin recording.
    pub fn audio_at(
        &mut self,
        pts: i64,
        config: AacConfig,
        payload: &[u8],
        now: SystemTime,
    ) -> Result<Update, IngestError> {
        if self.declared == Some(TrackSet::VideoOnly) {
            return Err(IngestError::TrackConflict);
        }
        if matches!(self.audio, Some(AudioConfig::Opus(_))) {
            return Err(IngestError::InvalidAudio);
        }
        if (self.origin.is_some() || self.declared == Some(TrackSet::AudioOnly))
            && self.known_audio().is_some_and(|old| old != config)
        {
            return Err(IngestError::InvalidAudio);
        }
        self.audio_config(config);
        if payload.is_empty() {
            return Ok(Update::default());
        }
        if self.declared != Some(TrackSet::AudioOnly) {
            self.audio(pts, config, payload)?;
            return Ok(Update::default());
        }
        let mut update = Update::default();
        if self.origin.is_none() {
            if let Some(muxer) = &mut self.muxer {
                if muxer.tracks() != TrackSet::AudioOnly || muxer.audio() != Some(&config) {
                    update.merge(muxer.reconfigure_tracks(None, Some(config), now)?);
                    update.restarted = true;
                }
            } else {
                let muxer = match &self.fragment_quota {
                    Some(quota) => {
                        Muxer::with_fragment_quota(self.cfg, None, Some(config), quota.clone())?
                    }
                    None => Muxer::audio_only(self.cfg, config)?,
                };
                self.muxer = Some(self.pooled(muxer));
            }
            self.origin = Some(pts);
        }
        let origin = self.origin.ok_or(IngestError::InvalidTimestamp)?;
        let relative = pts
            .checked_sub(origin)
            .ok_or(IngestError::InvalidTimestamp)?;
        update.merge(
            self.muxer
                .as_mut()
                .ok_or(IngestError::InvalidTracks)?
                .push_audio_at(relative, Bytes::copy_from_slice(payload), now)?,
        );
        Ok(update)
    }

    /// Checked video-led AAC path. This pre-release entry point now returns
    /// resource refusal; consumers must propagate it and preserve incomplete
    /// recording status. Audio-only consumers need the updating `audio_at`.
    pub fn audio(
        &mut self,
        pts: i64,
        config: AacConfig,
        payload: &[u8],
    ) -> Result<(), IngestError> {
        if self.declared == Some(TrackSet::AudioOnly) {
            return Ok(());
        }
        if matches!(self.audio, Some(AudioConfig::Opus(_))) {
            return Err(IngestError::InvalidAudio);
        }
        self.audio_config(config);
        let (Some(muxer), Some(origin)) = (self.muxer.as_mut(), self.origin) else {
            return Ok(());
        };
        let t = pts
            .checked_sub(origin)
            .ok_or(IngestError::InvalidTimestamp)?;
        if t >= 0 {
            muxer.push_audio_slice(t, payload)?;
        } else if t == -90 && muxer.audio() == Some(&config) {
            muxer.push_rounded_lead_tail(payload)?;
        }
        Ok(())
    }

    /// The Opus configuration for the next packet: the recorded one, or one
    /// from this packet's TOC stereo flag. Refuses a malformed packet and an
    /// ingest that already carries AAC, before anything changes.
    fn opus_for(&self, packet: &[u8]) -> Result<OpusConfig, IngestError> {
        let stereo = codec::opus_packet(packet)
            .ok_or(IngestError::InvalidAudio)?
            .stereo;
        match self.audio {
            Some(AudioConfig::Opus(config)) => Ok(config),
            Some(_) => Err(IngestError::InvalidAudio),
            None => Ok(if stereo {
                OpusConfig::STEREO
            } else {
                OpusConfig::MONO
            }),
        }
    }

    /// One Opus packet (one RTP payload, RFC 7587 section 4.2) plus
    /// caller-owned wall time: the Opus counterpart of
    /// [`EsIngest::audio_at`], for video-led and declared audio-only
    /// streams. `pts` is the packet's 90 kHz timestamp. Its duration comes
    /// from its TOC byte. A malformed packet, one over 120 ms, or Opus on an
    /// ingest that carries AAC is refused with [`IngestError::InvalidAudio`]
    /// before anything changes. The first packet fixes the channel count
    /// unless stereo was negotiated ([`EsIngest::opus_config`]); a later change of the TOC
    /// stereo flag is not a configuration change.
    ///
    /// Gaps are not filled here: a caller fills silence suppression and loss
    /// with encoded silence first. Video-led audio, as for AAC, lasts until
    /// the next timestamp, jitter and slew included, with a gap of more than
    /// three packets capped at the packet's own duration. Audio-only reports
    /// a timestamp more than 2 ms from the previous one plus that packet's
    /// duration (a missing, repeated or backward packet) as `media_loss`
    /// and starts a discontinuous run; a timeline's slew, carried step by
    /// step, is not a break.
    pub fn opus_at(
        &mut self,
        pts: i64,
        packet: &[u8],
        now: SystemTime,
    ) -> Result<Update, IngestError> {
        if self.declared == Some(TrackSet::VideoOnly) {
            return Err(IngestError::TrackConflict);
        }
        let config = self.opus_for(packet)?;
        if self.declared != Some(TrackSet::AudioOnly) {
            self.opus(pts, packet)?;
            return Ok(Update::default());
        }
        self.record_audio(AudioConfig::Opus(config));
        let audio = AudioConfig::Opus(config);
        let mut update = Update::default();
        if self.origin.is_none() {
            if let Some(muxer) = &mut self.muxer {
                if muxer.tracks() != TrackSet::AudioOnly || muxer.audio_config() != Some(&audio) {
                    update.merge(muxer.reconfigure_with_audio(None, Some(audio), now)?);
                    update.restarted = true;
                }
            } else {
                let muxer = Muxer::with_audio_config(
                    self.cfg,
                    None,
                    Some(audio),
                    self.fragment_quota.clone(),
                )?;
                self.muxer = Some(self.pooled(muxer));
            }
            self.origin = Some(pts);
        }
        let origin = self.origin.ok_or(IngestError::InvalidTimestamp)?;
        let relative = pts
            .checked_sub(origin)
            .ok_or(IngestError::InvalidTimestamp)?;
        update.merge(
            self.muxer
                .as_mut()
                .ok_or(IngestError::InvalidTracks)?
                .push_opus_slice_at(relative, packet, now)?,
        );
        Ok(update)
    }

    /// Video-led Opus: the counterpart of [`EsIngest::audio`]. Audio before
    /// the first keyframe is dropped, as for AAC. Declared audio-only
    /// streams need the updating [`EsIngest::opus_at`]. Refuses as
    /// [`EsIngest::opus_at`] does.
    pub fn opus(&mut self, pts: i64, packet: &[u8]) -> Result<(), IngestError> {
        if self.declared == Some(TrackSet::AudioOnly) {
            return Ok(());
        }
        let config = self.opus_for(packet)?;
        self.record_audio(AudioConfig::Opus(config));
        let (Some(muxer), Some(origin)) = (self.muxer.as_mut(), self.origin) else {
            return Ok(());
        };
        let t = pts
            .checked_sub(origin)
            .ok_or(IngestError::InvalidTimestamp)?;
        if t >= 0 {
            muxer.push_opus_slice(t, packet)?;
        }
        Ok(())
    }
}

/// Keep only the bounded interleave horizon uncommitted. An IDR
/// arriving just behind AAC can still acquire the straddling packet.
struct AudioPrelude {
    origin: i64,
    pending: VecDeque<(i64, Bytes)>,
}

impl AudioPrelude {
    fn latest(&self) -> i64 {
        self.pending.back().map_or(self.origin, |p| p.0)
    }
}

/// Complete startup AUs only. The bounds are inclusive unwrapped source
/// timestamps, not an assertion that every sample in between was lost.
#[derive(Default, Clone, Copy, Debug, PartialEq, Eq)]
struct StartupAac {
    packets: u64,
    bytes: u64,
    first: i64,
    last: i64,
}

impl StartupAac {
    fn add(&mut self, pts: i64, len: usize) {
        if self.packets == 0 {
            self.first = pts;
            self.last = pts;
        }
        self.first = self.first.min(pts);
        self.last = self.last.max(pts);
        self.packets = self.packets.saturating_add(1);
        self.bytes = self.bytes.saturating_add(len as u64);
    }
}

/// One publisher's stream: TS bytes in, LL-HLS muxer state out.
///
/// Unread input and each assembled PES are limited to 8 MiB. Pending PES
/// payload/reservation requests total at most 16 MiB, including simultaneous
/// old/new packets on one PID. These are not limits on Vec capacity or RSS.
/// A limit failure releases pending assemblies and permanently refuses input;
/// `finish` still seals accepted media with `media_loss` set.
/// A startup-prefix budget overflow discards that optional GOP with media
/// loss and waits for a fresh IDR; it does not fail the transport/PES input.
/// Before an authoritative A/V startup knows AAC, complete video AUs from its
/// first valid IDR wait in a separate queue: at most 64 AUs, 1 MiB summed AU
/// and parameter-set capacities, and one second of DTS span. Supplied wall
/// timestamps affect wall association only, never startup admission. There is
/// no wall-time/idle expiry. Refusal/drop releases held payloads.
pub struct TsIngest {
    input: Arc<Mutex<Input>>,
    pes: Option<PesPacketReader<Feed>>,
    clock: Unwrapper,
    es: EsIngest,
    pending: Update,
    waiting_keyframe: bool,
    startup: VecDeque<StartupVideo>,
    startup_bytes: usize,
    /// Whole, contiguous ADTS frames on this connection before a usable
    /// IDR. The same startup budgets apply in either mode.
    early_audio: VecDeque<(i64, Bytes)>,
    preserve_lead: bool,
    concert_audio: bool,
    // A declared mixed programme can temporarily publish only the AAC
    // it has received. The TS declaration stays fixed. This is the PTS
    // origin for that first epoch, distinct from the first video DTS.
    prelude: Option<AudioPrelude>,
    last_concert_fallback: Option<i64>,
    concert_resume_after: Option<i64>,
    // None for standalone ingest. A recorder supplies a decision before
    // each batch and must refresh it after a fallback consumes a roll.
    concert_picture_deferred: Option<bool>,
    startup_received: StartupAac,
    startup_displaced: StartupAac,
    startup_reported: bool,
    lead_needs_successor: bool,
    startup_limits: StartupLimits,
    startup_error: Option<IngestError>,
    startup_replaying: bool,
    startup_has_successor: bool,
    startup_now: Option<SystemTime>,
    trim_audio_tail: bool,
    trimmed_audio_tail: bool,
}

impl TsIngest {
    /// Preserve a contiguous, bounded AAC lead on a new mixed programme.
    /// This moves the first video decode time forward by the actual lead.
    /// Legacy consumers keep the original first-picture timestamp contract.
    #[must_use]
    pub fn with_audio_lead(mut self) -> Self {
        self.preserve_lead = true;
        self
    }

    /// Let a declared mixed TS programme start an AAC epoch when its
    /// first usable picture is late, and allow longer concert holds.
    /// The first complete IDR promotes it to a new mixed codec epoch.
    #[must_use]
    pub fn with_concert_audio(mut self, enabled: bool) -> Self {
        self.concert_audio = enabled;
        self.preserve_lead |= enabled;
        self
    }

    /// A recording host calls this before every batch. During an opt-in
    /// AAC fallback it can defer the next picture until it has capacity
    /// for a new codec epoch. A rollover expires the previous decision.
    /// Does not interrupt a running picture or change pure radio ingest.
    pub fn defer_concert_picture(&mut self, defer: bool) {
        // On reconnect the host already owns an AAC recording, but there
        // is no prelude until the first 160 ms of new AAC arrive. Gate
        // the actual codec change, including a queued, uncommitted IDR.
        self.concert_picture_deferred = self.concert_audio.then(|| {
            defer
                && self.es.declared != Some(TrackSet::AudioOnly)
                && self.es.muxer().is_some_and(|m| m.video().is_none())
        });
        if self.concert_picture_deferred == Some(true) {
            self.startup.clear();
            self.startup_bytes = 0;
            self.waiting_keyframe = true;
        }
    }

    /// Starts TS ingest with a shared encoded-backing budget.
    pub fn with_fragment_quota(
        cfg: MuxerConfig,
        quota: Arc<sapflow_core::fragment::FragmentQuota>,
    ) -> Self {
        let mut ingest = Self::new(cfg);
        ingest.es = EsIngest::with_fragment_quota(cfg, quota);
        ingest
    }

    /// Turns on retention, with `pool` ([`EsIngest::with_retention_pool`]).
    pub fn with_retention_pool(mut self, pool: Arc<sapflow_core::fragment::FragmentQuota>) -> Self {
        self.es.set_retention_pool(pool);
        self
    }

    /// [`TsIngest::with_fragment_quota`], with a retention pool
    /// ([`EsIngest::with_fragment_budget`]).
    pub fn with_fragment_budget(
        cfg: MuxerConfig,
        quota: Arc<sapflow_core::fragment::FragmentQuota>,
        retention: Arc<sapflow_core::fragment::FragmentQuota>,
    ) -> Self {
        let mut ingest = Self::new(cfg);
        ingest.es = EsIngest::with_fragment_budget(cfg, quota, retention);
        ingest
    }
    /// Carries on another connection's stream ([`EsIngest::resume`]).
    pub fn resume(cfg: MuxerConfig, muxer: Muxer) -> Self {
        let mut ts = Self::new(cfg);
        ts.es = EsIngest::resume(cfg, muxer);
        ts
    }

    /// The muxer, mutably, once a video keyframe or declared audio-only frame
    /// has created one.
    pub fn muxer_mut(&mut self) -> Option<&mut Muxer> {
        self.es.muxer_mut()
    }

    /// Removes and returns the muxer, for [`TsIngest::resume`] on a later
    /// connection.
    pub fn take_muxer(&mut self) -> Option<Muxer> {
        self.discard_early_audio();
        self.es.take_muxer()
    }

    /// An ingest with no input yet. `cfg` configures the muxer created by the
    /// first supported media after the program's topology is known.
    pub fn new(cfg: MuxerConfig) -> Self {
        let input = Arc::new(Mutex::new(Input::default()));
        let (slot, reader) = SlotReader::new();
        let feed = Feed {
            input: input.clone(),
            slot,
            inner: TsPacketReader::new(reader),
            continuity: HashMap::new(),
            pending: None,
            boundaries: HashMap::new(),
            pending_bytes: 0,
        };
        Self {
            input,
            pes: Some(PesPacketReader::new(feed)),
            clock: Unwrapper::default(),
            es: EsIngest::new(cfg),
            pending: Update::default(),
            waiting_keyframe: false,
            startup: VecDeque::new(),
            startup_bytes: 0,
            early_audio: VecDeque::new(),
            preserve_lead: false,
            concert_audio: false,
            prelude: None,
            last_concert_fallback: None,
            concert_resume_after: None,
            concert_picture_deferred: None,
            startup_received: StartupAac::default(),
            startup_displaced: StartupAac::default(),
            startup_reported: false,
            lead_needs_successor: false,
            startup_limits: StartupLimits::default(),
            startup_error: None,
            startup_replaying: false,
            startup_has_successor: false,
            startup_now: None,
            trim_audio_tail: false,
            trimmed_audio_tail: false,
        }
    }

    /// The muxer, once a keyframe or explicitly declared audio-only frame has
    /// created one.
    pub fn muxer(&self) -> Option<&Muxer> {
        self.es.muxer()
    }

    /// Invalid transport/PES packets and continuity losses, for diagnostics.
    pub fn dropped_packets(&self) -> u64 {
        self.input.lock().map(|i| i.dropped).unwrap_or(0)
    }

    /// Feeds raw TS bytes (any alignment). `now` stamps new segments.
    ///
    /// Unread input is checked against 8 MiB before copying. Pending assembled
    /// PES payload/reservation requests are limited to 8 MiB per PES and 16 MiB
    /// in aggregate, including same-PID transient replacement. These are logical
    /// limits, not allocator capacity or whole-process memory bounds. Exceeding
    /// one releases pending assemblies and permanently refuses further input;
    /// [`TsIngest::finish`] can still seal the accepted prefix with media loss.
    pub fn push(&mut self, data: &[u8], now: SystemTime) -> Result<Update, IngestError> {
        let exceeded = {
            let Ok(mut input) = self.input.lock() else {
                return Ok(Update::default());
            };
            if input.terminal {
                return Err(IngestError::InputFinished);
            }
            if let Some(error) = &self.startup_error {
                return Err(error.clone());
            }
            if input.limit_exceeded {
                return Err(IngestError::InputLimitExceeded);
            }
            if input.start > 0 {
                let start = input.start;
                input.buf.drain(..start);
                input.start = 0;
            }
            if input
                .buf
                .len()
                .checked_add(data.len())
                .is_none_or(|n| n > MAX_BUFFER)
            {
                input.limit_exceeded = true;
                input.dropped = input.dropped.saturating_add(1);
                true
            } else {
                input.buf.extend_from_slice(data);
                input.starved = false;
                false
            }
        };
        if exceeded {
            if self.waiting_for_startup_audio() {
                return Err(self.refuse_startup(IngestError::InputLimitExceeded));
            }
            if self.startup_replaying {
                self.discard_startup_catchup(now);
            }
            self.release_failed_input();
            return Err(IngestError::InputLimitExceeded);
        }
        self.pending = Update::default();
        if let Err(error) = self.drain(now, false) {
            return Err(
                if self.waiting_for_startup_audio() || self.startup_replaying {
                    self.refuse_startup(error)
                } else {
                    error
                },
            );
        }
        self.report_startup(false);
        Ok(self.pending)
    }

    /// The transport gave up on data before the next bytes (an SRT packet
    /// dropped as too late). TS continuity counters wrap every 16 packets per
    /// PID, so a loss of exactly 16, 32 or more packets on one PID is invisible
    /// to them: the next frame's payload would be appended to the previous
    /// frame's unbounded PES and one frame would vanish without a trace. Like
    /// a detected continuity loss, this discards partial assemblies and any
    /// unaligned leftover bytes, and waits for a keyframe. Call it before
    /// pushing the first bytes after the gap.
    pub fn transport_gap(&mut self, now: SystemTime) {
        {
            let Ok(mut input) = self.input.lock() else {
                return;
            };
            if input.terminal || input.limit_exceeded {
                return;
            }
            input.dropped = input.dropped.saturating_add(1);
            input.start = input.buf.len();
            input.reset_pes = false;
        }
        self.quarantine_concert_lead();
        if !self.can_recover_concert_startup()
            && (self.waiting_for_startup_audio()
                || self.startup_replaying
                || self.waiting_for_concert_audio()
                || self.prelude.is_some())
        {
            self.interrupt_video_startup(now);
        }
        if let Some(pes) = self.pes.take() {
            let mut feed = pes.into_ts_packet_reader();
            feed.boundaries.clear();
            feed.pending_bytes = 0;
            feed.pending = None;
            // The first packet per PID after the gap starts a new count.
            feed.continuity.clear();
            self.pes = Some(PesPacketReader::new(feed));
        }
        if !self.lead_needs_successor {
            self.discard_early_audio();
        }
        self.waiting_keyframe = true;
        if let Some(muxer) = self.es.muxer_mut() {
            muxer.hold_next_gap();
        }
    }

    /// Ends this connection's input, as distinct from temporary starvation.
    /// Releases only complete bounded AAC still held by the PES reader, then
    /// seals accepted muxer media. An unbounded video tail is never emitted;
    /// its uncertain duration alone is not definite transport loss. Truncated
    /// bounded PES/TS or parser rejection sets `media_loss`. The retained muxer
    /// can be resumed by a new ingest; this parser cannot accept more bytes.
    /// Repeated finish calls are harmless and return an empty update.
    pub fn finish(&mut self, now: SystemTime) -> Result<Update, IngestError> {
        self.finish_terminal(now, false)
    }

    /// [`TsIngest::finish`] after the transport reported an orderly close with
    /// nothing lost, such as an SRT SHUTDOWN with no dropped packets.
    ///
    /// A live sender can discard data it has not yet sent when it closes, so
    /// the stream can end inside the final bounded AAC PES. That PES is
    /// trimmed rather than counted as loss when every bounded PES still
    /// incomplete at EOF is audio. A truncated bounded video PES, a partial TS
    /// packet, an earlier drop or a malformed tail still sets `media_loss`.
    /// The trimmed PES is never emitted; [`TsIngest::trimmed_audio_tail`]
    /// reports it.
    pub fn finish_after_clean_close(&mut self, now: SystemTime) -> Result<Update, IngestError> {
        self.finish_terminal(now, true)
    }

    /// Whether the terminal drain trimmed a truncated final AAC PES.
    pub fn trimmed_audio_tail(&self) -> bool {
        self.trimmed_audio_tail
    }

    fn finish_terminal(&mut self, now: SystemTime, trim: bool) -> Result<Update, IngestError> {
        let failed = {
            let mut input = self.input.lock().expect("input lock is private to ingest");
            if input.terminal {
                return Ok(Update::default());
            }
            input.terminal = true;
            input.starved = false;
            input.limit_exceeded
        };
        self.pending = Update::default();
        self.trim_audio_tail = trim;
        let result = if let Some(error) = &self.startup_error {
            Err(error.clone())
        } else if failed {
            Ok(())
        } else {
            self.drain(now, true).and_then(|()| {
                self.recover_concert_startup(now)?;
                if self.can_start_audio_epoch() && !self.lead_needs_successor {
                    self.start_audio_epoch(now)?;
                }
                if let Some(prelude) = self.prelude.take() {
                    self.commit_prelude_audio(prelude, now)?;
                }
                // EOF also ends a lead whose last AAC precedes the IDR.
                // Only an established timeline can seal a lone IDR.
                if !self.early_audio.is_empty() && self.es.muxer().is_some_and(Muxer::has_content) {
                    self.admit_early_audio(now)?;
                }
                Ok(())
            })
        };
        let program = self.program();
        let missing_declared_audio = self.es.origin.is_none()
            && self.es.known_audio().is_none()
            && program.seen
            && program.h264
            && program.aac;
        let result = match result {
            Ok(())
                if !failed
                    && (self.waiting_for_startup_audio() || missing_declared_audio)
                    && self.es.muxer().is_none_or(|m| !m.has_content()) =>
            {
                Err(self.refuse_startup(IngestError::InvalidTracks))
            }
            Err(error) if self.waiting_for_startup_audio() || self.startup_replaying => {
                Err(self.refuse_startup(error))
            }
            other => other,
        };
        self.pending.media_loss |= self.dropped_packets() != 0;
        self.pending.media_loss |= self.startup_error.is_some();
        self.pending.media_loss |= !self.startup.is_empty() || !self.early_audio.is_empty();
        self.startup = VecDeque::new();
        self.startup_bytes = 0;
        self.discard_early_audio();
        self.startup_replaying = false;
        self.startup_has_successor = false;
        self.startup_now = None;
        if let Some(muxer) = self.es.muxer_mut() {
            if self.concert_audio && !failed && result.is_ok() {
                // An encoder may end after flushing an audio PES that
                // trails its last picture by several parts. EOF proves
                // that no later picture will supply those cuts.
                muxer.hold_next_gap();
            }
            self.pending.merge(muxer.interrupt(now));
        }
        self.report_startup(true);
        result.map(|()| self.pending)
    }

    fn waiting_for_startup_audio(&self) -> bool {
        self.es.origin.is_none()
            && self.es.declared == Some(TrackSet::AudioVideo)
            && self.es.known_audio().is_none()
    }

    fn waiting_for_concert_audio(&self) -> bool {
        self.concert_audio
            && self.waiting_keyframe
            && self.es.origin.is_some()
            && !self.startup.is_empty()
    }

    fn note_concert_break(&mut self) -> bool {
        if !self.concert_audio || !self.es.muxer().is_some_and(Muxer::awaiting_concert_idr) {
            return false;
        }
        // A non-IDR break closed the last part. Start bounded AAC
        // discovery again rather than feeding audio to an absent part.
        self.restart_startup();
        self.es.origin = None;
        self.es.audio = None;
        self.startup_replaying = false;
        self.startup_has_successor = false;
        self.startup_now = None;
        true
    }

    fn refuse_startup(&mut self, error: IngestError) -> IngestError {
        if let Some(now) = self.startup_now {
            self.discard_startup_catchup(now);
        }
        self.startup = VecDeque::new();
        self.startup_bytes = 0;
        self.discard_early_audio();
        self.es.sps = None;
        self.es.pps = None;
        self.startup_error = Some(error.clone());
        self.release_failed_input();
        error
    }

    fn restart_startup(&mut self) {
        // The held GOP cannot be published after loss or a configuration
        // change. Keep the bounded known parameter sets, as the original
        // resynchronisation path did, and require a fresh complete IDR.
        // Parameter replacement and its capacity bound are checked below.
        self.startup = VecDeque::new();
        self.startup_bytes = 0;
        self.discard_early_audio();
        self.lead_needs_successor = false;
        self.waiting_keyframe = true;
        self.pending.media_loss = true;
    }

    fn interrupt_video_startup(&mut self, now: SystemTime) {
        if let Some(prelude) = &self.prelude
            && self.concert_resume_after.is_some()
        {
            self.concert_resume_after = Some(prelude.latest().saturating_add(CONCERT_STEADY_TICKS));
        }
        if self.concert_audio
            && self.startup_replaying
            && self.es.origin.is_some()
            && self.es.muxer().is_some_and(Muxer::has_content)
        {
            // The promoted IDR and its AAC already belong to the live
            // programme. A gap before the next picture only revokes
            // queued successors. Keep the admitted run and its clock.
            self.restart_startup();
            self.startup_replaying = false;
            self.startup_has_successor = false;
            self.startup_now = None;
            if let Some(muxer) = self.es.muxer_mut() {
                muxer.hold_next_gap();
            }
        } else {
            self.discard_startup_catchup(now);
        }
    }

    /// A recoverable video failure must not revoke accepted AAC. Explicit
    /// sender cuts and terminal input refusals use the discard path instead.
    fn recover_or_interrupt_startup(&mut self, now: SystemTime) -> Result<(), IngestError> {
        if self.can_recover_concert_startup() {
            self.recover_concert_startup(now)?;
        } else {
            self.interrupt_video_startup(now);
        }
        Ok(())
    }

    fn discard_startup_catchup(&mut self, now: SystemTime) {
        self.restart_startup();
        if self.startup_replaying {
            if let Some(muxer) = self.es.muxer_mut() {
                self.pending.merge(muxer.interrupt(now));
            }
            if self.es.muxer().is_some_and(|m| !m.has_content()) {
                self.startup_displaced = self.startup_received;
                self.es.muxer = None;
            }
            self.es.origin = None;
        }
        self.startup_replaying = false;
        self.startup_has_successor = false;
        self.startup_now = None;
    }

    fn replay_startup_video(&mut self) -> Result<(), IngestError> {
        while let Some(frame) = self.startup.front() {
            let ready = self
                .es
                .origin
                .zip(self.es.muxer())
                .is_some_and(|(origin, muxer)| {
                    frame
                        .dts
                        .checked_sub(origin)
                        .is_some_and(|at| muxer.startup_video_replayable(at))
                });
            if !ready {
                break;
            }
            let frame = self.startup.pop_front().expect("checked replay head");
            self.startup_bytes -= startup_au_bytes(&frame.au);
            if self.breaks_concert_startup(frame.dts, &frame.au) {
                // The AAC successor may have arrived after this IDR.
                // Recover at replay time as well as at original receipt.
                // The bounded suffix belongs to the new picture, not to
                // the unpublished GOP we are about to release.
                let suffix = std::mem::take(&mut self.startup);
                self.recover_concert_startup(frame.now)?;
                if frame.au.idr && self.concert_picture_deferred != Some(true) {
                    for next in std::iter::once(frame).chain(suffix) {
                        let update = self.startup_video(next.dts, next.pts, next.au, next.now)?;
                        self.pending.merge(update);
                    }
                }
                return Ok(());
            }
            let picture = !frame.au.data.is_empty();
            match self.es.video(frame.dts, frame.pts, frame.au, frame.now) {
                Ok(update) => self.pending.merge(update),
                Err(error) => return Err(self.refuse_startup(error)),
            }
            if self.note_concert_break() {
                return Ok(());
            }
            self.startup_has_successor |= picture;
        }
        if self.startup.is_empty() && self.startup_has_successor {
            self.startup_replaying = false;
            self.startup_now = None;
        }
        Ok(())
    }

    fn startup_video(
        &mut self,
        dts: i64,
        pts: i64,
        mut au: codec::AccessUnit,
        now: SystemTime,
    ) -> Result<Update, IngestError> {
        if !self.waiting_for_startup_audio()
            && !self.startup_replaying
            && self.prelude.is_none()
            && !self.waiting_keyframe
        {
            return self.es.video(dts, pts, au, now);
        }
        if (self.es.origin.is_none() || self.waiting_for_concert_audio())
            && !self.startup.is_empty()
            && (au
                .sps
                .as_ref()
                .is_some_and(|sps| Some(sps) != self.es.sps.as_ref())
                || au
                    .pps
                    .as_ref()
                    .is_some_and(|pps| Some(pps) != self.es.pps.as_ref()))
        {
            // Nothing has been initialised yet. Discard the old GOP rather
            // than disconnecting an encoder that supplies new parameters.
            // A complete IDR with supported parameters can start over now;
            // other AUs only update bounded parameters and await that IDR.
            self.restart_startup();
        }
        // During replay the current muxer's parameters still belong to
        // the queue head. Charge future parameter sets to their own AUs
        // and apply them in decode order, including parameter-only AUs.
        let queued_sets = self.concert_audio && self.startup_replaying;
        let (sps, pps) = if queued_sets {
            (self.es.sps.as_ref(), self.es.pps.as_ref())
        } else {
            (
                au.sps.as_ref().or(self.es.sps.as_ref()),
                au.pps.as_ref().or(self.es.pps.as_ref()),
            )
        };
        let parameter_bytes = sps
            .map_or(0, Vec::capacity)
            .checked_add(pps.map_or(0, Vec::capacity));
        let Some(parameter_bytes) = parameter_bytes.filter(|n| *n <= self.startup_limits.bytes)
        else {
            self.recover_or_interrupt_startup(now)?;
            self.es.sps = None;
            self.es.pps = None;
            return Ok(Update::default());
        };
        if !queued_sets {
            self.es.parameter_sets(au.sps.take(), au.pps.take());
        }
        if au.data.is_empty() && au.sps.is_none() && au.pps.is_none() {
            return Ok(Update::default());
        }
        if self.startup.is_empty() && (self.es.origin.is_none() || self.waiting_keyframe) {
            if !au.idr {
                return Ok(Update::default());
            }
            let (Some(sps), Some(pps)) = (&self.es.sps, &self.es.pps) else {
                return Ok(Update::default());
            };
            if H264Config::new(sps, pps).is_none() {
                return Ok(Update::default());
            }
            if self.es.origin.is_none() {
                self.waiting_keyframe = false;
            }
        }
        let span_exceeded =
            if let (Some(first), Some(last)) = (self.startup.front(), self.startup.back()) {
                if dts < last.dts {
                    return Err(self.refuse_startup(IngestError::InvalidTimestamp));
                }
                dts.checked_sub(first.dts)
                    .is_none_or(|span| span > self.startup_limits.ticks)
            } else {
                false
            };
        let bytes = self.startup_bytes.checked_add(startup_au_bytes(&au));
        if span_exceeded
            || self.startup.len() >= self.startup_limits.aus
            || bytes
                .and_then(|n| n.checked_add(parameter_bytes))
                .is_none_or(|n| n > self.startup_limits.bytes)
        {
            // This optional prefix queue is not the transport/PES budget.
            // Late AAC can still recover at a valid IDR without disconnecting.
            self.recover_or_interrupt_startup(now)?;
            if au.idr
                && self.startup_limits.aus != 0
                && startup_au_bytes(&au)
                    .checked_add(parameter_bytes)
                    .is_some_and(|n| n <= self.startup_limits.bytes)
            {
                // One bounded retry: an empty queue and a fitting single IDR
                // cannot hit the count, span or byte condition again.
                return self.startup_video(dts, pts, au, now);
            }
            return Ok(Update::default());
        }
        self.startup_bytes = bytes.expect("checked startup byte sum");
        self.startup.push_back(StartupVideo { dts, pts, au, now });
        if self.startup_replaying {
            self.replay_startup_video()?;
        }
        Ok(Update::default())
    }

    #[cfg(test)]
    fn release_startup_video(&mut self) -> Result<(), IngestError> {
        while let Some(frame) = self.startup.pop_front() {
            self.startup_bytes -= startup_au_bytes(&frame.au);
            match self.es.video(frame.dts, frame.pts, frame.au, frame.now) {
                Ok(update) => self.pending.merge(update),
                Err(error) => return Err(self.refuse_startup(error)),
            }
        }
        self.startup = VecDeque::new();
        Ok(())
    }

    fn startup_audio(&mut self, config: AacConfig) -> Result<(), IngestError> {
        // Match the muxer's supported AAC-LC profile before constructing an
        // immutable A/V init from a held IDR. This is configuration policy,
        // not another ADTS parser.
        if config.object_type != 2
            || !(1..=2).contains(&config.channels)
            || config.sample_rate > u32::from(u16::MAX)
            || AacConfig::from_audio_specific_config(&config.audio_specific_config())
                != Some(config)
        {
            return Err(self.refuse_startup(IngestError::InvalidAudio));
        }
        self.es.audio_config(config);
        if let Some(frame) = self.startup.pop_front() {
            self.startup_replaying = true;
            self.startup_has_successor = false;
            self.startup_now = Some(frame.now);
            self.startup_bytes -= startup_au_bytes(&frame.au);
            match self.es.video(frame.dts, frame.pts, frame.au, frame.now) {
                Ok(update) => self.pending.merge(update),
                Err(error) => return Err(self.refuse_startup(error)),
            }
            if let Some(muxer) = self.es.muxer_mut() {
                if self.concert_audio {
                    muxer.enable_concert_audio();
                }
                // The immutable A/V config and one real IDR are known. Open
                // metadata only, so AAC can precede replayed video cuts. No
                // duration or servable part is produced by this preparation.
                muxer.prepare_startup_audio(frame.now);
            }
        }
        Ok(())
    }

    fn release_failed_input(&mut self) {
        // Dropping the reader releases ALL private upstream PES Vecs at once,
        // including previously advertised bounded reservations on other PIDs.
        self.discard_early_audio();
        self.pes = None;
        let mut input = self.input.lock().expect("input lock is private to ingest");
        input.buf = Vec::new();
        input.start = 0;
        input.starved = false;
    }

    fn drain(&mut self, now: SystemTime, terminal: bool) -> Result<(), IngestError> {
        // transport_gap has no Update return. Repack the damaged GOP here
        // so any newly sealed parts wake readers on this push or EOF.
        if self.waiting_keyframe {
            self.recover_concert_startup(now)?;
        }
        loop {
            match self
                .pes
                .as_mut()
                .expect("PES reader restored after reset")
                .read_pes_packet()
            {
                Ok(Some(pes)) => {
                    if terminal {
                        let feed = self
                            .pes
                            .as_ref()
                            .expect("PES reader present")
                            .ts_packet_reader();
                        // ReadPesPacket has now reached real EOF. All pending
                        // returns, including unbounded video, need validation.
                        let ended = feed.input.lock().map(|i| i.ended).unwrap_or(true);
                        if ended && !feed.terminal_aac(&pes) {
                            self.pending.media_loss |= (0xc0..=0xdf)
                                .contains(&pes.header.stream_id.as_u8())
                                && feed
                                    .boundaries
                                    .values()
                                    .any(|b| b.header == pes.header && b.expected.is_some());
                            continue;
                        }
                        if ended && !complete_adts(&pes.data) {
                            // Keep any individually validated AAC prefix, but
                            // never call a malformed/truncated ADTS tail clean.
                            self.pending.media_loss = true;
                        }
                        if ended && pes.header.pts.is_none() {
                            self.pending.media_loss = true;
                            continue;
                        }
                    }
                    self.on_pes(pes, now)?;
                }
                Ok(None) => break,
                Err(_) => {
                    let limited = self.input.lock().map(|i| i.limit_exceeded).unwrap_or(false);
                    if limited {
                        if self.startup_replaying {
                            self.discard_startup_catchup(now);
                        }
                        self.release_failed_input();
                        return Err(IngestError::InputLimitExceeded);
                    }
                    let (reset, cut) = self
                        .input
                        .lock()
                        .map(|mut input| {
                            (
                                std::mem::take(&mut input.reset_pes),
                                std::mem::take(&mut input.clock_cut),
                            )
                        })
                        .unwrap_or_default();
                    if reset {
                        if !cut {
                            self.quarantine_concert_lead();
                            self.recover_concert_startup(now)?;
                        }
                        if self.waiting_for_startup_audio()
                            || self.startup_replaying
                            || self.waiting_for_concert_audio()
                            || self.prelude.is_some()
                        {
                            self.interrupt_video_startup(now);
                        }
                        let mut feed = self
                            .pes
                            .take()
                            .expect("PES reader present")
                            .into_ts_packet_reader();
                        feed.boundaries.clear();
                        feed.pending_bytes = 0;
                        self.pes = Some(PesPacketReader::new(feed));
                        self.waiting_keyframe = true;
                        if cut {
                            // An explicit sender cut revokes both the held
                            // picture and permission to bridge prior AAC.
                            self.lead_needs_successor = false;
                            self.last_concert_fallback = None;
                            self.concert_resume_after = None;
                            self.discard_early_audio();
                            if let Some(prelude) = self.prelude.take() {
                                self.commit_prelude_audio(prelude, now)?;
                            }
                            if let Some(muxer) = self.es.muxer_mut() {
                                self.pending.merge(muxer.interrupt(now));
                            }
                            self.es.origin = None;
                            self.es.sps = None;
                            self.es.pps = None;
                            if self.preserve_lead && self.es.declared == Some(TrackSet::AudioVideo)
                            {
                                // A video-first restart must establish a new
                                // AAC config and open its part before AU one.
                                self.es.audio = None;
                            }
                            self.pending.media_loss = true;
                        } else {
                            if !self.lead_needs_successor {
                                self.discard_early_audio();
                            }
                            if let Some(muxer) = self.es.muxer_mut() {
                                muxer.hold_next_gap();
                            }
                        }
                        continue;
                    }
                    let starved = self.input.lock().map(|i| i.starved).unwrap_or(true);
                    if starved {
                        break;
                    }
                    if terminal && self.trim_audio_tail && self.truncated_audio_tail() {
                        // After real EOF only the PES reader's end check can
                        // fail: one PID's final bounded PES was cut short.
                        self.trimmed_audio_tail = true;
                        continue;
                    }
                    // The rest of a damaged picture can arrive as several
                    // orphaned continuations. Only a validated, contiguous
                    // AAC successor can release a quarantined prefix.
                    self.quarantine_concert_lead();
                    if !self.lead_needs_successor {
                        self.discard_early_audio();
                    }
                    if self.waiting_for_startup_audio()
                        || self.startup_replaying
                        || self.waiting_for_concert_audio()
                        || self.prelude.is_some()
                    {
                        self.recover_or_interrupt_startup(now)?;
                    }
                    if let Ok(mut input) = self.input.lock() {
                        input.dropped += 1;
                    }
                }
            }
        }
        Ok(())
    }

    fn program(&self) -> Program {
        self.input.lock().map(|i| i.program).unwrap_or_default()
    }

    /// Input has ended and every bounded PES still short of its advertised
    /// length is audio. Completed PES leave the boundary table, so these are
    /// exactly the packets the PES reader rejects at EOF.
    fn truncated_audio_tail(&self) -> bool {
        let Some(feed) = self.pes.as_ref().map(PesPacketReader::ts_packet_reader) else {
            return false;
        };
        let ended = feed.input.lock().map(|i| i.ended).unwrap_or(false);
        let mut incomplete = feed
            .boundaries
            .values()
            .filter(|b| b.expected.is_some_and(|n| b.received < n))
            .peekable();
        ended
            && incomplete.peek().is_some()
            && incomplete.all(|b| (0xc0..=0xdf).contains(&b.header.stream_id.as_u8()))
    }

    fn on_pes(
        &mut self,
        pes: mpeg2ts::pes::PesPacket<Vec<u8>>,
        now: SystemTime,
    ) -> Result<(), IngestError> {
        let id = pes.header.stream_id.as_u8();
        let Some(pts) = pes.header.pts.map(|t| t.as_u64()) else {
            return Ok(());
        };
        match id {
            0xE0..=0xEF => self.on_video(pts, pes.header.dts.map(|t| t.as_u64()), &pes.data, now),
            0xC0..=0xDF => self.on_audio(pts, &pes.data, now),
            _ => Ok(()),
        }
    }

    fn on_video(
        &mut self,
        pts_raw: u64,
        dts_raw: Option<u64>,
        data: &[u8],
        now: SystemTime,
    ) -> Result<(), IngestError> {
        let program = self.program();
        if program.other_video {
            return Err(IngestError::UnsupportedVideo);
        }
        self.declare_program(program, now)?;
        self.es.set_expect_audio(program.aac);
        let dts_raw = dts_raw.unwrap_or(pts_raw);
        let dts = self.clock.unwrap(dts_raw);
        let pts = dts + signed_delta(pts_raw, dts_raw);
        let au = codec::access_unit(data);
        if self.breaks_concert_startup(dts, &au) {
            // A jump or a new codec epoch would discard the incomplete
            // first segment. Move its sound onto its own clock first.
            self.recover_concert_startup(now)?;
        }
        if au.idr
            && self.waiting_keyframe
            && self.concert_audio
            && self
                .es
                .origin
                .zip(self.es.muxer())
                .is_some_and(|(origin, m)| m.stale_concert_idr(dts.saturating_sub(origin)))
        {
            // Sealed sound cannot be moved. Stay in the hold until
            // another complete keyframe reaches the live audio clock.
            self.pending.media_loss = true;
            return Ok(());
        }
        if au.idr
            && (self.concert_picture_deferred == Some(true)
                || (self.prelude.is_some()
                    && self.concert_resume_after.is_some_and(|until| dts < until)))
        {
            return Ok(());
        }
        let queued = self.waiting_for_concert_audio();
        if self.waiting_keyframe && !au.idr && !queued {
            if self.prelude.is_some()
                && !au.data.is_empty()
                && let Some(muxer) = self.es.muxer_mut()
            {
                muxer.observe_concert_picture(dts, au.data.len());
            }
            return Ok(());
        }
        self.waiting_keyframe = queued
            || (self.concert_audio
                && self.waiting_keyframe
                && self
                    .es
                    .origin
                    .zip(self.es.muxer())
                    .is_some_and(|(origin, m)| {
                        m.wait_for_concert_audio(dts.saturating_sub(origin))
                    }));
        let up = self.startup_video(dts, pts, au, now)?;
        if up.media_loss
            && self.early_audio.is_empty()
            && !self.startup_reported
            && self
                .es
                .muxer()
                .is_some_and(|m| !m.has_content() && m.audio_units().1 == 0)
        {
            self.startup_displaced = self.startup_received;
        }
        self.pending.merge(up);
        if self.concert_audio
            && let Some(muxer) = self.es.muxer_mut()
        {
            muxer.enable_concert_audio();
            self.note_concert_break();
        }
        if let (Some(origin), Some(&(last, _))) = (self.es.origin, self.early_audio.back()) {
            if last >= origin {
                self.admit_early_audio(now)?;
            } else {
                while self
                    .early_audio
                    .front()
                    .is_some_and(|(at, _)| dts.saturating_sub(*at) > STARTUP_AUDIO_TICKS)
                {
                    self.displace_oldest();
                }
                // A real IDR and its track configuration are known, even
                // when all pre-roll is stale. Its first positive AAC must
                // have a part to join before the next picture arrives.
                if let Some(muxer) = self.es.muxer_mut() {
                    muxer.prepare_startup_audio(now);
                }
                // The one-IDR resource bound applies even if no negative
                // timestamp survived eviction.
                if !self.startup_replaying && self.es.muxer().is_some() {
                    self.startup_replaying = true;
                    self.startup_has_successor = false;
                    self.startup_now = Some(now);
                }
            }
        }
        Ok(())
    }

    fn displace_oldest(&mut self) -> usize {
        let (at, data) = self.early_audio.pop_front().expect("retained prefix");
        // Only the retained pre-gap packets need a precise successor.
        // Once the last one is stale, later sound stands on its own.
        if self.early_audio.is_empty() {
            self.lead_needs_successor = false;
        }
        self.startup_displaced.add(at, data.len());
        self.pending.media_loss = true;
        data.len()
    }

    fn discard_early_audio(&mut self) {
        while !self.early_audio.is_empty() {
            self.displace_oldest();
        }
    }

    // Report once when the first segment is servable or input ends.
    // If no timeline ever became publishable, none of its staged AUs
    // survived. No payload, key or URL is included in the diagnostic.
    fn report_startup(&mut self, terminal: bool) {
        if self.startup_reported || !self.preserve_lead {
            return;
        }
        if !self.es.muxer().is_some_and(Muxer::has_content) {
            if !terminal {
                return;
            }
            self.startup_displaced = self.startup_received;
        }
        self.startup_reported = true;
        let lost = self.startup_displaced;
        if lost.packets != 0 {
            self.pending.media_loss = true;
            tracing::warn!(
                displaced_aac = lost.packets,
                displaced_bytes = lost.bytes,
                first_pts_90k = lost.first,
                last_pts_90k = lost.last,
                "complete AAC displaced before the first TS segment"
            );
        }
    }

    fn contiguous_early_audio(&self, at: i64, config: AacConfig) -> bool {
        self.early_audio
            .back()
            .is_none_or(|(prior, _)| self.adjacent(*prior, at, config))
    }

    fn adjacent(&self, prior: i64, at: i64, config: AacConfig) -> bool {
        let rate = i64::from(config.sample_rate.max(1));
        let ticks = i64::from(AAC_FRAME_SAMPLES) * 90_000;
        let lo = ticks / rate;
        let hi = (ticks + rate - 1) / rate;
        // The concert encoder can have millisecond timestamps. A prefix
        // quarantined by a transport gap still needs a precise successor.
        let slack = if self.concert_audio && !self.lead_needs_successor {
            180
        } else {
            1
        };
        (lo - slack..=hi + slack).contains(&at.saturating_sub(prior))
    }

    fn queue_early_audio(&mut self, at: i64, config: AacConfig, payload: &[u8]) {
        if !self.contiguous_early_audio(at, config) {
            self.pending.media_loss = true;
            self.discard_early_audio();
        }
        self.lead_needs_successor = false;
        if payload.len() > STARTUP_AUDIO_BYTES {
            self.pending.media_loss = true;
            self.discard_early_audio();
            self.startup_displaced.add(at, payload.len());
            return;
        }
        let mut bytes =
            payload.len() + self.early_audio.iter().map(|(_, p)| p.len()).sum::<usize>();
        while self.early_audio.len() >= STARTUP_AUDIO_FRAMES
            || bytes > STARTUP_AUDIO_BYTES
            || self
                .early_audio
                .front()
                .is_some_and(|(first, _)| at.saturating_sub(*first) > STARTUP_AUDIO_TICKS)
        {
            bytes -= self.displace_oldest();
        }
        self.early_audio
            .push_back((at, Bytes::copy_from_slice(payload)));
    }

    fn admit_early_audio(&mut self, now: SystemTime) -> Result<(), IngestError> {
        if std::mem::take(&mut self.lead_needs_successor) {
            self.pending.media_loss = true;
            self.discard_early_audio();
        }
        let transport_loss = self.dropped_packets() != 0;
        if let (Some(origin), Some(muxer)) = (self.es.origin, self.es.muxer_mut()) {
            // Only the prefix preceding the picture changes its start.
            // Later packets in the same PES can extend past the lead window.
            let split = self.early_audio.partition_point(|(at, _)| *at < origin);
            let later = self.early_audio.split_off(split);
            if !self.early_audio.is_empty() {
                if transport_loss {
                    muxer.prepend_after_loss(origin, &mut self.early_audio, now)?;
                } else {
                    muxer.prepend_startup_audio(origin, &mut self.early_audio, now)?;
                }
            }
            muxer.prepare_startup_audio(now);
            for (at, data) in later {
                let relative = at
                    .checked_sub(origin)
                    .ok_or(IngestError::InvalidTimestamp)?;
                if relative > STARTUP_AUDIO_TICKS {
                    self.pending.media_loss = true;
                    self.startup_displaced.add(at, data.len());
                    continue;
                }
                muxer.push_audio(relative, data)?;
            }
            if !muxer.has_content() && !self.startup_replaying {
                self.startup_replaying = true;
                self.startup_has_successor = false;
                self.startup_now = Some(now);
            }
            self.pending.media_loss |= !self.early_audio.is_empty();
            self.discard_early_audio();
        }
        Ok(())
    }

    fn can_recover_concert_startup(&self) -> bool {
        self.concert_audio
            && !self.lead_needs_successor
            && self.es.origin.is_some()
            && self.es.muxer().is_some_and(|m| {
                m.can_recover_concert_startup()
                    && (m.audio_units().1 != 0 || !self.early_audio.is_empty())
            })
    }

    fn breaks_concert_startup(&self, dts: i64, au: &codec::AccessUnit) -> bool {
        if !self.can_recover_concert_startup() {
            return false;
        }
        let muxer = self.es.muxer().expect("unpublished mixed programme");
        let origin = self.es.origin.expect("unpublished mixed programme");
        if muxer.concert_startup_break(dts.saturating_sub(origin)) {
            return true;
        }
        // Match EsIngest::change_parameter_sets. The IDR may repeat
        // neither, one or both parameter sets supplied by earlier AUs.
        let (Some(current), Some(sps), Some(pps)) = (
            muxer.video(),
            au.sps.as_ref().or(self.es.sps.as_ref()),
            au.pps.as_ref().or(self.es.pps.as_ref()),
        ) else {
            return false;
        };
        au.idr && !same_parameter_sets(current, sps, pps) && H264Config::new(sps, pps).is_some()
    }

    fn quarantine_concert_lead(&mut self) {
        if self.concert_audio
            && self.es.origin.is_some()
            && !self.early_audio.is_empty()
            && self
                .es
                .muxer()
                .is_some_and(|m| m.can_recover_concert_startup() && m.audio_units().1 == 0)
        {
            // A second failure can revoke an intervening IDR. It must
            // never act as proof of continuity for the original lead.
            self.detach_concert_startup();
        }
        // Both a transport notification and an internal PES failure can
        // arrive while the initial IDR is only partly assembled.
        self.lead_needs_successor = self.concert_audio
            && self.es.origin.is_none()
            && self.es.muxer().is_none_or(|m| !m.has_content())
            && !self.early_audio.is_empty();
    }

    fn detach_concert_startup(&mut self) -> Muxer {
        let muxer = self.es.take_muxer().expect("unpublished mixed programme");
        let prefix = std::mem::take(&mut self.early_audio);
        self.restart_startup();
        self.early_audio = prefix;
        self.startup_replaying = false;
        self.startup_has_successor = false;
        self.startup_now = None;
        muxer
    }

    fn recover_concert_startup(&mut self, now: SystemTime) -> Result<(), IngestError> {
        if !self.can_recover_concert_startup() {
            return Ok(());
        }
        let origin = self.es.origin.expect("unpublished mixed programme");
        let muxer = self.detach_concert_startup();
        let lead = std::mem::take(&mut self.early_audio);
        self.start_audio_epoch_from(lead.into_iter().chain(muxer.into_startup_aac(origin)), now)
    }

    fn can_start_audio_epoch(&self) -> bool {
        self.concert_audio
            && self.es.declared == Some(TrackSet::AudioVideo)
            && self.es.origin.is_none()
            && self.prelude.is_none()
            && self.es.muxer().is_none_or(|m| {
                self.es
                    .known_audio()
                    .is_some_and(|a| m.can_begin_concert_audio(a))
            })
            && !self.early_audio.is_empty()
    }

    /// Only on an explicit concert request. No video is invented and no
    /// topology is inferred from an empty queue. The PMT must declare both
    /// tracks. Resume video by the existing codec epoch transition.
    fn start_audio_epoch(&mut self, now: SystemTime) -> Result<(), IngestError> {
        let frames = std::mem::take(&mut self.early_audio);
        self.start_audio_epoch_from(frames.into_iter(), now)
    }

    fn start_audio_epoch_from(
        &mut self,
        mut frames: impl DoubleEndedIterator<Item = (i64, Bytes)>,
        now: SystemTime,
    ) -> Result<(), IngestError> {
        let pending = frames.next_back().expect("verified pre-roll");
        let mut frames = frames.peekable();
        let last = pending.0;
        let origin = frames.peek().map_or(last, |p| p.0);
        let audio = self.es.audio;
        if let Some(muxer) = self.es.muxer_mut() {
            if muxer.video().is_some() || muxer.audio_config().copied() != audio {
                let mut update = muxer.reconfigure_with_audio(None, audio, now)?;
                update.restarted = true;
                self.pending.merge(update);
                self.concert_picture_deferred = self.concert_picture_deferred.map(|_| true);
            }
        } else {
            let mut muxer = self.es.pooled(Muxer::with_audio_config(
                self.es.cfg,
                None,
                self.es.audio,
                self.es.fragment_quota.clone(),
            )?);
            muxer.enable_concert_audio();
            self.es.muxer = Some(muxer);
        }
        let mut prelude = AudioPrelude {
            origin,
            pending: VecDeque::new(),
        };
        for (at, data) in frames.chain(std::iter::once(pending)) {
            self.queue_prelude_audio(&mut prelude, at, data, now)?;
        }
        self.prelude = Some(prelude);
        self.lead_needs_successor = false;
        self.waiting_keyframe = true;
        tracing::info!("starting concert AAC while waiting for a decodable picture");
        Ok(())
    }

    fn queue_prelude_audio(
        &mut self,
        prelude: &mut AudioPrelude,
        at: i64,
        data: Bytes,
        now: SystemTime,
    ) -> Result<(), IngestError> {
        let mut bytes = prelude.pending.iter().map(|p| p.1.len()).sum::<usize>() + data.len();
        while prelude.pending.front().is_some_and(|(first, _)| {
            at.saturating_sub(*first) > CONCERT_LOOKAHEAD
                || prelude.pending.len() >= STARTUP_AUDIO_FRAMES - 1
                // Reserve the next maximum ADTS payload before promotion.
                || bytes > STARTUP_AUDIO_BYTES - 8192
        }) {
            let packet = prelude.pending.pop_front().expect("bounded AAC lookahead");
            bytes -= packet.1.len();
            self.commit_prelude_packet(prelude.origin, packet, at, now)?;
        }
        prelude.pending.push_back((at, data));
        Ok(())
    }

    fn commit_prelude_packet(
        &mut self,
        origin: i64,
        packet: (i64, Bytes),
        latest: i64,
        now: SystemTime,
    ) -> Result<(), IngestError> {
        let (at, data) = packet;
        let relative = at
            .checked_sub(origin)
            .ok_or(IngestError::InvalidTimestamp)?;
        let muxer = self.es.muxer_mut().ok_or(IngestError::InvalidTracks)?;
        let age = std::time::Duration::from_millis(latest.saturating_sub(at).max(0) as u64 / 90);
        let wall = now.checked_sub(age).unwrap_or(now);
        self.pending
            .merge(muxer.push_audio_at(relative, data, wall)?);
        Ok(())
    }

    fn commit_prelude_audio(
        &mut self,
        prelude: AudioPrelude,
        now: SystemTime,
    ) -> Result<(), IngestError> {
        let last = prelude.latest();
        for packet in prelude.pending {
            self.commit_prelude_packet(prelude.origin, packet, last, now)?;
        }
        Ok(())
    }

    /// Returns true if this AU still belongs to the AAC-only epoch.
    fn concert_startup_audio(
        &mut self,
        at: i64,
        config: AacConfig,
        data: &[u8],
        now: SystemTime,
    ) -> Result<bool, IngestError> {
        if self.waiting_keyframe
            && self.es.known_audio() == Some(config)
            && let Some(origin) = self.es.origin
            && let Some(muxer) = self.es.muxer_mut()
            && let Some(reason) = muxer.concert_fallback(at.saturating_sub(origin))
        {
            let mut update = muxer.reconfigure_tracks(None, Some(config), now)?;
            update.restarted = true;
            update.media_loss |= reason == ConcertFallback::AudioGap;
            self.pending.merge(update);
            self.concert_picture_deferred = self.concert_picture_deferred.map(|_| true);
            if self.waiting_for_concert_audio() {
                // This IDR belonged to the old layout. A fresh promotion
                // requires the new AAC clock and available recording credit.
                self.restart_startup();
            }
            self.es.origin = None;
            // A second outage within two refill periods can spend a
            // recording's whole burst if each IDR starts another file.
            // Keep AAC moving until the transport is stable again.
            self.concert_resume_after = self
                .last_concert_fallback
                .filter(|last| (0..CONCERT_REPEAT_TICKS).contains(&at.saturating_sub(*last)))
                .map(|_| at.saturating_add(CONCERT_STEADY_TICKS));
            self.last_concert_fallback = Some(at);
            self.prelude = Some(AudioPrelude {
                origin: at,
                pending: VecDeque::from([(at, Bytes::copy_from_slice(data))]),
            });
            return Ok(true);
        }
        if self.can_start_audio_epoch()
            && self.es.known_audio() == Some(config)
            && self.contiguous_early_audio(at, config)
            && self.early_audio.front().is_some_and(|(first, _)| {
                at.saturating_sub(*first) >= CONCERT_LOOKAHEAD
                    || self.early_audio.iter().map(|(_, p)| p.len()).sum::<usize>() + data.len()
                        > STARTUP_AUDIO_BYTES - 8192
            })
        {
            self.start_audio_epoch(now)?;
        }
        let Some(prelude) = self.prelude.as_ref() else {
            return Ok(false);
        };
        if self.es.known_audio() != Some(config) {
            return Err(IngestError::InvalidAudio);
        }
        let previous = prelude.latest();
        let mut prelude = self.prelude.take().expect("active audio epoch");
        if at < previous {
            // End the old run before accepting a reset input clock.
            self.last_concert_fallback = None;
            self.concert_resume_after = None;
            self.restart_startup();
            self.commit_prelude_audio(prelude, now)?;
            let muxer = self.es.muxer_mut().ok_or(IngestError::InvalidTracks)?;
            self.pending.merge(muxer.interrupt(now));
            prelude = AudioPrelude {
                origin: at,
                pending: VecDeque::new(),
            };
        } else if !self.adjacent(previous, at, config) {
            self.pending.media_loss = true;
            if self.concert_resume_after.is_some() {
                // An IDR queued during the previous clear interval no
                // longer proves a stable return on this AAC clock.
                self.restart_startup();
                self.concert_resume_after = Some(at.saturating_add(CONCERT_STEADY_TICKS));
            }
        }
        if self
            .startup
            .front()
            .is_some_and(|idr| prelude.pending.front().is_some_and(|p| idr.dts < p.0))
        {
            // This IDR precedes AAC that has already been committed.
            self.restart_startup();
        }
        if let Some(frame) = self.startup.front().filter(|idr| at >= idr.dts) {
            let mut split = prelude.pending.partition_point(|p| p.0 < frame.dts);
            // Keep the one sample straddling the keyframe and all
            // subsequent complete packets with the new A/V clock.
            if split > 0 && at > frame.dts {
                let last = prelude.pending[split - 1].0;
                let next = prelude.pending.get(split).map_or(at, |p| p.0);
                if next > frame.dts && self.adjacent(last, next, config) {
                    split -= 1;
                }
            }
            self.early_audio = prelude.pending.split_off(split);
            self.commit_prelude_audio(prelude, now)?;
            self.startup_audio(config)?;
            self.concert_resume_after = None;
            return Ok(false);
        }
        self.queue_prelude_audio(&mut prelude, at, Bytes::copy_from_slice(data), now)?;
        self.prelude = Some(prelude);
        Ok(true)
    }

    fn declare_program(&mut self, program: Program, now: SystemTime) -> Result<(), IngestError> {
        if !program.seen {
            return Ok(());
        }
        if program.other_video {
            return Err(IngestError::UnsupportedVideo);
        }
        let tracks = match (program.h264, program.aac) {
            (true, true) => TrackSet::AudioVideo,
            (true, false) => TrackSet::VideoOnly,
            (false, true) => TrackSet::AudioOnly,
            (false, false) => return Err(IngestError::InvalidTracks),
        };
        self.pending.merge(self.es.declare_tracks(tracks, now)?);
        Ok(())
    }

    fn on_audio(&mut self, pts_raw: u64, data: &[u8], now: SystemTime) -> Result<(), IngestError> {
        self.declare_program(self.program(), now)?;
        let pts = self.clock.unwrap(pts_raw);
        let mut touched_startup = self.startup_replaying;
        let result = (|| {
            let mut elapsed_samples = 0i64;
            for (config, payload) in codec::adts_frames(data) {
                if self.concert_audio && payload.is_empty() {
                    self.pending.media_loss = true;
                    continue;
                }
                if self.waiting_for_startup_audio() {
                    self.startup_audio(config)?;
                    touched_startup |= self.startup_replaying;
                }
                let offset =
                    i128::from(elapsed_samples) * 90_000 / i128::from(config.sample_rate.max(1));
                let timestamp = pts
                    .checked_add(i64::try_from(offset).map_err(|_| IngestError::InvalidTimestamp)?)
                    .ok_or(IngestError::InvalidTimestamp)?;
                elapsed_samples += i64::from(AAC_FRAME_SAMPLES);
                if self.preserve_lead
                    && !self.startup_reported
                    && self.es.declared == Some(TrackSet::AudioVideo)
                {
                    self.startup_received.add(timestamp, payload.len());
                }
                if self.concert_audio
                    && self.concert_startup_audio(timestamp, config, payload, now)?
                {
                    continue;
                }
                touched_startup |= self.startup_replaying;
                if self.startup_replaying {
                    if self.es.known_audio() != Some(config) {
                        return Err(IngestError::InvalidAudio);
                    }
                    // Reserve the successor and all retained prefix bytes
                    // before admitting a lead or moving the video clock.
                    let fits =
                        self.es
                            .origin
                            .zip(self.es.muxer())
                            .is_some_and(|(origin, muxer)| {
                                timestamp.checked_sub(origin).is_some_and(|relative| {
                                    let (bytes, frames) =
                                        muxer.startup_audio_projection(relative, payload.len());
                                    let prefix = self
                                        .early_audio
                                        .iter()
                                        .map(|(_, data)| data.len())
                                        .sum::<usize>();
                                    bytes.saturating_add(prefix) <= STARTUP_AUDIO_BYTES
                                        && frames.saturating_add(self.early_audio.len())
                                            <= STARTUP_AUDIO_FRAMES
                                })
                            });
                    if !fits {
                        self.recover_or_interrupt_startup(now)?;
                        if self.prelude.is_some()
                            && self.concert_startup_audio(timestamp, config, payload, now)?
                        {
                            continue;
                        }
                        if self.es.origin.is_none() {
                            continue;
                        }
                    }
                    if !self.early_audio.is_empty()
                        && self.es.origin.is_some_and(|origin| timestamp >= origin)
                    {
                        let contiguous = self.contiguous_early_audio(timestamp, config);
                        self.pending.media_loss |= !contiguous;
                        if contiguous {
                            self.lead_needs_successor = false;
                        }
                        self.admit_early_audio(now)?;
                    }
                }
                // A bounded PES can arrive before the IDR, or the first
                // packet may start just ahead of an IDR held for its AAC
                // configuration. Preserve either order on the same clock.
                if self.preserve_lead
                    && self.es.declared == Some(TrackSet::AudioVideo)
                    && self.es.origin.is_none()
                {
                    if self.es.known_audio().is_some_and(|old| old != config) {
                        // The first ASC is immutable. Never stage a new
                        // format under the previous initialisation.
                        return Err(self.refuse_startup(IngestError::InvalidAudio));
                    }
                    self.es.audio_at(timestamp, config, &[], now)?;
                    self.queue_early_audio(timestamp, config, payload);
                } else if self.preserve_lead
                    && self.startup_replaying
                    && self.es.origin.is_some_and(|origin| timestamp < origin)
                {
                    // A full second of held video leaves no prefix budget.
                    // Report that packet rather than losing the entire GOP
                    // when the bounded catch-up audio reaches the last AU.
                    if self.es.known_audio() != Some(config) {
                        return Err(IngestError::InvalidAudio);
                    }
                    if self.startup.back().is_some_and(|frame| {
                        frame.dts.saturating_sub(timestamp) > STARTUP_AUDIO_TICKS
                    }) || self.es.muxer().is_some_and(|m| m.audio_units().1 != 0)
                    {
                        // A late negative timestamp cannot reopen an
                        // already admitted prefix or start another budget.
                        self.pending.media_loss = true;
                        self.startup_displaced.add(timestamp, payload.len());
                    } else {
                        self.queue_early_audio(timestamp, config, payload);
                    }
                } else {
                    self.pending
                        .merge(self.es.audio_at(timestamp, config, payload, now)?);
                    if self.waiting_for_concert_audio()
                        && self.startup.front().is_some_and(|idr| timestamp >= idr.dts)
                    {
                        self.waiting_keyframe = false;
                        // Release only the IDR. A burst of following pictures
                        // must still wait for their own audio timestamps.
                        self.startup_audio(config)?;
                    } else if self.concert_audio
                        && self.waiting_keyframe
                        && let Some(muxer) = self.es.muxer_mut()
                    {
                        self.pending.merge(muxer.advance_concert_audio()?);
                    }
                }
                if self.startup_replaying {
                    // The real successor AAC timestamp finalises its preceding
                    // frame. Replay immediately before checking the remaining
                    // retained span; no guessed video duration is introduced.
                    self.replay_startup_video()?;
                    if self.startup_replaying
                        && self
                            .es
                            .muxer()
                            .and_then(Muxer::startup_audio_span)
                            .is_some_and(|span| span > STARTUP_AUDIO_TICKS)
                    {
                        self.recover_or_interrupt_startup(now)?;
                    }
                }
            }
            Ok::<(), IngestError>(())
        })();
        if let Err(error) = result {
            return Err(if touched_startup {
                self.refuse_startup(error)
            } else {
                error
            });
        }
        Ok(())
    }
}

fn complete_adts(mut data: &[u8]) -> bool {
    if data.is_empty() {
        return false;
    }
    while !data.is_empty() {
        let Ok(header) = adts_reader::AdtsHeader::from_bytes(data) else {
            return false;
        };
        let length = usize::from(header.frame_length());
        if length == 0
            || length > data.len()
            || header.number_of_raw_data_blocks_in_frame() != 1
            || header.payload().is_err()
        {
            return false;
        }
        data = &data[length..];
    }
    true
}

/// Demuxes a clean TS buffer into elementary events, for other modules' tests.
#[cfg(test)]
pub(crate) mod tests_support {
    use super::*;

    pub enum Es {
        Video {
            dts: i64,
            pts: i64,
            annexb: Vec<u8>,
        },
        Audio {
            pts: i64,
            config: AacConfig,
            payload: Vec<u8>,
        },
    }

    pub fn elementary(ts: &[u8], mut f: impl FnMut(Es)) {
        let mut reader = PesPacketReader::new(TsPacketReader::new(ts));
        let mut clock = Unwrapper::default();
        while let Ok(Some(pes)) = reader.read_pes_packet() {
            let Some(pts_raw) = pes.header.pts.map(|t| t.as_u64()) else {
                continue;
            };
            match pes.header.stream_id.as_u8() {
                0xE0..=0xEF => {
                    let dts_raw = pes.header.dts.map_or(pts_raw, |t| t.as_u64());
                    let dts = clock.unwrap(dts_raw);
                    let pts = dts + signed_delta(pts_raw, dts_raw);
                    f(Es::Video {
                        dts,
                        pts,
                        annexb: pes.data,
                    });
                }
                0xC0..=0xDF => {
                    let pts = clock.unwrap(pts_raw);
                    for (i, (config, payload)) in
                        codec::adts_frames(&pes.data).into_iter().enumerate()
                    {
                        let step =
                            i64::from(AAC_FRAME_SAMPLES) * 90_000 / i64::from(config.sample_rate);
                        f(Es::Audio {
                            pts: pts + step * i as i64,
                            config,
                            payload: payload.to_vec(),
                        });
                    }
                }
                _ => {}
            }
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::muxer::LEADING_GAPS;

    const FIXTURE: &[u8] = include_bytes!("../tests/fixtures/testsrc-3s.ts");

    /// The maintained reader's many small reads see exactly the packet last
    /// posted, from its start: nothing before the first post, nothing past
    /// its end, and nothing left over from a packet that was replaced
    /// before it was read through.
    #[test]
    fn the_slot_serves_the_last_posted_packet_from_its_start() {
        let (writer, mut reader) = SlotReader::new();
        let mut out = [0u8; 300];
        assert_eq!(reader.read(&mut out).expect("read"), 0, "before any post");

        let mut first = [0u8; TS_SIZE];
        first.iter_mut().enumerate().for_each(|(i, b)| *b = i as u8);
        writer.post(&first).expect("post");
        let mut got = Vec::new();
        for want in [1, 3, 0, 7, 100, 300] {
            let n = reader.read(&mut out[..want]).expect("read");
            got.extend_from_slice(&out[..n]);
        }
        assert_eq!(got, first, "small reads, then the rest and no more");
        assert_eq!(reader.read(&mut out).expect("read"), 0, "exhausted");

        // Replaced half read, twice over: only the last one is seen.
        let second = [0xaa; TS_SIZE];
        let third = [0x55; TS_SIZE];
        writer.post(&first).expect("post");
        assert_eq!(reader.read(&mut out[..90]).expect("read"), 90);
        writer.post(&second).expect("post");
        writer.post(&third).expect("post");
        assert_eq!(reader.read(&mut out).expect("read"), TS_SIZE);
        assert_eq!(out[..TS_SIZE], third);
        assert_eq!(reader.read(&mut out).expect("read"), 0);

        // The same packet posted again is a new packet.
        writer.post(&third).expect("post");
        assert_eq!(reader.read(&mut out).expect("read"), TS_SIZE);
    }

    fn ingest_in_chunks(chunk: usize) -> TsIngest {
        let mut ing = TsIngest::new(MuxerConfig::default());
        for c in FIXTURE.chunks(chunk) {
            ing.push(c, SystemTime::UNIX_EPOCH).expect("push");
        }
        ing
    }

    #[test]
    fn real_ffmpeg_stream_becomes_segments() {
        // SRT payloads are 1316 bytes (7 TS packets).
        let ing = ingest_in_chunks(1316);
        let m = ing.muxer().expect("muxer");
        assert!(m.has_content());
        assert_eq!(m.video().expect("video").width, 320);
        assert_eq!(m.video().expect("video").height, 180);
        assert_eq!(m.audio().map(|a| a.sample_rate), Some(48000));
        let seg = m.segment(LEADING_GAPS).expect("first segment");
        assert_eq!(seg.duration.as_millis(), 1000);
        assert_eq!(ing.dropped_packets(), 0);
    }

    #[test]
    fn odd_chunking_gives_the_same_result() {
        let a = ingest_in_chunks(1316);
        let b = ingest_in_chunks(1000);
        let (ma, mb) = (a.muxer().expect("a"), b.muxer().expect("b"));
        assert_eq!(ma.entries().len(), mb.entries().len());
        let (sa, sb) = (
            ma.segment(LEADING_GAPS).expect("a"),
            mb.segment(LEADING_GAPS).expect("b"),
        );
        assert_eq!(sa.data, sb.data);
    }

    fn video_samples(ing: &TsIngest) -> Vec<Vec<u8>> {
        track_samples(ing, 1)
    }

    fn track_samples(ing: &TsIngest, track_id: u32) -> Vec<Vec<u8>> {
        use mp4_atom::Decode;
        let muxer = ing.muxer().expect("muxer");
        let mut samples = Vec::new();
        for id in 0..muxer.next_part_id() {
            let crate::PartLookup::Found(part) = muxer.part(id) else {
                continue;
            };
            let moof = mp4_atom::Moof::decode(&mut part.data.as_ref()).expect("fragment");
            for track in moof
                .traf
                .iter()
                .filter(|track| track.tfhd.track_id == track_id)
            {
                for run in &track.trun {
                    let mut offset = run.data_offset.expect("sample offset") as usize;
                    for entry in run.samples.iter() {
                        let end = offset + entry.size.expect("sample size") as usize;
                        samples.push(part.data[offset..end].to_vec());
                        offset = end;
                    }
                }
            }
        }
        samples
    }

    // Entirely generated testsrc2 + sine media. Six seconds leaves enough
    // keyframes to verify recovery as well as rejection of the damaged frame.
    const LOSS_FIXTURE: &[u8] = include_bytes!("../tests/fixtures/transport-loss-6s.ts");

    fn loss_start_packet() -> usize {
        let mut probe = TsIngest::new(MuxerConfig::default());
        let packets: Vec<_> = LOSS_FIXTURE.chunks_exact(TS_SIZE).collect();
        for (index, pair) in packets.windows(2).enumerate() {
            probe.push(pair[0], SystemTime::UNIX_EPOCH).expect("probe");
            let video = |p: &[u8]| (u16::from(p[1] & 0x1f) << 8 | u16::from(p[2])) == 256;
            if probe.muxer().is_some_and(|muxer| muxer.has_content())
                && video(pair[0])
                && video(pair[1])
                && pair[0][1] & 0x40 != 0
                && pair[1][1] & 0x40 == 0
            {
                return index;
            }
        }
        panic!("fixture must contain a multi-packet video PES after playback starts");
    }

    fn loss_ingest(data: &[u8]) -> TsIngest {
        let mut ing = TsIngest::new(MuxerConfig::default());
        for chunk in data.chunks(1000) {
            ing.push(chunk, SystemTime::UNIX_EPOCH).expect("ingest");
        }
        ing
    }

    #[test]
    fn lost_transport_packet_never_becomes_a_corrupt_video_sample() {
        // Generated ffmpeg test pattern, not camera footage. Drop a packet
        // inside a multi-packet video PES after playback has begun.
        let lost = loss_start_packet() + 1;
        let damaged: Vec<u8> = LOSS_FIXTURE
            .chunks_exact(TS_SIZE)
            .enumerate()
            .filter(|(index, _)| *index != lost)
            .flat_map(|(_, packet)| packet.iter().copied())
            .collect();
        let clean = video_samples(&loss_ingest(LOSS_FIXTURE));
        assert!(clean.len() > 20, "exercise actual video samples");
        let ing = loss_ingest(&damaged);
        let emitted = video_samples(&ing);
        assert!(!emitted.is_empty(), "playback must recover after the loss");
        assert!(
            emitted.iter().all(|sample| clean.contains(sample)),
            "a truncated PES must never reach a viewer's decoder"
        );
        assert_eq!(
            emitted.last(),
            clean.last(),
            "recover through the final complete part"
        );
        assert!(ing.dropped_packets() > 0, "report transport loss");
    }

    /// A lost packet inside the keyframe at 2 s withholds video until the
    /// keyframe at 3 s, a gap of just over a second. The timeline is intact,
    /// so the muxer holds the last good frame: no break, and the audio over
    /// the gap is kept rather than cut out with the video.
    #[test]
    fn video_withheld_after_loss_keeps_the_audio_under_it() {
        let packets: Vec<&[u8]> = LOSS_FIXTURE.chunks_exact(TS_SIZE).collect();
        let video = |p: &[u8]| (u16::from(p[1] & 0x1f) << 8 | u16::from(p[2])) == 256;
        let keyframe =
            |p: &[u8]| video(p) && p[1] & 0x40 != 0 && p[3] & 0x20 != 0 && p[5] & 0x40 != 0;
        let keyframes: Vec<usize> = (0..packets.len())
            .filter(|&i| keyframe(packets[i]))
            .collect();
        assert!(keyframes.len() >= 5, "1 s keyframes over six seconds");
        let lost = (keyframes[2] + 1..packets.len())
            .find(|&i| video(packets[i]))
            .expect("the keyframe spans several packets");
        assert!(lost < keyframes[3]);
        let damaged: Vec<u8> = packets
            .iter()
            .enumerate()
            .filter(|(index, _)| *index != lost)
            .flat_map(|(_, packet)| packet.iter().copied())
            .collect();
        let clean = loss_ingest(LOSS_FIXTURE);
        let ing = loss_ingest(&damaged);
        assert!(ing.dropped_packets() > 0);
        let muxer = ing.muxer().expect("muxer");
        assert_eq!(muxer.breaks(), 0, "a loss gap is held, not broken");
        let (video_kept, video_all) = (video_samples(&ing).len(), video_samples(&clean).len());
        assert!(video_kept + 25 < video_all, "the damaged GOP is withheld");
        // A break would have cut the gap's AAC frames out with the video.
        assert_eq!(track_samples(&ing, 2), track_samples(&clean, 2));
    }

    #[test]
    fn retransmitted_packets_and_adaptation_only_packets_preserve_media() {
        let baseline = ingest_in_chunks(1316);
        let mut data = Vec::new();
        for (index, packet) in FIXTURE.chunks_exact(TS_SIZE).enumerate() {
            data.extend_from_slice(packet);
            if index == 3 || index == 133 {
                // Duplicate both a PES start and a PES continuation.
                data.extend_from_slice(packet);
            }
            if index == 134 {
                // Adaptation-only packets retain the preceding payload's
                // counter; they do not consume a payload counter value.
                let mut adaptation = [0xff; TS_SIZE];
                adaptation[..4].copy_from_slice(&packet[..4]);
                adaptation[1] &= !0x40;
                adaptation[3] = 0x20 | (packet[3] & 0x0f);
                adaptation[4] = 183;
                adaptation[5] = 0;
                data.extend_from_slice(&adaptation);
            }
        }
        let mut ing = TsIngest::new(MuxerConfig::default());
        for chunk in data.chunks(1000) {
            ing.push(chunk, SystemTime::UNIX_EPOCH).expect("ingest");
        }
        assert_eq!(video_samples(&ing), video_samples(&baseline));
        assert_eq!(ing.dropped_packets(), 0);
        assert_eq!(
            ing.muxer()
                .expect("muxer")
                .segment(LEADING_GAPS)
                .expect("segment")
                .data,
            baseline
                .muxer()
                .expect("baseline")
                .segment(LEADING_GAPS)
                .expect("segment")
                .data
        );
    }

    #[test]
    fn flagged_transport_errors_do_not_reach_the_decoder() {
        let clean = video_samples(&loss_ingest(LOSS_FIXTURE));
        let start = loss_start_packet();
        for lost_start in [false, true] {
            let mut damaged = LOSS_FIXTURE.to_vec();
            if lost_start {
                damaged.drain(start * TS_SIZE..(start + 1) * TS_SIZE);
            } else {
                damaged[(start + 1) * TS_SIZE + 1] |= 0x80;
            }
            let ing = loss_ingest(&damaged);
            let emitted = video_samples(&ing);
            assert!(emitted.iter().all(|sample| clean.contains(sample)));
            assert_eq!(emitted.last(), clean.last(), "recover without a reconnect");
            assert!(ing.dropped_packets() > 0);
        }
    }

    #[test]
    fn garbage_and_truncation_do_not_derail_it() {
        let mut ing = TsIngest::new(MuxerConfig::default());
        ing.push(&[0x47, 1, 2, 3, 0xff, 0x00], SystemTime::UNIX_EPOCH)
            .expect("push");
        ing.push(&[0u8; 5000], SystemTime::UNIX_EPOCH)
            .expect("push");
        // Corrupt some bytes in the middle of the real stream.
        let mut data = FIXTURE.to_vec();
        for i in (20_000..data.len()).step_by(9_973) {
            data[i] ^= 0x5a;
        }
        for c in data.chunks(1316) {
            ing.push(c, SystemTime::UNIX_EPOCH).expect("push");
        }
        assert!(ing.muxer().is_some_and(|m| m.has_content()));
    }
}

#[cfg(test)]
mod epoch_window_tests {
    use super::*;
    use crate::{muxer::Entry, playlist};
    #[test]
    fn codec_epochs_retain_old_maps_only_for_the_bounded_window_and_inflight_owners() {
        let portrait = include_bytes!("../tests/fixtures/epoch-portrait.ts");
        let landscape = include_bytes!("../tests/fixtures/epoch-landscape.ts");
        let cfg = MuxerConfig {
            segment_count: 8,
            ..MuxerConfig::default()
        };
        let mut ingest = TsIngest::new(cfg);
        let mut checker = playlist::RuleCheck::default();
        let mut old = None;
        let mut video_end = 0;
        let mut last_part = None;
        for epoch in 0..16 {
            let bytes = if epoch % 2 == 0 {
                portrait.as_slice()
            } else {
                landscape.as_slice()
            };
            for chunk in bytes.chunks(1316) {
                ingest
                    .push(chunk, SystemTime::UNIX_EPOCH)
                    .expect("valid epoch regression fixture");
                let Some(muxer) = ingest.muxer() else {
                    continue;
                };
                if muxer.has_content() {
                    checker
                        .check(&playlist::media(muxer, "fixed"))
                        .expect("valid epoch regression fixture");
                }
            }
            let muxer = ingest.muxer().expect("valid epoch regression fixture");
            assert_eq!(muxer.current_initialization_id(), epoch);
            assert_eq!(muxer.target_duration(), 2);
            assert!(muxer.entries().len() <= cfg.segment_count);
            for id in last_part.map_or(0, |id| id + 1)..muxer.next_part_id() {
                if let crate::PartLookup::Found(part) = muxer.part(id) {
                    use mp4_atom::Decode;
                    let mut input = part.data.as_ref();
                    let moof =
                        mp4_atom::Moof::decode(&mut input).expect("valid epoch regression fixture");
                    let video = moof
                        .traf
                        .iter()
                        .find(|track| track.tfhd.track_id == 1)
                        .expect("valid epoch regression fixture");
                    let at = video
                        .tfdt
                        .as_ref()
                        .expect("valid epoch regression fixture")
                        .base_media_decode_time;
                    assert!(
                        at >= video_end,
                        "HLS decode time must not reset at a new epoch"
                    );
                    video_end = at
                        + video
                            .trun
                            .iter()
                            .flat_map(|run| run.samples.iter())
                            .map(|sample| {
                                u64::from(sample.duration.expect("valid epoch regression fixture"))
                            })
                            .sum::<u64>();
                    last_part = Some(id);
                }
            }
            if epoch == 0 {
                old = Some(muxer.segment(7).expect("valid epoch regression fixture"));
            }
            if epoch > 5 {
                assert!(muxer.initialization(0).is_none());
            }
            let epochs: std::collections::BTreeSet<_> = muxer
                .entries()
                .iter()
                .filter_map(|entry| match entry {
                    Entry::Segment(segment) => Some(segment.initialization.id),
                    _ => None,
                })
                .chain(muxer.open_parts().iter().map(|part| part.initialization.id))
                .collect();
            assert!(epochs.len() <= cfg.segment_count + 1);
            let mut held = ingest.take_muxer().expect("valid epoch regression fixture");
            held.interrupt(SystemTime::UNIX_EPOCH);
            ingest = TsIngest::resume(cfg, held);
        }
        let old = old.expect("valid epoch regression fixture"); // a response already holding this Arc can finish
        assert_eq!(old.initialization.id, 0);
        assert!(!old.initialization.data.is_empty() && !old.data.is_empty());
        let latest = playlist::media(
            ingest.muxer().expect("valid epoch regression fixture"),
            "fixed",
        );
        assert!(
            checker
                .check(&latest.replace("fixed_seg", "changed_seg"))
                .is_err(),
            "same MSN must never be relabelled"
        );
    }
}

#[cfg(test)]
mod declared_topology_tests {
    use super::*;

    #[test]
    fn no_pmt_is_not_an_audio_only_declaration() {
        let mut ingest = TsIngest::new(MuxerConfig::default());
        ingest
            .declare_program(
                Program {
                    seen: false,
                    aac: true,
                    ..Program::default()
                },
                SystemTime::UNIX_EPOCH,
            )
            .expect("an unseen PMT leaves topology undeclared");
        assert_eq!(ingest.es.declared_tracks(), None);
    }

    #[test]
    fn known_unsupported_video_cannot_be_hidden_by_aac_or_supported_video() {
        for h264 in [false, true] {
            let mut ingest = TsIngest::new(MuxerConfig::default());
            assert_eq!(
                ingest.declare_program(
                    Program {
                        seen: true,
                        aac: true,
                        h264,
                        other_video: true
                    },
                    SystemTime::UNIX_EPOCH
                ),
                Err(IngestError::UnsupportedVideo)
            );
            assert_eq!(ingest.es.declared_tracks(), None);
        }
    }

    #[test]
    fn a_second_pmt_cannot_change_connection_topology() {
        let mut ingest = TsIngest::new(MuxerConfig::default());
        ingest
            .declare_program(
                Program {
                    seen: true,
                    aac: true,
                    ..Program::default()
                },
                SystemTime::UNIX_EPOCH,
            )
            .expect("first authoritative AAC-only PMT is accepted");
        assert_eq!(
            ingest.declare_program(
                Program {
                    seen: true,
                    aac: true,
                    h264: true,
                    other_video: false
                },
                SystemTime::UNIX_EPOCH
            ),
            Err(IngestError::TrackConflict)
        );
    }
}
