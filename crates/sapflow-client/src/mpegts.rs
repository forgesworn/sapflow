//! Bounded, pull-driven MPEG-TS packaging of validated native samples.
//!
//! `crate::mpegts_kit` owns PAT/PMT, PES, timestamp, CRC and 188-byte packet
//! encoding without per-packet heap allocations. This module owns programme
//! layout, cadence, and AVCC/ADTS framing. One shared sample is retained until
//! drained; `poll_chunk` emits at most seven TS packets. No network, files,
//! runtime, full-show buffer or full-PES copy is involved.
//!
//! Video is the PCR clock when present; otherwise audio is. Tracks need
//! monotonic per-track DTS, not global callback ordering. PCR/PSI cadence
//! follows that media clock: adapters must continue supplying samples or
//! explicitly reset after an interruption. Output is variable bitrate.
//!
//! Storage is bounded by max_sample_bytes plus metadata for at most 1024
//! NALs, <=8192 configuration bytes, one <=1316-byte returned chunk and small
//! packet scratch. Piece capacity is reported in stats; metadata has no
//! payload copies. One empty metadata queue of at most 32 pieces is retained
//! between samples; larger queues are dropped at drain, and reset drops the cache.
//! Sample media duration and PCR gaps have separate caps.
//! Residence time is the adapter's responsibility: this pull API has no
//! wall-clock timer. Dropping or resetting the muxer releases its sample.
//! `elementary_staging_copy_bytes` exposes boundary-crossing scratch staging;
//! `emitted_bytes` counts final serialisation directly into the chunk buffer.

use std::collections::VecDeque;
use std::time::Duration;

use crate::media::{AacConfig, CodecConfig, H264Config, MAX_SAMPLE_BYTES, SharedSample};
use crate::mpegts_kit::{
    ContinuityCounter, PacketHeader, PatEntry, Pcr, PesHeader, Pid, PmtStream, StartAdaptation,
    StreamId, StreamType, Timestamp, WriteError, push_pes_continuation, push_pes_start, write_pat,
    write_pcr, write_pmt,
};

pub const TS_PACKET_BYTES: usize = 188;
pub const TS_CHUNK_BYTES: usize = 7 * TS_PACKET_BYTES;
pub const VIDEO_PID: u16 = 0x100;
pub const AUDIO_PID: u16 = 0x101;
pub const PMT_PID: u16 = 0x1000;
const MAX_NALS: usize = 1024;
const CACHED_PIECES: usize = 32;
const START: [u8; 4] = [0, 0, 0, 1];

#[derive(Debug, Clone)]
pub struct MpegTsConfig {
    pub video: Option<H264Config>,
    pub audio: Option<AacConfig>,
    pub max_sample_bytes: usize,
    pub max_sample_duration: Duration,
    /// A larger gap in the PCR track requires an explicit reset.
    pub max_clock_gap: Duration,
    pub pcr_interval: Duration,
    pub tables_interval: Duration,
}
impl Default for MpegTsConfig {
    fn default() -> Self {
        Self {
            video: None,
            audio: None,
            max_sample_bytes: MAX_SAMPLE_BYTES,
            max_sample_duration: Duration::from_millis(250),
            max_clock_gap: Duration::from_secs(2),
            pcr_interval: Duration::from_millis(40),
            tables_interval: Duration::from_millis(100),
        }
    }
}
impl MpegTsConfig {
    fn validate(&self) -> Result<(), MuxError> {
        if (self.video.is_none() && self.audio.is_none())
            || !(1..=MAX_SAMPLE_BYTES).contains(&self.max_sample_bytes)
            || self.max_sample_duration.is_zero()
            || self.max_sample_duration > Duration::from_secs(1)
            || !(Duration::from_millis(1)..=Duration::from_millis(100)).contains(&self.pcr_interval)
            || !(Duration::from_millis(1)..=Duration::from_millis(500))
                .contains(&self.tables_interval)
            || self.max_clock_gap < self.pcr_interval
            || self.max_clock_gap > Duration::from_secs(2)
        {
            return Err(MuxError::InvalidConfig);
        }
        Ok(())
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum MuxError {
    InvalidConfig,
    Busy,
    SampleTooLarge,
    SampleTooLong,
    TooManyNals,
    TrackNotConfigured,
    ConfigurationChanged,
    TimestampRegression,
    ClockGap,
    NeedsKeyframe,
    InvalidAvcc,
    AdtsLength,
    Writer,
}
impl std::fmt::Display for MuxError {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        write!(f, "{self:?}")
    }
}
impl std::error::Error for MuxError {}
impl From<WriteError> for MuxError {
    fn from(_: WriteError) -> Self {
        Self::Writer
    }
}

#[derive(Debug, Clone, Copy, Default, PartialEq, Eq)]
pub struct MuxStats {
    pub accepted_samples: u64,
    pub accepted_sample_bytes: u64,
    pub emitted_packets: u64,
    pub emitted_bytes: u64,
    pub output_allocations: u64,
    /// Boundary-crossing bytes copied into the small elementary scratch.
    pub elementary_staging_copy_bytes: u64,
    /// Retained for stats schema compatibility; always zero with `mpegts-kit`.
    pub packet_payload_copy_bytes: u64,
    /// Retained for stats schema compatibility; always zero with `mpegts-kit`.
    pub writer_payload_copy_bytes: u64,
    pub buffered_sample_bytes: usize,
    pub buffered_media_duration_ns: u64,
    pub peak_sample_bytes: usize,
    /// Actual allocated piece capacity, including the empty idle cache.
    /// This retains no sample/configuration handle or encoded payload.
    pub piece_metadata_bytes: usize,
    pub resets: u64,
    pub discarded_sample_bytes: u64,
}

#[derive(Debug)]
enum Piece {
    Literal(&'static [u8]),
    Header([u8; 7]),
    Sample { start: usize, len: usize },
    Sps,
    Pps,
}
struct Elementary {
    sample: SharedSample,
    pieces: VecDeque<Piece>,
    offset: usize,
    remaining: usize,
}
impl Elementary {
    fn new(sample: SharedSample, pieces: &mut VecDeque<Piece>) -> Result<Self, MuxError> {
        debug_assert!(pieces.is_empty());
        // A rejected sample must not resize an existing cache. Before its first
        // growth, validate the full immutable layout; ordinary <=32-piece frames
        // reuse the queue without this second pass. A new queue can simply be
        // discarded on failure.
        let mut growth_validated = pieces.capacity() == 0;
        let mut add = |piece| -> Result<(), MuxError> {
            if !growth_validated && pieces.len() == pieces.capacity() {
                Self::validate_layout(&sample)?;
                growth_validated = true;
            }
            pieces.push_back(piece);
            Ok(())
        };
        let mut total = 0;
        match sample.config().as_ref() {
            CodecConfig::Aac(config) => {
                let header = adts_header(*config, sample.payload().len())?;
                total = 7 + sample.payload().len();
                add(Piece::Header(header))?;
                add(Piece::Sample {
                    start: 0,
                    len: sample.payload().len(),
                })?;
            }
            CodecConfig::H264(config) => {
                add(Piece::Literal(&[0, 0, 0, 1, 9, 0xf0]))?;
                total += 6;
                if sample.is_keyframe() {
                    add(Piece::Literal(&START))?;
                    add(Piece::Sps)?;
                    add(Piece::Literal(&START))?;
                    add(Piece::Pps)?;
                    total += 8 + config.sps().len() + config.pps().len();
                }
                let payload = sample.payload();
                let mut offset = 0;
                let mut nals = 0;
                while offset < payload.len() {
                    nals += 1;
                    if nals > MAX_NALS {
                        return Err(MuxError::TooManyNals);
                    }
                    let prefix: [u8; 4] = payload
                        .get(offset..offset + 4)
                        .ok_or(MuxError::InvalidAvcc)?
                        .try_into()
                        .map_err(|_| MuxError::InvalidAvcc)?;
                    let len = u32::from_be_bytes(prefix) as usize;
                    offset += 4;
                    let nal = payload
                        .get(offset..offset.checked_add(len).ok_or(MuxError::InvalidAvcc)?)
                        .filter(|b| !b.is_empty())
                        .ok_or(MuxError::InvalidAvcc)?;
                    // Exactly one AUD, before parameter sets, per access unit.
                    if nal.first().is_some_and(|b| b & 0x1f != 9) {
                        add(Piece::Literal(&START))?;
                        add(Piece::Sample { start: offset, len })?;
                        total += 4 + len;
                    }
                    offset += len;
                }
            }
        }
        Ok(Self {
            sample,
            pieces: std::mem::take(pieces),
            offset: 0,
            remaining: total,
        })
    }
    fn validate_layout(sample: &SharedSample) -> Result<(), MuxError> {
        if let CodecConfig::Aac(config) = sample.config().as_ref() {
            adts_header(*config, sample.payload().len())?;
            return Ok(());
        }
        let mut rest = sample.payload().as_ref();
        let mut nals = 0;
        while !rest.is_empty() {
            nals += 1;
            if nals > MAX_NALS {
                return Err(MuxError::TooManyNals);
            }
            let prefix: [u8; 4] = rest
                .get(..4)
                .ok_or(MuxError::InvalidAvcc)?
                .try_into()
                .map_err(|_| MuxError::InvalidAvcc)?;
            let len = u32::from_be_bytes(prefix) as usize;
            rest = rest.get(4..).ok_or(MuxError::InvalidAvcc)?;
            if len == 0 {
                return Err(MuxError::InvalidAvcc);
            }
            rest = rest.get(len..).ok_or(MuxError::InvalidAvcc)?;
        }
        Ok(())
    }

    fn front(&self) -> Result<Option<&[u8]>, MuxError> {
        let Some(piece) = self.pieces.front() else {
            return Ok(None);
        };
        let bytes: &[u8] = match piece {
            Piece::Literal(bytes) => bytes,
            Piece::Header(bytes) => bytes,
            Piece::Sample { start, len } => self
                .sample
                .payload()
                .get(*start..start + len)
                .ok_or(MuxError::InvalidAvcc)?,
            Piece::Sps => match self.sample.config().as_ref() {
                CodecConfig::H264(c) => c.sps(),
                _ => return Err(MuxError::InvalidAvcc),
            },
            Piece::Pps => match self.sample.config().as_ref() {
                CodecConfig::H264(c) => c.pps(),
                _ => return Err(MuxError::InvalidAvcc),
            },
        };
        Ok(Some(bytes.get(self.offset..).ok_or(MuxError::InvalidAvcc)?))
    }

    fn advance(&mut self, count: usize) -> Result<(), MuxError> {
        let rest_len = self.front()?.ok_or(MuxError::InvalidAvcc)?.len();
        self.advance_known(count, rest_len)
    }

    fn advance_known(&mut self, count: usize, rest_len: usize) -> Result<(), MuxError> {
        if count > rest_len || count > self.remaining {
            return Err(MuxError::InvalidAvcc);
        }
        let piece_len = self
            .offset
            .checked_add(rest_len)
            .ok_or(MuxError::InvalidAvcc)?;
        self.offset += count;
        self.remaining -= count;
        if self.offset == piece_len {
            self.pieces.pop_front();
            self.offset = 0;
        }
        Ok(())
    }

    fn copy(&mut self, out: &mut [u8]) -> Result<usize, MuxError> {
        let mut written = 0;
        while written < out.len() {
            let Some(rest) = self.front()? else {
                break;
            };
            let count = rest.len().min(out.len() - written);
            out.get_mut(written..written + count)
                .ok_or(MuxError::InvalidAvcc)?
                .copy_from_slice(rest.get(..count).ok_or(MuxError::InvalidAvcc)?);
            self.advance(count)?;
            written += count;
        }
        Ok(written)
    }
}

struct Pending {
    elementary: Elementary,
    first: bool,
    clock_target: Option<u64>,
    force_tables: u8,
    pts: u64,
    dts: u64,
    total: usize,
}

pub struct MpegTsMuxer {
    config: MpegTsConfig,
    pending: Option<Pending>,
    cached_pieces: VecDeque<Piece>,
    counters: [ContinuityCounter; 4], // PAT, PMT, video, audio: next payload CC
    payload_seen: [bool; 4],
    discontinuity: [bool; 4],
    version: u8,
    video_end: Option<u64>,
    audio_end: Option<u64>,
    clock_last: Option<u64>,
    next_pcr: Option<u64>,
    next_tables: Option<u64>,
    initial_tables: bool,
    periodic_table_stage: u8,
    stats: MuxStats,
}
impl MpegTsMuxer {
    pub fn new(config: MpegTsConfig) -> Result<Self, MuxError> {
        config.validate()?;
        Ok(Self {
            config,
            pending: None,
            cached_pieces: VecDeque::new(),
            counters: [ContinuityCounter::new(); 4],
            payload_seen: [false; 4],
            discontinuity: [true; 4],
            version: 0,
            video_end: None,
            audio_end: None,
            clock_last: None,
            next_pcr: None,
            next_tables: None,
            initial_tables: true,
            periodic_table_stage: 0,
            stats: MuxStats::default(),
        })
    }
    pub fn stats(&self) -> MuxStats {
        self.stats
    }
    pub fn is_idle(&self) -> bool {
        self.pending.is_none()
    }

    /// Refuses Busy without changing state. Caller retains its Arc if it
    /// needs to retry. No codec configuration is adopted from sample input.
    pub fn push(&mut self, sample: SharedSample) -> Result<(), MuxError> {
        if self.pending.is_some() {
            return Err(MuxError::Busy);
        }
        if sample.payload().len() > self.config.max_sample_bytes {
            return Err(MuxError::SampleTooLarge);
        }
        let timing = sample.timing();
        let start = timing.decode_time_ns();
        let end = timing
            .decode_end_ns()
            .map_err(|_| MuxError::TimestampRegression)?;
        if end - start > self.config.max_sample_duration.as_nanos() as u64 {
            return Err(MuxError::SampleTooLong);
        }
        // A keyframe after a gap longer than the clock allows (a publishing
        // queue that dropped its backlog) starts a discontinuity instead of
        // failing the connection; anything else after such a gap still fails.
        if sample.is_keyframe()
            && (sample.is_video() || self.config.video.is_none())
            && self.clock_last.is_some_and(|last| {
                rescale(timing.dts(), timing.timescale()).saturating_sub(last)
                    > duration_ticks(self.config.max_clock_gap)
            })
        {
            self.reset(self.config.clone())?;
        }
        let video = sample.is_video();
        let previous = if video {
            self.video_end
        } else {
            self.audio_end
        };
        if previous.is_some_and(|previous| start < previous) {
            return Err(MuxError::TimestampRegression);
        }
        match sample.config().as_ref() {
            CodecConfig::H264(c) => {
                let ours = self
                    .config
                    .video
                    .as_ref()
                    .ok_or(MuxError::TrackNotConfigured)?;
                if ours.sps() != c.sps() || ours.pps() != c.pps() {
                    return Err(MuxError::ConfigurationChanged);
                }
                if previous.is_none() && !sample.is_keyframe() {
                    return Err(MuxError::NeedsKeyframe);
                }
            }
            CodecConfig::Aac(c) => {
                let ours = self.config.audio.ok_or(MuxError::TrackNotConfigured)?;
                if ours != *c {
                    return Err(MuxError::ConfigurationChanged);
                }
            }
        }
        let dts = rescale(timing.dts(), timing.timescale());
        let pts = rescale(timing.pts(), timing.timescale());
        let clock = video || self.config.video.is_none();
        if clock
            && self.clock_last.is_some_and(|last| {
                dts.saturating_sub(last) > duration_ticks(self.config.max_clock_gap)
            })
        {
            return Err(MuxError::ClockGap);
        }
        let force_tables = if self.initial_tables || sample.is_keyframe() {
            2
        } else {
            0
        };
        let bytes = sample.payload().len();
        let cached_capacity = self.cached_pieces.capacity();
        let elementary = match Elementary::new(sample, &mut self.cached_pieces) {
            Ok(elementary) => elementary,
            Err(error) => {
                self.cached_pieces.clear();
                if self.cached_pieces.capacity() != cached_capacity {
                    // Only a previously empty allocation may grow before a
                    // rejection; an existing cache is prevalidated at growth.
                    debug_assert_eq!(cached_capacity, 0);
                    self.cached_pieces = VecDeque::new();
                }
                return Err(error);
            }
        };
        let total = elementary.remaining;
        self.stats.piece_metadata_bytes =
            elementary.pieces.capacity() * std::mem::size_of::<Piece>();
        self.stats.accepted_samples += 1;
        self.stats.accepted_sample_bytes += bytes as u64;
        self.stats.buffered_sample_bytes = bytes;
        self.stats.buffered_media_duration_ns = end - start;
        self.stats.peak_sample_bytes = self.stats.peak_sample_bytes.max(bytes);
        if video {
            self.video_end = Some(end);
        } else {
            self.audio_end = Some(end);
        }
        if clock {
            self.clock_last = Some(dts);
            if self.next_pcr.is_none() {
                self.next_pcr = Some(dts);
            }
            if self.next_tables.is_none() {
                self.next_tables = Some(dts + duration_ticks(self.config.tables_interval));
            }
        }
        self.initial_tables = false;
        self.pending = Some(Pending {
            elementary,
            first: true,
            clock_target: clock.then_some(dts),
            force_tables,
            pts,
            dts,
            total,
        });
        Ok(())
    }

    /// Returns one owned <=1316-byte chunk, always whole TS packets. The
    /// final partial chunk is returned immediately, so sparse audio cannot
    /// wait indefinitely for another sample. Ownership transfers to caller.
    pub fn poll_chunk(&mut self) -> Result<Option<Vec<u8>>, MuxError> {
        if self.pending.is_none() {
            return Ok(None);
        }
        let mut output = Vec::with_capacity(TS_CHUNK_BYTES);
        self.stats.output_allocations += 1;
        for _ in 0..7 {
            if !self.write_next_packet(&mut output)? {
                break;
            }
        }
        if output.is_empty() {
            Ok(None)
        } else {
            Ok(Some(output))
        }
    }
    /// Same bounded drain operation as poll_chunk; repeat until None.
    pub fn flush(&mut self) -> Result<Option<Vec<u8>>, MuxError> {
        self.poll_chunk()
    }

    /// Explicit discontinuity: discards an unfinished sample, releases its
    /// Arc, resets track validation/PCR and increments the PSI version.
    /// The adapter must also segment/discontinue any independent recording.
    pub fn reset(&mut self, config: MpegTsConfig) -> Result<(), MuxError> {
        let mut replacement = Self::new(config)?;
        replacement.version = (self.version + 1) & 31;
        replacement.counters = self.counters;
        replacement.payload_seen = self.payload_seen;
        replacement.stats = self.stats;
        replacement.stats.resets += 1;
        replacement.stats.discarded_sample_bytes += self.stats.buffered_sample_bytes as u64;
        replacement.stats.buffered_sample_bytes = 0;
        replacement.stats.buffered_media_duration_ns = 0;
        replacement.stats.piece_metadata_bytes = 0;
        *self = replacement;
        Ok(())
    }

    fn finish_sample(&mut self) {
        if let Some(pending) = self.pending.take() {
            let mut pieces = pending.elementary.pieces;
            pieces.clear();
            if pieces.capacity() <= CACHED_PIECES {
                self.cached_pieces = pieces;
            }
            // All remaining fields, including the sample Arc, drop here.
        }
        self.stats.buffered_sample_bytes = 0;
        self.stats.buffered_media_duration_ns = 0;
        self.stats.piece_metadata_bytes =
            self.cached_pieces.capacity() * std::mem::size_of::<Piece>();
    }

    fn emit_raw_packet(&mut self, output: &mut Vec<u8>, packet: &[u8; TS_PACKET_BYTES]) {
        output.extend_from_slice(packet);
        self.stats.emitted_packets += 1;
        self.stats.emitted_bytes += TS_PACKET_BYTES as u64;
    }

    fn write_next_packet(&mut self, output: &mut Vec<u8>) -> Result<bool, MuxError> {
        let Some(p) = self.pending.as_mut() else {
            return Ok(false);
        };
        if p.force_tables > 0 {
            let pat = p.force_tables == 2;
            p.force_tables -= 1;
            self.emit_table(output, pat)?;
            return Ok(true);
        }
        if self.periodic_table_stage > 0 {
            self.periodic_table_stage = 0;
            self.emit_table(output, false)?;
            return Ok(true);
        }
        if let Some(target) = p.clock_target {
            let table = self.next_tables.filter(|t| *t <= target);
            let pcr = self.next_pcr.filter(|t| *t <= target);
            if table.is_some_and(|t| pcr.is_none_or(|pcr| t <= pcr)) {
                self.next_tables = self
                    .next_tables
                    .map(|t| t + duration_ticks(self.config.tables_interval));
                self.periodic_table_stage = 1;
                self.emit_table(output, true)?;
                return Ok(true);
            }
            if let Some(pcr) = pcr {
                self.next_pcr = Some(pcr + duration_ticks(self.config.pcr_interval));
                self.emit_pcr(output, pcr)?;
                return Ok(true);
            }
        }
        let p = self.pending.as_mut().ok_or(MuxError::Writer)?;
        let track = if p.elementary.sample.is_video() { 2 } else { 3 };
        let first = p.first;
        if !first {
            let count = (TS_PACKET_BYTES - 4).min(p.elementary.remaining);
            if let Some(rest) = p.elementary.front()?
                && rest.len() >= count
            {
                let rest_len = rest.len();
                let header = next_header(&mut self.counters, &mut self.payload_seen, track, true)?;
                push_pes_continuation(output, header, rest.get(..count).ok_or(MuxError::Writer)?)?;
                p.elementary.advance_known(count, rest_len)?;
                if p.elementary.remaining == 0 {
                    self.finish_sample();
                }
                self.stats.emitted_packets += 1;
                self.stats.emitted_bytes += TS_PACKET_BYTES as u64;
                return Ok(true);
            }
        }
        self.write_general_packet(output, track, first)
    }

    #[inline(never)]
    fn emit_table(&mut self, output: &mut Vec<u8>, pat: bool) -> Result<(), MuxError> {
        let pkt = self.encode_table(pat)?;
        self.emit_raw_packet(output, &pkt);
        Ok(())
    }

    #[inline(never)]
    fn emit_pcr(&mut self, output: &mut Vec<u8>, pcr: u64) -> Result<(), MuxError> {
        let track = if self.config.video.is_some() { 2 } else { 3 };
        let discontinuity = self.discontinuity.get(track).copied().unwrap_or(false);
        let header = self.header(track, false)?;
        let mut pkt = [0u8; TS_PACKET_BYTES];
        write_pcr(&mut pkt, header, discontinuity, false, Pcr::from_90khz(pcr))?;
        self.emit_raw_packet(output, &pkt);
        Ok(())
    }

    #[inline(never)]
    fn write_general_packet(
        &mut self,
        output: &mut Vec<u8>,
        track: usize,
        first: bool,
    ) -> Result<bool, MuxError> {
        let p = self.pending.as_mut().ok_or(MuxError::Writer)?;
        let random = first && p.elementary.sample.is_keyframe();
        let discontinuity = first && self.discontinuity.get(track).copied().unwrap_or(false);
        let adp = (random || discontinuity).then_some(StartAdaptation {
            discontinuity,
            random_access: random,
            pcr: None,
        });
        let dts = (p.pts != p.dts).then_some(p.dts);
        let pes_header_len = if dts.is_some() { 19 } else { 14 };
        let max =
            (184 - (if adp.is_some() { 2 } else { 0 }) - (if first { pes_header_len } else { 0 }))
                .min(p.elementary.remaining);
        let contiguous = p.elementary.front()?.is_some_and(|rest| rest.len() >= max);
        let pes_pts = p.pts;
        let pes_total = p.total;
        let pes_packet_len = if !first || track == 2 {
            0
        } else {
            u16::try_from(pes_total + 8).map_err(|_| MuxError::AdtsLength)?
        };
        let header = self.header(track, true)?;
        if let Some(discontinuity) = self.discontinuity.get_mut(track) {
            *discontinuity = false;
        }
        let staged_len = if contiguous {
            let pending = self.pending.as_mut().ok_or(MuxError::Writer)?;
            let data = pending
                .elementary
                .front()?
                .ok_or(MuxError::Writer)?
                .get(..max)
                .ok_or(MuxError::Writer)?;
            emit_pes_packet(
                output,
                header,
                first,
                adp,
                track,
                pes_pts,
                dts,
                pes_packet_len,
                data,
            )?;
            pending.elementary.advance(max)?;
            pending.first = false;
            0
        } else {
            let mut scratch = [0u8; 184];
            let pending = self.pending.as_mut().ok_or(MuxError::Writer)?;
            let len = pending
                .elementary
                .copy(scratch.get_mut(..max).ok_or(MuxError::Writer)?)?;
            let data = scratch.get(..len).ok_or(MuxError::Writer)?;
            emit_pes_packet(
                output,
                header,
                first,
                adp,
                track,
                pes_pts,
                dts,
                pes_packet_len,
                data,
            )?;
            pending.first = false;
            len
        };
        if staged_len > 0 {
            self.stats.elementary_staging_copy_bytes += staged_len as u64;
        }
        let finished = self
            .pending
            .as_ref()
            .is_some_and(|pending| pending.elementary.remaining == 0);
        if finished {
            self.finish_sample();
        }
        self.stats.emitted_packets += 1;
        self.stats.emitted_bytes += TS_PACKET_BYTES as u64;
        Ok(true)
    }

    fn header(&mut self, track: usize, payload: bool) -> Result<PacketHeader, MuxError> {
        next_header(&mut self.counters, &mut self.payload_seen, track, payload)
    }

    fn encode_table(&mut self, pat: bool) -> Result<[u8; TS_PACKET_BYTES], MuxError> {
        let header = self.header(if pat { 0 } else { 1 }, true)?;
        let mut pkt = [0u8; TS_PACKET_BYTES];
        if pat {
            write_pat(
                &mut pkt,
                header,
                1,
                self.version,
                &[PatEntry {
                    program_number: 1,
                    pid: Pid::new(PMT_PID).ok_or(MuxError::Writer)?,
                }],
            )?;
        } else {
            let video_pid = Pid::new(VIDEO_PID).ok_or(MuxError::Writer)?;
            let audio_pid = Pid::new(AUDIO_PID).ok_or(MuxError::Writer)?;
            let mut streams = [
                PmtStream::new(StreamType::H264, video_pid, &[]),
                PmtStream::new(StreamType::AdtsAac, audio_pid, &[]),
            ];
            let count = match (self.config.video.is_some(), self.config.audio.is_some()) {
                (true, true) => 2,
                (true, false) => 1,
                (false, true) => {
                    streams[0] = PmtStream::new(StreamType::AdtsAac, audio_pid, &[]);
                    1
                }
                (false, false) => 0,
            };
            let pcr_pid = Some(if self.config.video.is_some() {
                video_pid
            } else {
                audio_pid
            });
            write_pmt(
                &mut pkt,
                header,
                1,
                self.version,
                pcr_pid,
                &streams[..count],
            )?;
        }
        Ok(pkt)
    }
}

fn rescale(ticks: i64, timescale: u32) -> u64 {
    (ticks as u128 * 90_000 / u128::from(timescale)) as u64
}
fn duration_ticks(duration: Duration) -> u64 {
    (duration.as_nanos() * 90_000 / 1_000_000_000) as u64
}
fn adts_header(config: AacConfig, payload: usize) -> Result<[u8; 7], MuxError> {
    let len = payload
        .checked_add(7)
        .filter(|len| *len <= 8191)
        .ok_or(MuxError::AdtsLength)?;
    let [a, b] = config.audio_specific_config();
    let rate = ((a & 7) << 1) | (b >> 7);
    let channels = config.channels();
    Ok([
        0xff,
        0xf1,
        0x40 | (rate << 2) | (channels >> 2),
        ((channels & 3) << 6) | ((len >> 11) as u8),
        (len >> 3) as u8,
        ((len & 7) as u8) << 5 | 0x1f,
        0xfc,
    ])
}

#[inline]
fn next_header(
    counters: &mut [ContinuityCounter; 4],
    payload_seen: &mut [bool; 4],
    track: usize,
    payload: bool,
) -> Result<PacketHeader, MuxError> {
    let pid = match track {
        0 => 0,
        1 => PMT_PID,
        2 => VIDEO_PID,
        3 => AUDIO_PID,
        _ => return Err(MuxError::Writer),
    };
    let next = counters.get_mut(track).ok_or(MuxError::Writer)?;
    let seen = payload_seen.get_mut(track).ok_or(MuxError::Writer)?;
    let cc = if payload {
        let cc = *next;
        *next = next.next();
        *seen = true;
        cc
    } else if *seen {
        ContinuityCounter::from_u8(next.as_u8().wrapping_sub(1) & 15).ok_or(MuxError::Writer)?
    } else {
        *next
    };
    let mut hdr = PacketHeader::new(Pid::new(pid).ok_or(MuxError::Writer)?);
    hdr.continuity_counter = cc;
    Ok(hdr)
}

/// Serialise a PES start or continuation directly into `output` without touching it on error.
#[allow(clippy::too_many_arguments)]
fn emit_pes_packet(
    output: &mut Vec<u8>,
    header: PacketHeader,
    first: bool,
    adp: Option<StartAdaptation>,
    track: usize,
    pes_pts: u64,
    dts: Option<u64>,
    pes_packet_len: u16,
    data: &[u8],
) -> Result<(), MuxError> {
    if first {
        let pes = PesHeader {
            stream_id: StreamId::new(if track == 2 { 0xe0 } else { 0xc0 }),
            priority: false,
            data_alignment_indicator: true,
            copyright: false,
            original_or_copy: true,
            pts: Some(Timestamp::from_wrapped(pes_pts)),
            dts: dts.map(Timestamp::from_wrapped),
            escr: None,
            header_data_length: 0,
        };
        push_pes_start(output, header, adp, &pes, pes_packet_len, data)?;
    } else {
        push_pes_continuation(output, header, data)?;
    }
    Ok(())
}

/// Serialise a PES continuation directly into `output` without touching it on error.
#[cfg(test)]
fn write_continuation(
    output: &mut Vec<u8>,
    header: &PacketHeader,
    data: &[u8],
) -> Result<(), MuxError> {
    push_pes_continuation(output, *header, data)?;
    Ok(())
}

#[cfg(test)]
#[path = "mpegts_tests.rs"]
mod tests;
