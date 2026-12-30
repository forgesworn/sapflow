//! The LL-HLS segmenter: samples in, parts and segments out.
//!
//! For video-led streams, follows gohlslib v2.4.0 (`muxer_segmenter.go`,
//! `muxer_stream.go`) where it keeps Apple's rules: segments are cut on a keyframe once
//! the minimum duration has passed, parts are cut on the video timeline.
//! Each sample is held until the next one on its track arrives, which gives
//! its duration. Unlike gohlslib, `PART-TARGET` is fixed once the first
//! segment is complete (`PartTiming`), parts are closed against it, a frame
//! too long to fit is clamped, and audio is split between parts by its
//! timestamp. `EXT-X-TARGETDURATION` is fixed by the first segment too; a
//! long stall, a late keyframe or a jump in time ends the segment instead
//! (a break): video waits for the next keyframe, output timestamps are
//! rebased so they carry on where the last segment ended, and the next
//! segment is marked as a discontinuity.
//!
//! Explicit AAC-only streams instead use complete 1024-sample frames to cut
//! independent parts and segments on a rational audio sample clock. Opus is
//! handled the same way, with each packet's duration read from its TOC byte
//! (RFC 6716 section 3.1) instead of a fixed 1024 samples.
//!
//! No I/O and no clock: the caller passes the wall-clock time for
//! `EXT-X-PROGRAM-DATE-TIME`.

mod audio;
mod breaks;
mod concert;
mod retention;
mod window;

use std::collections::VecDeque;
use std::sync::{Arc, Weak};
use std::time::{Duration, SystemTime};

use bytes::{Bytes, BytesMut};
use sapflow_core::fragment::FragmentQuota;

use crate::codec::{AacConfig, AudioConfig, H264Config, OpusConfig, VideoConfig};
use crate::fmp4::{self, AUDIO_TRACK, Sample, TrackRun, VIDEO_TIMESCALE, VIDEO_TRACK};
use crate::time::{duration_to_ticks, ticks_to_duration};
use crate::{PartTiming, TargetDuration, TrackSet};

/// fMP4 decode times must not be negative. gohlslib shifts everything by
/// 10 s (`fmp4StartDTS`) because its timeline can start before the first
/// keyframe; ours starts at the first keyframe's DTS and drops anything
/// earlier, so no shift is needed and recordings start at zero.
const START_OFFSET: Duration = Duration::ZERO;

/// iOS needs the playlist to open with this many gap segments.
pub const LEADING_GAPS: u64 = 7;

/// A player still fetching a segment that ended more than this many target
/// durations before the newest complete one is well behind. Players join about
/// this far back at most; one with a slow round trip can start just past it.
const WELL_BEHIND_TARGETS: u32 = 3;

/// How far short of `MuxerConfig::segment_min` a keyframe may be and still
/// end a video segment: more than a millisecond's rounding, far less than a
/// frame at any usual rate.
const SEGMENT_MIN_SLACK: Duration = Duration::from_millis(10);

/// Charged open-segment video plus retained AAC payload, including pending
/// AAC. Pending video, Bytes backing capacity and TS/PES allocations are
/// separate; this is not a whole-process or allocator/RSS limit.
const MAX_SEGMENT_BYTES: usize = 64 * 1024 * 1024;

/// Entries the live window may hold when keeping three target durations
/// listed (RFC 8216bis 6.2.2) needs more than `MuxerConfig::segment_count`:
/// enough for segments down to a 24th of a two-second target. A window this
/// long is removed from as normal, even below three target durations.
pub const MAX_WINDOW_ENTRIES: usize = 256;

/// Sealed media bytes the live window may hold beyond its first
/// `MuxerConfig::segment_count` entries, for the same rule: one segment's
/// limit.
const MAX_EXTRA_WINDOW_BYTES: usize = MAX_SEGMENT_BYTES;

/// Bytes the muxer may keep for segments that have left the live window,
/// so a part stays fetchable for three target durations after its tag
/// leaves the playlist, and the segment for its Availability Duration
/// (RFC 8216bis 6.2.2): one segment's limit. A segment and its parts share
/// their bytes, which count once. Past it, or past [`MAX_RETAINED_PARTS`]
/// or [`MAX_RETAINED_SEGMENTS`], the oldest go early and
/// [`Muxer::parts_released_early`] and [`Muxer::segments_released_early`]
/// count them.
const MAX_RETAINED_BYTES: usize = MAX_SEGMENT_BYTES;

/// Parts the muxer may keep for segments that have left the live window,
/// for the same rule: three target durations of 20 ms parts at a target
/// of up to 27 s.
pub const MAX_RETAINED_PARTS: usize = 4096;

/// Segments the muxer may keep after they leave the live window, so each
/// stays fetchable for its Availability Duration after it first appeared
/// (RFC 8216bis 6.2.2): four windows at [`MAX_WINDOW_ENTRIES`]. A kept
/// segment and its kept parts share their bytes, which count once towards
/// the same 64 MiB.
pub const MAX_RETAINED_SEGMENTS: usize = 4 * MAX_WINDOW_ENTRIES;

/// A suggested size for a retention pool shared by every stream on one
/// fragment budget ([`Muxer::with_retention_pool`]), and the server's
/// default (`SAPFLOW_MAX_RETAINED_BYTES`): 16 publishers each keeping about
/// 8 MiB (three target durations of parts past the window plus a segment,
/// at 9 Mbit/s with a 2 s target), a quarter more than the server's
/// default 512 MiB fragment budget.
pub const RETENTION_POOL_BYTES: usize = 128 * 1024 * 1024;

/// Pending AAC plus samples in the current unsealed video-led part.
/// A count bound also covers tiny payloads and repeated timestamps.
const MAX_OPEN_AUDIO_SAMPLES: usize = 16_384;

/// Pending video plus duration-known frames in learning or the open part.
/// A count bound also covers empty payloads and repeated DTS.
const MAX_LIVE_VIDEO_SAMPLES: usize = 16_384;

/// Frame durations kept for choosing the part timing.
const MAX_LEARNED_FRAMES: usize = 1024;

/// A gap between video frames (forwards or back) at which the segment ends
/// and video waits for a keyframe. Shorter stalls (one Larix frame lasted
/// 0.367 s over Wi-Fi) are clamped into a held frame instead, which costs
/// no video; this one second is under the headroom `TargetDuration` leaves,
/// so a single clamped stall cannot by itself push a segment past it, and
/// the length rule in `push_video` catches several.
const BREAK_GAP: i64 = 90_000;

/// How far video may run past a cut's new keyframe while audio stamped
/// before it is still awaited: two seconds, past the audio lag FFmpeg's TS
/// muxing leaves in file order (up to 200 ms) and an encoder's (under one
/// second).
const LATE_AUDIO_WINDOW: i64 = 180_000;

/// The most epochs [`Muxer::take_late_audio_loss`] keeps undrained.
const MAX_LATE_LOST: usize = 16;

/// The longest valid Opus packet, 120 ms, in 90 kHz ticks.
const OPUS_MAX_PACKET_TICKS: i64 = 10_800;

/// AAC-LC frames are 1024 samples. A gap of more than three frames between
/// two (the audio stopped) is not given to the frame before it.
const AAC_FRAME: i64 = 1024;

#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub(crate) enum ConcertFallback {
    Deadline,
    AudioGap,
}

// One sample for integer time conversion in addition to 2 ms clock jitter.
fn concert_aac_tolerance(rate: u32) -> i64 {
    i64::from(rate / 500) + 1
}

/// Settings for a [`Muxer`].
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct MuxerConfig {
    /// A segment is cut at the first keyframe after it has lasted this long,
    /// or at a complete AAC frame or Opus packet boundary for audio-only.
    /// Default 1 s.
    pub segment_min: Duration,
    /// The shortest nominal part, from which `PART-TARGET` is derived (see
    /// [`PartTiming`]). Default 200 ms.
    pub part_min: Duration,
    /// Segments kept in the playlist, gaps included. At least 7. More are
    /// kept when removing one would leave the playlist lasting less than
    /// three target durations (RFC 8216bis 6.2.2's segment rule), up to
    /// [`MAX_WINDOW_ENTRIES`] entries and 64 MiB of media beyond these.
    /// A segment's parts stay fetchable for three target durations of
    /// published media after their tags leave the playlist, and a removed
    /// segment for its Availability Duration (6.2.2), whatever this is,
    /// within [`MAX_RETAINED_PARTS`] parts, [`MAX_RETAINED_SEGMENTS`]
    /// segments and 64 MiB beyond the window.
    pub segment_count: usize,
    /// The most media the window keeps, beside `segment_count`: while the
    /// segments after the oldest still last at least this long, the oldest
    /// goes. Segment length follows the encoder's keyframe interval, so
    /// without it a long interval multiplies what `segment_count` segments
    /// hold (24 segments of 8 s are 192 s of media). Never below
    /// [`LEADING_GAPS`] entries, the fewest the window may list (iOS opens
    /// with that many gaps), or three target durations (RFC 8216bis 6.2.2).
    /// Default none: `segment_count` alone, as in 0.2.0-rc.1.
    pub window: Option<Duration>,
}

impl Default for MuxerConfig {
    fn default() -> Self {
        Self {
            segment_min: Duration::from_secs(1),
            part_min: Duration::from_millis(200),
            segment_count: 24,
            window: None,
        }
    }
}

/// Immutable initialization identity, shared by every part of one codec epoch.
#[derive(Debug)]
pub struct Initialization {
    /// Codec epoch number: 0 for the first, one more after each
    /// reconfiguration. It names the init segment's URI.
    pub id: u64,
    /// The init segment: `ftyp` + `moov`.
    pub data: Bytes,
}

/// One LL-HLS partial segment (`EXT-X-PART`): a `moof` + `mdat` fragment.
#[derive(Debug)]
pub struct Part {
    /// The init segment of the codec epoch this part belongs to.
    pub initialization: Arc<Initialization>,
    /// Counts parts across the whole stream, not within a segment. It names the
    /// part's URI.
    pub id: u64,
    /// What the playlist says: never above `PART-TARGET`.
    pub duration: Duration,
    /// Media time from this part's start to the next part's start. Equal to
    /// `duration` unless a long frame was clamped to fit the part target
    /// or sound started late in a picture hold. It includes that gap. The
    /// spans of a segment's parts add up to the segment's duration, except
    /// where the run then ended: its segment ends with its media, so its
    /// last part's span can run past the segment's end (a part is sealed,
    /// and shared, before the run is known to end). The time of a part's
    /// media is in its own fragment.
    pub span: Duration,
    /// Whether the part can be decoded independently (`INDEPENDENT=YES`): a
    /// video keyframe, or complete audio-only AAC frames or Opus packets.
    pub independent: bool,
    /// The first sealed part after a cut that rebased the media clock.
    pub recording_cut: Option<RecordingCut>,
    /// The part's `moof` + `mdat` fragment.
    pub data: Bytes,
}

/// A file-timeline boundary produced by a muxer clock rebase.
#[derive(Debug, Clone, Copy)]
pub struct RecordingCut {
    /// Resumed presentation time in the muxer's 90 kHz clock.
    pub pts_90khz: u64,
    /// Media time removed by a forward rebase after reported transport damage.
    /// Across other cuts, continuity of the input clock is unverified.
    pub skipped: Option<Duration>,
}

#[derive(Debug, Clone, Copy)]
struct Rebase {
    end: i64,
    continuous_clock: bool,
}

impl Rebase {
    fn unknown(end: i64) -> Self {
        Self {
            end,
            continuous_clock: false,
        }
    }
}

/// Immutable segment bytes in fragment order, sharing each part's allocation.
/// Cloning this value shares the chunk-handle array and copies no payloads.
/// Consumers stream the chunks in order, using [`Self::len`] for the full body.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct SegmentData {
    chunks: Arc<[Bytes]>,
    len: usize,
}

impl From<Bytes> for SegmentData {
    fn from(bytes: Bytes) -> Self {
        Self {
            len: bytes.len(),
            chunks: Arc::new([bytes]),
        }
    }
}

impl SegmentData {
    pub(crate) fn from_fragment(len: usize, chunks: impl Iterator<Item = Bytes>) -> Self {
        let chunks: Arc<[Bytes]> = chunks.collect();
        debug_assert_eq!(
            checked_segment_len(chunks.iter().map(Bytes::len)),
            Some(len)
        );
        Self { chunks, len }
    }

    /// Retains existing chunks, including empty chunks, in order. Returns
    /// `None` if their combined byte length cannot be represented by `usize`.
    /// Only chunk metadata is moved; no encoded payload is copied or joined.
    pub fn from_chunks(chunks: Vec<Bytes>) -> Option<Self> {
        let len = checked_segment_len(chunks.iter().map(Bytes::len))?;
        Some(Self {
            chunks: chunks.into(),
            len,
        })
    }

    /// Total encoded bytes across every chunk, suitable for Content-Length.
    pub fn len(&self) -> usize {
        self.len
    }

    /// Whether the complete body has no encoded bytes.
    pub fn is_empty(&self) -> bool {
        self.len == 0
    }

    /// Immutable fragment handles in wire order. Empty chunks are permitted;
    /// streaming consumers must skip them without emitting extra body bytes.
    pub fn chunks(&self) -> &[Bytes] {
        &self.chunks
    }
}

fn checked_segment_len(mut lengths: impl Iterator<Item = usize>) -> Option<usize> {
    lengths.try_fold(0usize, usize::checked_add)
}

/// One complete segment: immutable parts and their shared fragmented body.
#[derive(Debug)]
pub struct Segment {
    /// The init segment of the codec epoch this segment belongs to.
    pub initialization: Arc<Initialization>,
    /// The media sequence number. It names the segment's URI; a stream's first
    /// segment is [`LEADING_GAPS`].
    pub id: u64,
    /// How long the segment lasts (`EXTINF`).
    pub duration: Duration,
    /// Wall-clock start of the segment, as `EXT-X-PROGRAM-DATE-TIME` prints it.
    pub start: SystemTime,
    /// Follows a break (a stall, a late keyframe, a jump in time): the
    /// playlist puts `EXT-X-DISCONTINUITY` before it.
    pub discontinuity: bool,
    /// The segment's parts, in order.
    pub parts: Vec<Arc<Part>>,
    /// The whole segment in wire order, sharing the parts' payload storage.
    /// This pre-release API replaces a joined Bytes allocation. Consumers must
    /// stream the chunks; constructing a flat buffer per viewer defeats sharing.
    pub data: SegmentData,
}

/// A real segment from its entry until its parts and the segment itself are
/// freed: when its part tags left the playlist, when it first appeared and
/// the longest playlist that listed it, and what it holds.
#[derive(Debug, Clone)]
struct Tagged {
    /// Its media sequence number.
    msn: u64,
    /// One past its last part id.
    end_part: u64,
    /// The published edge when the playlist stopped listing its parts.
    left: Option<Duration>,
    /// The published edge when it first appeared in the playlist.
    appeared: Duration,
    /// Its `EXTINF` duration.
    duration: Duration,
    /// The longest playlist, as a total of `EXTINF`, that has listed it.
    longest: Duration,
    /// Kept after it leaves the window, until its Availability Duration
    /// has passed.
    segment: Option<Arc<Segment>>,
    /// Its codec epoch.
    epoch: u64,
    /// Its parts' charges have moved from the live budget to the
    /// retention pool, or there is no budget.
    pooled: bool,
    /// Its parts have been freed.
    parts_freed: bool,
    bytes: usize,
    parts: usize,
}

/// A sealed part as the muxer holds it, with its allocation's charge when
/// there is a fragment budget.
#[derive(Debug, Clone)]
struct Held {
    part: Arc<Part>,
    tracks: TrackSet,
    charge: Option<Arc<crate::fragment::Charge>>,
}

/// One slot in the playlist window.
#[derive(Debug, Clone)]
pub enum Entry {
    /// A placeholder for a segment that does not exist, written as
    /// `EXT-X-GAP`. iOS needs [`LEADING_GAPS`] of them before the first real
    /// segment.
    Gap {
        /// The `EXTINF` duration; the leading gaps copy the first segment's.
        duration: Duration,
    },
    /// A real segment.
    Segment(Arc<Segment>),
}

impl Entry {
    /// The entry's `EXTINF` duration.
    pub fn duration(&self) -> Duration {
        match self {
            Self::Gap { duration } => *duration,
            Self::Segment(s) => s.duration,
        }
    }
}

/// What a push changed, so the caller knows whether to wake viewers.
#[derive(Debug, Default, Clone, Copy, PartialEq, Eq)]
pub struct Update {
    /// A part was closed.
    pub part: bool,
    /// A segment was closed.
    pub segment: bool,
    /// A reconnected encoder starts a new initialization/recording epoch.
    /// The presentation's numbering, timing targets and retained media persist.
    pub restarted: bool,
    /// Definite input continuity failure within a run. Intentional detach or
    /// codec-epoch replacement is not loss; a file containing a failed run
    /// must not later be presented as a complete recording. It excludes
    /// late audio dropped after a cut on a continuing clock, which belongs
    /// to the epoch the cut ended: see [`Muxer::take_late_audio_loss`].
    pub media_loss: bool,
}

impl Update {
    /// Whether anything changed.
    pub fn any(self) -> bool {
        self.part || self.segment || self.restarted || self.media_loss
    }

    /// Folds `other` in: each flag is set if it is set in either.
    pub fn merge(&mut self, other: Update) {
        self.part |= other.part;
        self.segment |= other.segment;
        self.restarted |= other.restarted;
        self.media_loss |= other.media_loss;
    }
}

/// The answer to a media playlist request.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Readiness {
    /// Serve the playlist now.
    Ready,
    /// Hold the request until the segment or part it names exists, or until
    /// the stream has a first segment to serve.
    Wait,
    /// The request cannot be met: `_HLS_part` without `_HLS_msn`, or an
    /// `_HLS_msn` more than one segment past the one being written.
    BadRequest,
}

/// The answer to a part request.
#[derive(Debug, Clone)]
pub enum PartLookup {
    /// The part, which is in the window or still kept three target
    /// durations after its tag left the playlist.
    Found(Arc<Part>),
    /// The part the preload hint points at: wait for it.
    Next,
    /// The part is not served: too old, or never produced.
    Missing,
}

/// Why the muxer refused media.
#[derive(Debug, Clone)]
pub enum MuxError {
    /// The shared immutable encoded-backing budget cannot admit an allocation.
    FragmentLimit,
    /// The charged open media passed 64 MiB, live audio or video entries
    /// exceeded their separate 16,384 limits, or fragment lengths cannot
    /// be represented.
    SegmentTooLarge,
    /// The requested topology has no supported media tracks.
    InvalidTracks,
    /// The audio configuration or resulting part timing is unsupported, or
    /// an Opus packet is malformed (RFC 6716 section 3.4).
    InvalidAudio,
    /// An AAC timestamp or decode-time calculation is outside its valid range.
    Timestamp,
}

#[derive(Debug)]
struct Pending {
    dts: i64,
    cts: i32,
    sync: bool,
    data: Bytes,
    /// Audio only: the frame's own duration in samples (1024 for AAC, the
    /// TOC duration for Opus), used when the next timestamp leaves a gap.
    samples: i64,
}

/// A video frame whose duration is known (the next one has arrived).
#[derive(Debug)]
struct Frame {
    dts: i64,
    next_dts: i64,
    cts: i32,
    sync: bool,
    data: Bytes,
}

/// The late-audio window a cut on a continuing clock opens, in output time.
#[derive(Debug, Clone, Copy)]
struct LateAudio {
    /// The epoch (init id) the audio belongs to: the one the cut ended.
    epoch: u64,
    /// Half-way through the last audio frame the old run had.
    floor: i64,
    /// The new run's first keyframe.
    keyframe: i64,
    /// The new run's first part has closed: late audio has no part left
    /// that it may join, and is dropped.
    closed: bool,
    /// The end of the audio taken since the cut (or before it).
    reached: i64,
    /// One audio frame, the shortfall forgiven when the window is closed
    /// before audio reaches the keyframe.
    frame: i64,
    /// Late frames dropped.
    dropped: u64,
}

#[derive(Debug)]
struct OpenSegment {
    initialization: Arc<Initialization>,
    id: u64,
    start_dts: i64,
    start: SystemTime,
    /// One wall-clock/media-clock association for this continuous run.
    /// Packet arrival jitter must not create a new association per segment.
    wall_origin: (i64, SystemTime),
    parts: Vec<Arc<Part>>,
    bytes: usize,
    /// AAC staged in this video-led segment, including carried samples.
    /// The pending AAC frame is reserved separately before admission.
    audio_bytes: usize,
    discontinuity: bool,
    /// Where the sealed parts' media ends: the last one's start plus its
    /// duration, before any hole a clamped frame left after it.
    media_end: i64,
}

/// The last part actually admitted to the window. A segment rotation,
/// a refused init or an unsealed suffix must not reset this clock.
#[derive(Debug, Clone, Copy)]
struct SealedClock {
    end: i64,
    presented_end: Option<i64>,
}

#[derive(Debug)]
struct OpenPart {
    id: u64,
    start_dts: i64,
    video: Vec<Sample>,
    video_base: u64,
    audio: Vec<Sample>,
    /// Per audio sample: its start on the 90 kHz timeline, and its decode
    /// time in the audio timescale.
    audio_times: Vec<(i64, u64)>,
    independent: bool,
}

impl OpenPart {
    fn new(id: u64, start_dts: i64) -> Self {
        Self {
            id,
            start_dts,
            video: Vec::new(),
            video_base: 0,
            audio: Vec::new(),
            audio_times: Vec::new(),
            independent: false,
        }
    }

    /// A fragment stores one audio decode time followed by durations.
    /// After a gap later wire stamps need not equal the stored clock.
    fn audio_end(&self, range: std::ops::Range<usize>) -> Option<u64> {
        if range.is_empty() {
            return None;
        }
        let base = self.audio_times.get(range.start)?.1;
        self.audio.get(range)?.iter().try_fold(base, |at, sample| {
            at.checked_add(u64::from(sample.duration))
        })
    }

    fn audio_before(&self, end: i64) -> usize {
        self.audio_times
            .iter()
            .position(|&(at, _)| at >= end)
            .unwrap_or(self.audio.len())
    }
}

/// Audio decode time is an exact count of samples: 1024 per AAC-LC frame, or
/// each Opus packet's TOC duration. Input timestamps only detect a break;
/// rounding a 90 kHz timestamp on every frame must not accumulate drift at
/// 44.1 kHz.
#[derive(Debug)]
struct AudioRun {
    input_origin: i64,
    samples: i64,
    next_sample: i64,
    /// Opus only: where the next packet's timestamp should be, the last
    /// packet's timestamp plus its TOC duration. AAC compares each frame
    /// with the run's origin and sample count instead.
    next_input: Option<i64>,
}

/// Input scratch only. Frozen prefixes pin their allocation until the
/// corresponding part closes. Never reclaim while a pending frame uses it.
#[derive(Debug, Default)]
struct PayloadBuffers {
    active: BytesMut,
    previous: BytesMut,
}

impl PayloadBuffers {
    const SIZE: usize = 64 * 1024;

    fn copy(&mut self, payload: &[u8]) -> Bytes {
        if payload.len() > Self::SIZE / 4 || payload.is_empty() {
            return Bytes::copy_from_slice(payload);
        }
        if self.active.capacity() < payload.len() && !self.active.try_reclaim(Self::SIZE) {
            std::mem::swap(&mut self.active, &mut self.previous);
            if !self.active.try_reclaim(Self::SIZE) {
                self.active = BytesMut::with_capacity(Self::SIZE);
            }
        }
        self.active.extend_from_slice(payload);
        self.active.split().freeze()
    }
}

/// The segmenter for one stream: media samples in, parts and segments out, with
/// a bounded recent window retained for playlists and HTTP. Audio-only requires
/// the explicit checked [`Muxer::audio_only`] constructor.
#[derive(Debug)]
pub struct Muxer {
    buffers: PayloadBuffers,
    cfg: MuxerConfig,
    video: Option<VideoConfig>,
    audio: Option<AudioConfig>,
    audio_run: Option<AudioRun>,
    audio_end: Option<i64>,
    init: Arc<Initialization>,
    fragment_quota: Option<Arc<FragmentQuota>>,
    fragment_refused: bool,
    epoch_first_part_id: u64,

    pending_video: Option<Pending>,
    pending_audio: Option<Pending>,
    /// The duration the last video frame was given, from the frame after
    /// it: what the held frame gets when an interrupt ends the run.
    last_frame_ticks: Option<i64>,
    /// Audio a cut on a continuing clock took from the old run's last part
    /// (it lies past that part's end), with its output time and sample
    /// position, for the next run's first part.
    carried_audio: Vec<((i64, u64), Sample)>,
    /// The run after a cut opens its first part at its keyframe, so audio
    /// that arrives before its second frame has a part to join.
    open_at_keyframe: bool,
    /// After a cut on a clock that carries on, until audio reaches the new
    /// keyframe: audio stamped before it may still arrive (see
    /// [`Muxer::late_audio_epoch`]).
    late_audio: Option<LateAudio>,
    /// The codec epochs (init ids) that lost late audio since
    /// [`Muxer::take_late_audio_loss`] last ran.
    late_lost: Vec<u64>,
    /// Late audio frames dropped, ever.
    late_dropped: u64,
    /// The media sequence number from which renders list part tags. It
    /// never goes back, so a part tag a render removed is never listed
    /// again (RFC 8216bis 6.2.1), even when the edge steps back at a run
    /// that ended with its media after a clamped part. Atomic because the
    /// renders that move it read the muxer.
    part_tags_floor: std::sync::atomic::AtomicU64,
    /// Test bookkeeping: the segments a run end closed, since the last
    /// [`Muxer::take_run_ends`].
    #[cfg(any(test, feature = "testing"))]
    run_ends: Vec<u64>,
    /// Where the old run ended, after a cut on a continuing clock and
    /// until the new keyframe arrives: an interrupt in between resumes the
    /// next run there.
    cut_end: Option<i64>,
    /// The start and end, in output time, of the last audio frame a
    /// video-led run took.
    placed_audio: Option<(i64, i64)>,

    entries: VecDeque<Entry>,
    media_sequence: u64,
    /// Parts of every real segment in `entries` and of the open segment,
    /// oldest first, after those still kept for segments that have left
    /// (see `tagged`). Part ids are contiguous.
    parts: VecDeque<Held>,
    /// The retention pool of the fragment budget, which what is kept past
    /// the window is charged to.
    retention_pool: Option<Arc<FragmentQuota>>,
    /// Each init with a charge, for as long as a part or segment holds it.
    /// Both weak, so that this list never keeps a charge alive.
    inits: Vec<(Weak<Initialization>, Weak<crate::fragment::Charge>)>,
    /// Every `EXTINF` the window has listed, gaps included. With the open
    /// parts' spans, the published edge that part tags and part retention
    /// are measured back from.
    published: Duration,
    /// Each real segment from its entry until its parts are freed, oldest
    /// first.
    tagged: VecDeque<Tagged>,
    /// Bytes, parts and segments kept for segments that have left the
    /// window.
    retained: (usize, usize, usize),
    /// Parts freed before three target durations had passed since their
    /// tags left, because a cap or the retention pool needed the room.
    parts_released_early: u64,
    /// Segments freed before their Availability Duration had passed, for
    /// the same reasons.
    segments_released_early: u64,
    next_segment: Option<OpenSegment>,
    part: Option<OpenPart>,
    next_part_id: u64,
    /// Audio access units sealed across all parts, including expired ones.
    sealed_audio: u64,
    sealed_clock: Option<SealedClock>,

    /// Set when the first segment completes; never changes after.
    timing: Option<PartTiming>,
    /// The first segment's video frames, held until the timing is chosen
    /// and then cut into parts. Nothing is served before then.
    learning: Vec<Frame>,
    /// Set by the first segment; never changes after.
    target: Option<TargetDuration>,
    /// Added to every input timestamp (90 kHz): changes at each break so
    /// output time carries on where the last segment ended.
    offset: i64,
    /// After a break: the output time the next keyframe is moved to.
    rebase_to: Option<Rebase>,
    recording_cut: Option<RecordingCut>,
    /// The latest presentation end of any video frame placed so far, in
    /// output time. A resuming keyframe is never presented before it.
    presented_end: Option<i64>,
    /// After a break: audio before this output time is dropped.
    audio_floor: i64,
    /// The next segment to open follows a break.
    discontinuity_next: bool,
    /// Discontinuities that have left the window.
    discontinuity_sequence: u64,
    /// Breaks since the stream started (stalls, jumps, reconnects).
    breaks: u64,
    /// Ingest dropped video after transport damage, so the next gap is
    /// frames it withheld on a timeline that is still intact.
    hold_gap: bool,
    concert_audio: bool,
    /// During the initial AAC epoch a recovering encoder can be sending
    /// complete inter pictures even while no decodable IDR has arrived.
    /// Measure their elementary rate over half-second or longer intervals.
    concert_pictures: Option<(i64, u64, u64)>,
    /// The last picture is sealed. AAC continues in the same segment
    /// while ingest waits for another IDR on this transport clock.
    concert_pause: bool,
    /// The live window lists less than three target durations because the
    /// byte cap forced a removal (see [`Muxer::window_byte_capped`]).
    window_byte_capped: bool,
}

impl Muxer {
    /// A muxer for H.264 video and optional AAC audio. The init segment (codec
    /// epoch 0) is built here, and `segment_count` is raised to at least
    /// [`LEADING_GAPS`].
    pub fn new(cfg: MuxerConfig, video: H264Config, audio: Option<AacConfig>) -> Self {
        let init = fmp4::init_segment(&video, audio.as_ref());
        Self::with_tracks(
            cfg,
            Some(VideoConfig::H264(video)),
            audio.map(AudioConfig::Aac),
            init,
        )
    }

    /// An explicit AAC-only declaration is required at ingest; an AAC sequence
    /// header alone must not turn an ordinary video publication into radio.
    pub fn audio_only(cfg: MuxerConfig, audio: AacConfig) -> Result<Self, MuxError> {
        Self::validate_aac(audio)?;
        let init = fmp4::init_segment_for_tracks(None, Some(&audio), Duration::ZERO)
            .ok_or(MuxError::InvalidTracks)?;
        Ok(Self::with_tracks(
            cfg,
            None,
            Some(AudioConfig::Aac(audio)),
            init,
        ))
    }

    /// Builds a muxer whose init and fragment allocations share one byte domain.
    /// Whole encoded Vec capacities are admitted before any bytes are published.
    /// Clones and slices keep the same charge through their final payload owner.
    pub fn with_fragment_quota(
        cfg: MuxerConfig,
        video: Option<H264Config>,
        audio: Option<AacConfig>,
        quota: Arc<FragmentQuota>,
    ) -> Result<Self, MuxError> {
        Self::with_audio_config(cfg, video, audio.map(AudioConfig::Aac), Some(quota))
    }

    /// A muxer for optional H.264 video and optional audio of either codec,
    /// with or without a shared fragment budget (see
    /// [`Muxer::with_fragment_quota`]). At least one track is required, and
    /// audio-only needs supported audio. AAC is checked exactly as by the
    /// AAC constructors; an Opus configuration must be mono or stereo.
    pub fn with_audio_config(
        cfg: MuxerConfig,
        video: Option<H264Config>,
        audio: Option<AudioConfig>,
        quota: Option<Arc<FragmentQuota>>,
    ) -> Result<Self, MuxError> {
        Self::with_video_config(cfg, video.map(VideoConfig::H264), audio, quota)
    }

    /// A muxer for optional video (AVC, HEVC or AV1) and optional audio (AAC
    /// or Opus), with or without a shared fragment budget. At least one track
    /// is required, and audio-only needs supported audio.
    pub fn with_video_config(
        cfg: MuxerConfig,
        video: Option<VideoConfig>,
        audio: Option<AudioConfig>,
        quota: Option<Arc<FragmentQuota>>,
    ) -> Result<Self, MuxError> {
        if video.is_none() {
            Self::validate_audio(audio.ok_or(MuxError::InvalidTracks)?)?;
        } else if let Some(AudioConfig::Opus(opus)) = audio {
            Self::validate_opus(opus)?;
        }
        let (init, charge) = fmp4::init_charged_configs(
            video.as_ref(),
            audio.as_ref(),
            video.is_none().then_some(0),
            quota.as_ref(),
        )
        .map_err(|_| MuxError::FragmentLimit)?;
        if init.is_empty() {
            return Err(MuxError::InvalidTracks);
        }
        let mut muxer = Self::with_tracks(cfg, video, audio, init);
        muxer.fragment_quota = quota;
        if let Some(charge) = charge {
            muxer
                .inits
                .push((Arc::downgrade(&muxer.init), Arc::downgrade(&charge)));
        }
        Ok(muxer)
    }

    pub(crate) fn fragment_quota(&self) -> Option<Arc<FragmentQuota>> {
        self.fragment_quota.clone()
    }

    /// Turns on retention for RFC 8216bis 6.2.2: parts stay fetchable for
    /// three target durations after their tags leave the playlist, and
    /// segments for their Availability Duration, and what is kept past the
    /// window is charged to `pool` instead of the fragment budget, so that
    /// it never takes room from live media. Give every muxer on one budget
    /// the same pool to bound what they keep together: memory is then the
    /// budget plus the pool. Without a pool, media leaves with the window,
    /// as in 0.2.0-rc.1. A muxer without a fragment budget has nothing to
    /// charge, so only the per-stream caps (64 MiB, [`MAX_RETAINED_PARTS`],
    /// [`MAX_RETAINED_SEGMENTS`]) bound what it keeps. Set it before
    /// pushing media.
    pub fn with_retention_pool(mut self, pool: Arc<FragmentQuota>) -> Self {
        self.retention_pool = Some(pool);
        self
    }

    pub(crate) fn shared_retention_pool(&self) -> Option<Arc<FragmentQuota>> {
        self.retention_pool.clone()
    }

    pub(crate) fn resume_fragment_admission(&mut self) {
        if self.fragment_refused {
            self.interrupt(SystemTime::UNIX_EPOCH);
            self.fragment_refused = false;
        }
    }

    fn check_fragment_admission(&self) -> Result<(), MuxError> {
        if self.fragment_refused {
            Err(MuxError::FragmentLimit)
        } else {
            Ok(())
        }
    }

    fn validate_audio(audio: AudioConfig) -> Result<(), MuxError> {
        match audio {
            AudioConfig::Aac(aac) => Self::validate_aac(aac),
            AudioConfig::Opus(opus) => Self::validate_opus(opus),
        }
    }

    fn validate_opus(opus: OpusConfig) -> Result<(), MuxError> {
        if opus.is_supported() {
            Ok(())
        } else {
            Err(MuxError::InvalidAudio)
        }
    }

    fn validate_aac(audio: AacConfig) -> Result<(), MuxError> {
        if audio.object_type != 2
            || !(1..=2).contains(&audio.channels)
            || audio.sample_rate > u32::from(u16::MAX)
            || AacConfig::from_audio_specific_config(&audio.audio_specific_config()) != Some(audio)
        {
            return Err(MuxError::InvalidAudio);
        }
        Ok(())
    }

    fn with_tracks(
        cfg: MuxerConfig,
        video: Option<VideoConfig>,
        audio: Option<AudioConfig>,
        init: Bytes,
    ) -> Self {
        Self {
            cfg: MuxerConfig {
                segment_count: cfg.segment_count.max(LEADING_GAPS as usize),
                ..cfg
            },
            video,
            audio,
            audio_run: None,
            audio_end: None,
            init: Arc::new(Initialization { id: 0, data: init }),
            buffers: PayloadBuffers::default(),
            fragment_quota: None,
            fragment_refused: false,
            epoch_first_part_id: 0,
            pending_video: None,
            pending_audio: None,
            last_frame_ticks: None,
            carried_audio: Vec::new(),
            open_at_keyframe: false,
            late_audio: None,
            late_lost: Vec::new(),
            late_dropped: 0,
            part_tags_floor: std::sync::atomic::AtomicU64::new(0),
            #[cfg(any(test, feature = "testing"))]
            run_ends: Vec::new(),
            cut_end: None,
            placed_audio: None,
            entries: VecDeque::new(),
            media_sequence: 0,
            parts: VecDeque::new(),
            retention_pool: None,
            inits: Vec::new(),
            published: Duration::ZERO,
            tagged: VecDeque::new(),
            retained: (0, 0, 0),
            parts_released_early: 0,
            segments_released_early: 0,
            next_segment: None,
            part: None,
            next_part_id: 0,
            sealed_audio: 0,
            sealed_clock: None,
            timing: None,
            learning: Vec::new(),
            target: None,
            offset: duration_to_ticks(START_OFFSET, VIDEO_TIMESCALE),
            rebase_to: None,
            recording_cut: None,
            presented_end: None,
            audio_floor: 0,
            discontinuity_next: false,
            discontinuity_sequence: 0,
            breaks: 0,
            hold_gap: false,
            concert_audio: false,
            concert_pictures: None,
            concert_pause: false,
            window_byte_capped: false,
        }
    }

    /// Every field of the muxer as text, for checks that a refused push
    /// changes nothing: sealed and pending media by id, timing and length
    /// rather than by content. For tests, and for the fuzz targets through
    /// the `testing` feature; not part of the API.
    #[cfg(any(test, feature = "testing"))]
    #[doc(hidden)]
    pub fn internal_state(&self) -> String {
        // No `..`: a new field must be added here, or this stops compiling.
        let Self {
            buffers: _, // spare input capacity carries no media state
            cfg,
            video,
            audio,
            audio_run,
            audio_end,
            init,
            fragment_quota,
            fragment_refused,
            epoch_first_part_id,
            pending_video,
            pending_audio,
            last_frame_ticks,
            carried_audio,
            open_at_keyframe,
            late_audio,
            late_lost,
            late_dropped,
            part_tags_floor,
            run_ends: _,
            cut_end,
            placed_audio,
            entries,
            media_sequence,
            parts,
            retention_pool,
            inits,
            published,
            tagged,
            retained,
            parts_released_early,
            segments_released_early,
            next_segment,
            part,
            next_part_id,
            sealed_audio,
            sealed_clock,
            timing,
            learning,
            target,
            offset,
            rebase_to,
            recording_cut,
            presented_end,
            audio_floor,
            discontinuity_next,
            discontinuity_sequence,
            breaks,
            hold_gap,
            concert_audio,
            concert_pictures,
            concert_pause,
            window_byte_capped,
        } = self;
        let pending = |p: &Option<Pending>| {
            p.as_ref()
                .map(|p| (p.dts, p.cts, p.sync, p.data.len(), p.samples))
        };
        let sample = |s: &Sample| (s.duration, s.cts, s.sync, s.data.len());
        let sealed = |p: &Arc<Part>| {
            (
                p.initialization.id,
                p.id,
                p.duration,
                p.span,
                p.independent,
                p.data.len(),
            )
        };
        let entries: Vec<_> = entries
            .iter()
            .map(|e| match e {
                Entry::Gap { duration } => (None, *duration, Vec::new()),
                Entry::Segment(s) => (
                    Some((
                        s.initialization.id,
                        s.id,
                        s.start,
                        s.discontinuity,
                        s.data.len(),
                    )),
                    s.duration,
                    s.parts.iter().map(sealed).collect(),
                ),
            })
            .collect();
        let parts: Vec<_> = parts
            .iter()
            .map(|h| (sealed(&h.part), h.charge.as_ref().map(|c| c.kept())))
            .collect();
        let retention_pool = retention_pool.as_ref().map(|q| q.used());
        let inits: Vec<_> = inits
            .iter()
            .map(|(init, charge)| {
                (
                    init.upgrade().map(|i| i.id),
                    charge.upgrade().map(|c| c.kept()),
                )
            })
            .collect();
        let tagged: Vec<_> = tagged
            .iter()
            .map(|t| {
                (
                    t.msn,
                    t.end_part,
                    t.left,
                    t.appeared,
                    t.duration,
                    t.longest,
                    t.segment.as_ref().map(|s| (s.id, s.data.len())),
                    t.epoch,
                    t.pooled,
                    t.parts_freed,
                    t.bytes,
                    t.parts,
                )
            })
            .collect();
        let next_segment = next_segment.as_ref().map(|s| {
            (
                s.initialization.id,
                s.id,
                s.start_dts,
                s.start,
                s.wall_origin,
                s.parts.iter().map(sealed).collect::<Vec<_>>(),
                s.bytes,
                s.audio_bytes,
                s.discontinuity,
                s.media_end,
            )
        });
        let part = part.as_ref().map(|p| {
            (
                p.id,
                p.start_dts,
                p.video.iter().map(sample).collect::<Vec<_>>(),
                p.video_base,
                p.audio.iter().map(sample).collect::<Vec<_>>(),
                p.audio_times.clone(),
                p.independent,
            )
        });
        let learning: Vec<_> = learning
            .iter()
            .map(|f| (f.dts, f.next_dts, f.cts, f.sync, f.data.len()))
            .collect();
        format!(
            "{cfg:?} {video:?} {audio:?} {audio_run:?} {audio_end:?} {} {} \
             {fragment_refused} {epoch_first_part_id} {:?} {:?} {entries:?} \
             {media_sequence} {parts:?} {retention_pool:?} {inits:?} {published:?} \
             {tagged:?} {retained:?} \
             {parts_released_early} {segments_released_early} {next_segment:?} \
             {part:?} {next_part_id} {sealed_audio} {sealed_clock:?} \
             {timing:?} {learning:?} {target:?} {offset} {rebase_to:?} {recording_cut:?} \
             {presented_end:?} {audio_floor} {discontinuity_next} \
             {discontinuity_sequence} {breaks} {hold_gap} {concert_audio} {concert_pictures:?} {concert_pause} {window_byte_capped} \
             {last_frame_ticks:?} {:?} {open_at_keyframe} {late_audio:?} {late_lost:?} {late_dropped} {part_tags_floor:?} \
             {cut_end:?} {placed_audio:?}",
            init.id,
            init.data.len(),
            pending(pending_video),
            pending(pending_audio),
            carried_audio
                .iter()
                .map(|(at, s)| (*at, sample(s)))
                .collect::<Vec<_>>(),
        ) + &format!(" {:?}", fragment_quota.as_ref().map(|q| q.used()))
    }

    /// Whether the live window now lists less than three target durations
    /// because its 64 MiB byte cap forced a removal (RFC 8216bis 6.2.2 gives
    /// way to the cap). A playlist cannot show this, unlike the entry cap,
    /// which shows as [`MAX_WINDOW_ENTRIES`] entries listed: pass it to
    /// [`crate::playlist::RuleCheck::check_with_byte_cap`]. It clears once
    /// the window lists three target durations again, or lists that many
    /// entries.
    pub fn window_byte_capped(&self) -> bool {
        self.window_byte_capped
    }

    /// Parts freed before three target durations had passed since their
    /// tags left the playlist (RFC 8216bis 6.2.2), since the stream began:
    /// kept past the window, they went early because more than 64 MiB,
    /// [`MAX_RETAINED_PARTS`] parts or [`MAX_RETAINED_SEGMENTS`] segments
    /// were kept, or because the retention pool
    /// ([`RETENTION_POOL_BYTES`]) was full. Zero while every part removed from
    /// the playlist stays fetchable for three target durations of
    /// published media.
    pub fn parts_released_early(&self) -> u64 {
        self.parts_released_early
    }

    /// Segments freed before their Availability Duration had passed since
    /// they first appeared in the playlist (RFC 8216bis 6.2.2), since the
    /// stream began, for the same reasons as
    /// [`Muxer::parts_released_early`]. Zero while every removed segment
    /// stays fetchable for that long in published media.
    pub fn segments_released_early(&self) -> u64 {
        self.segments_released_early
    }

    /// The current H.264 video configuration, or `None` for non-H.264 or audio-only epochs.
    pub fn video(&self) -> Option<&H264Config> {
        self.video.as_ref().and_then(VideoConfig::h264)
    }

    /// The current video configuration (H.264, HEVC or AV1), or `None` for an audio-only epoch.
    pub fn video_config(&self) -> Option<&VideoConfig> {
        self.video.as_ref()
    }

    /// The non-empty track topology represented by the current initialization.
    pub fn tracks(&self) -> TrackSet {
        if self.video.is_none() {
            TrackSet::AudioOnly
        } else if self.audio.is_some() {
            TrackSet::AudioVideo
        } else {
            TrackSet::VideoOnly
        }
    }

    /// The AAC configuration in the current codec epoch, or `None` for video
    /// only and for an Opus track (see [`Muxer::audio_config`]).
    pub fn audio(&self) -> Option<&AacConfig> {
        self.audio.as_ref().and_then(AudioConfig::aac)
    }

    /// The audio track's configuration in the current codec epoch, AAC or
    /// Opus, or `None` for video only.
    pub fn audio_config(&self) -> Option<&AudioConfig> {
        self.audio.as_ref()
    }

    /// The current init segment: `ftyp` + `moov`.
    pub fn init(&self) -> &Bytes {
        &self.init.data
    }

    /// The codec epoch (init id) whose audio may still arrive late: after
    /// [`Muxer::reconfigure_with_audio_at`] has cut that epoch's run with its
    /// audio short of the new keyframe, until audio stamped at or after the
    /// keyframe arrives, video runs two seconds past it, the audio changes,
    /// or the next cut or interrupt. Audio stamped before the keyframe joins
    /// the new run's first part while that is open, and is dropped after.
    /// A recording of the epoch should not be finished while this names it,
    /// so that [`Muxer::take_late_audio_loss`] can still mark it.
    pub fn late_audio_epoch(&self) -> Option<u64> {
        self.late_audio.map(|late| late.epoch)
    }

    /// The codec epochs (init ids) that have lost audio stamped before a
    /// cut's keyframe since the last call: dropped as it arrived after the
    /// new run's first part had closed, or, when the window closed before
    /// audio reached the keyframe, missing by more than one audio frame (an
    /// encoder that stopped its audio is counted too). This loss is not in
    /// [`Update::media_loss`], which is about the run the update comes
    /// from: it belongs to the epoch the cut ended, and its recording, not
    /// the next one, is the one missing the audio.
    pub fn take_late_audio_loss(&mut self) -> Vec<u64> {
        std::mem::take(&mut self.late_lost)
    }

    /// How many late audio frames have been dropped since the muxer began
    /// (see [`Muxer::take_late_audio_loss`]), for counters.
    pub fn late_audio_dropped(&self) -> u64 {
        self.late_dropped
    }

    /// The segments that a run end (a break, an interrupt, a cut or a
    /// refusal) closed since the last call, by media sequence number: each
    /// must end with its media. For the fuzz targets.
    #[cfg(any(test, feature = "testing"))]
    #[doc(hidden)]
    pub fn take_run_ends(&mut self) -> Vec<u64> {
        std::mem::take(&mut self.run_ends)
    }

    /// Notes that a run end is closing the open segment, for
    /// [`Muxer::take_run_ends`].
    fn note_run_end(&mut self) {
        #[cfg(any(test, feature = "testing"))]
        if let Some(segment) = &self.next_segment
            && !segment.parts.is_empty()
        {
            self.run_ends.push(segment.id);
        }
    }

    /// The id of the first part cut under the current init segment (zero until
    /// the first [`Muxer::reconfigure`]).
    pub fn epoch_first_part_id(&self) -> u64 {
        self.epoch_first_part_id
    }

    /// The init segment of codec epoch `id`, if it is the current one or a part
    /// or segment still served uses it.
    pub fn initialization(&self, id: u64) -> Option<&Bytes> {
        if self.init.id == id {
            return Some(&self.init.data);
        }
        self.parts
            .iter()
            .map(|held| &held.part.initialization)
            .chain(
                self.tagged
                    .iter()
                    .filter_map(|t| t.segment.as_ref().map(|s| &s.initialization)),
            )
            .find(|init| init.id == id)
            .map(|init| &init.data)
    }

    /// The id of the current codec epoch.
    pub fn current_initialization_id(&self) -> u64 {
        self.init.id
    }

    fn open_video_part(&mut self, dts: i64, now: SystemTime) {
        if self.next_segment.is_some() {
            return;
        }
        let id = if self.entries.is_empty() {
            LEADING_GAPS
        } else {
            self.next_segment_id()
        };
        // A true break/reconnect establishes a new wall-clock association.
        // Retain its real outage gap, but never overlap the preceding run
        // if the host clock stepped backwards or input time ran ahead.
        let start = match self.entries.back() {
            Some(Entry::Segment(previous)) => now.max(previous.start + previous.duration),
            _ => now,
        };
        self.next_segment = Some(OpenSegment {
            initialization: self.init.clone(),
            id,
            start_dts: dts,
            start,
            wall_origin: (dts, start),
            parts: Vec::new(),
            bytes: 0,
            audio_bytes: 0,
            discontinuity: std::mem::take(&mut self.discontinuity_next),
            media_end: dts,
        });
        let mut part = OpenPart::new(self.next_part_id, dts);
        if !self.carried_audio.is_empty()
            && let Some(segment) = self.next_segment.as_mut()
        {
            for (at, sample) in std::mem::take(&mut self.carried_audio) {
                segment.audio_bytes += sample.data.len();
                part.audio_times.push(at);
                part.audio.push(sample);
            }
        }
        self.part = Some(part);
    }

    fn pending_audio_frontier(&self) -> Option<i64> {
        let pending = self.pending_audio.as_ref()?;
        let rate = self.audio?.sample_rate();
        i64::try_from(i128::from(pending.dts) * 90_000 / i128::from(rate)).ok()
    }

    /// Read-only projection before any video state mutation. Existing real
    /// timestamp/target breaks release the previous run before retaining at
    /// most one new pending frame, so they remain available at a full budget.
    fn check_video_entry_admission(&self, dts: i64, sync: bool) -> Result<(), MuxError> {
        let next_dts = if self.pending_video.is_none() && self.next_segment.is_none() {
            self.rebase_to
                .map(|rebase| rebase.end)
                .unwrap_or_else(|| dts.saturating_add(self.offset))
        } else {
            dts.saturating_add(self.offset)
        };
        if next_dts < 0 {
            return Ok(()); // Existing ignored input does not consume an entry.
        }
        if let Some(current) = &self.pending_video {
            let gap = (i128::from(next_dts) - i128::from(current.dts)).abs();
            let segment_start = self
                .next_segment
                .as_ref()
                .map_or(current.dts, |seg| seg.start_dts);
            let target_break = self.target.is_some_and(|target| {
                i128::from(next_dts.max(current.dts)) - i128::from(segment_start)
                    > i128::from(target.limit_ticks())
            });
            let held = self.holds_gap(self.hold_gap, current.dts, next_dts, sync);
            if (gap > i128::from(BREAK_GAP) && !held) || target_break {
                return Ok(());
            }
        }
        let entries = self
            .learning
            .len()
            .checked_add(self.part.as_ref().map_or(0, |part| part.video.len()))
            .and_then(|n| n.checked_add(usize::from(self.pending_video.is_some())))
            .and_then(|n| n.checked_add(1))
            .ok_or(MuxError::SegmentTooLarge)?;
        if entries > MAX_LIVE_VIDEO_SAMPLES {
            return Err(MuxError::SegmentTooLarge);
        }
        Ok(())
    }

    /// Feeds one video access unit. `dts` and `pts` are 90 kHz, relative to
    /// the first keyframe (never negative for real streams). Refuses a new
    /// retained entry before mutation when pending + learning + open-part
    /// video would exceed 16,384. Existing ignored input and real break
    /// recovery retain their original behaviour.
    pub fn push_video(
        &mut self,
        dts: i64,
        pts: i64,
        sync: bool,
        data: Bytes,
        now: SystemTime,
    ) -> Result<Update, MuxError> {
        self.check_fragment_admission()?;
        if self.video.is_none() {
            return Err(MuxError::InvalidTracks);
        }
        if self.pending_video.is_none() && self.next_segment.is_none() && !sync {
            return Ok(Update::default());
        }
        self.check_video_entry_admission(dts, sync)?;
        let at = dts.saturating_add(self.offset);
        if let Some(late) = self.late_audio
            && at.saturating_sub(late.keyframe) > LATE_AUDIO_WINDOW
        {
            // Audio this far behind is not coming.
            self.close_late_audio(false);
        }
        self.push_video_inner(dts, pts, sync, data, now)
    }

    fn push_video_inner(
        &mut self,
        dts: i64,
        pts: i64,
        sync: bool,
        data: Bytes,
        now: SystemTime,
    ) -> Result<Update, MuxError> {
        // The hold covers only the next frame that gets this far.
        let hold_gap = std::mem::take(&mut self.hold_gap);
        let mut resumed = Update::default();
        if self.concert_pause {
            if !sync {
                self.hold_gap = hold_gap;
                return Ok(resumed);
            }
            resumed = self.end_concert_pause(Some(dts.saturating_add(self.offset)), now)?;
        }
        let cts = (pts - dts).clamp(0, i64::from(i32::MAX)) as i32;
        let mut dts = dts.saturating_add(self.offset);
        if self.pending_video.is_none() && self.next_segment.is_none() {
            // The keyframe that resumes the stream after a break.
            if let Some(rebase) = self.rebase_to.take() {
                dts = self.resume_video(rebase, dts, cts);
            }
        }
        let mut next = Pending {
            dts,
            cts,
            sync,
            data,
            samples: 0,
        };
        if next.dts < 0 {
            return Ok(Update::default());
        }
        let Some(cur) = self.pending_video.as_ref() else {
            let (at, sync) = (next.dts, next.sync);
            self.pending_video = Some(next);
            // The keyframe a cut waited for, if one did.
            self.cut_end = None;
            // A run after a cut opens its part now, so the audio before its
            // second frame is kept (and any audio the cut carried).
            if sync && self.timing.is_some() && std::mem::take(&mut self.open_at_keyframe) {
                self.open_video_part(at, now);
            }
            return Ok(resumed);
        };
        let held = self.holds_gap(hold_gap, cur.dts, next.dts, next.sync);
        if (next.dts - cur.dts).abs() > BREAK_GAP && !held {
            let end = cur.dts;
            return self.break_stream(end, next, now, false);
        }
        if next.dts < cur.dts {
            next.dts = cur.dts;
        }
        let next_dts = next.dts;
        let next_sync = next.sync;

        let current_dts = cur.dts;
        let current_bytes = cur.data.len();
        self.open_video_part(current_dts, now);
        // Never let a segment run past the target duration: with no
        // keyframe in time, end it here.
        if let (Some(t), Some(seg)) = (self.target, self.next_segment.as_ref())
            && next_dts - seg.start_dts > t.limit_ticks()
        {
            let end = current_dts;
            return self.break_stream(end, next, now, held);
        }
        if held && next_dts - current_dts > BREAK_GAP {
            // Not a break, so nothing else says the picture stood still.
            tracing::warn!(
                gap_ms = (next_dts - current_dts) / 90,
                "video withheld after transport damage until this keyframe; the last frame is held across the gap"
            );
        }
        let pending_audio_bytes = self.pending_audio.as_ref().map_or(0, |p| p.data.len());
        let seg = self
            .next_segment
            .as_mut()
            .ok_or(MuxError::SegmentTooLarge)?;
        let video_bytes = seg
            .bytes
            .checked_add(current_bytes)
            .ok_or(MuxError::SegmentTooLarge)?;
        let total = video_bytes
            .checked_add(seg.audio_bytes)
            .and_then(|n| n.checked_add(pending_audio_bytes))
            .ok_or(MuxError::SegmentTooLarge)?;
        if total > MAX_SEGMENT_BYTES {
            return Err(MuxError::SegmentTooLarge);
        }
        seg.bytes = video_bytes;
        let cur = self.pending_video.take().expect("checked pending video");
        self.pending_video = Some(next);
        let since_segment = ticks_to_duration(next_dts - seg.start_dts, VIDEO_TIMESCALE);
        // A keyframe within SEGMENT_MIN_SLACK of the minimum counts as at it:
        // OBS over RTMP floors its millisecond timestamps, so at 30 fps the
        // keyframe a second in is stamped 999 ms, and the first segment ran
        // to the next keyframe, fixing a target a second longer for good.
        let ends_segment =
            next_sync && since_segment.saturating_add(SEGMENT_MIN_SLACK) >= self.cfg.segment_min;
        self.last_frame_ticks = Some(next_dts - cur.dts);
        let frame = Frame {
            dts: cur.dts,
            next_dts,
            cts: cur.cts,
            sync: cur.sync,
            data: cur.data,
        };

        let mut update = Update::default();
        if self.timing.is_some() {
            update.part = self.place_video(frame, ends_segment)?;
        } else {
            self.learning.push(frame);
            if ends_segment {
                self.choose_part_timing()?;
            }
        }
        if ends_segment {
            self.rotate_segment(next_dts, now, true)?;
            update.part = true;
            update.segment = true;
        }
        Ok(update)
    }

    /// `samples` of the audio timescale, in 90 kHz ticks (rounded down).
    fn audio_ticks(&self, samples: i64) -> Option<i64> {
        let rate = i128::from(self.audio?.sample_rate());
        i64::try_from(i128::from(samples) * i128::from(VIDEO_TIMESCALE) / rate).ok()
    }

    /// `samples` of the audio timescale, in 90 kHz ticks (rounded up).
    fn audio_ticks_up(&self, samples: i64) -> Option<i64> {
        let rate = i128::from(self.audio?.sample_rate());
        i64::try_from((i128::from(samples) * i128::from(VIDEO_TIMESCALE) + rate - 1) / rate).ok()
    }

    /// Fixes the part timing from the first segment's frames and cuts that
    /// segment into parts.
    fn choose_part_timing(&mut self) -> Result<(), MuxError> {
        let durations: Vec<u32> = self
            .learning
            .iter()
            .take(MAX_LEARNED_FRAMES)
            .map(|f| (f.next_dts - f.dts).clamp(0, i64::from(u32::MAX)) as u32)
            .collect();
        let timing = self.concert_timing(PartTiming::new(self.cfg.part_min, &durations));
        let timing = self.allow_aac_tail(timing, &durations);
        tracing::debug!(
            part_target_ms = timing.target_duration().as_millis() as u64,
            "part timing fixed"
        );
        // Only a validated, admitted TS lead can be this long. Wait for
        // the real IDR and a whole segment to establish immutable timing
        // before sealing any audio-only parts of that same segment. Plan
        // every boundary before consuming the learning run.
        let mut cuts = Vec::new();
        if let (Some(first), Some(part)) = (self.learning.first().filter(|f| f.sync), &self.part) {
            let mut start = part.start_dts;
            while first.dts - start >= timing.cut {
                // An IDR can itself be the last legal cut. Putting it
                // into the preceding part could truncate it to one tick.
                if first.dts - start <= timing.target {
                    cuts.push(first.dts);
                    break;
                }
                start = part
                    .audio_times
                    .iter()
                    .map(|&(at, _)| at)
                    .find(|&at| at > start && (timing.cut..=timing.target).contains(&(at - start)))
                    .ok_or(MuxError::InvalidAudio)?;
                cuts.push(start);
            }
        }
        self.timing = Some(timing);
        let frames = std::mem::take(&mut self.learning);
        let first = self.next_part_id;
        let first_video = first + cuts.len() as u64;
        let sealed = self.sealed_audio;
        let clock = self.sealed_clock;
        let result = self.place_first_segment(frames, cuts);
        if result.is_err() && first_video > first && self.next_part_id <= first_video {
            // No IDR has been sealed. A shared-quota refusal must not
            // expose an AAC-only prefix as the initial A/V segment.
            self.parts.retain(|held| held.part.id < first);
            self.next_part_id = first;
            self.sealed_audio = sealed;
            self.sealed_clock = clock;
            self.timing = None;
            self.presented_end = None;
            self.discard_unpublished_run();
        }
        result
    }

    fn place_first_segment(&mut self, frames: Vec<Frame>, cuts: Vec<i64>) -> Result<(), MuxError> {
        for cut in cuts {
            if let Some(part) = self.part.as_mut() {
                part.independent = true;
            }
            self.rotate_part(cut, cut)?;
        }
        let last = frames.len().saturating_sub(1);
        for (i, f) in frames.into_iter().enumerate() {
            self.place_video(f, i == last)?;
        }
        Ok(())
    }

    /// Adds a frame to the open part and closes the part when it has reached
    /// the cut point, when `ends_segment`, or when the frame had to be
    /// clamped. Returns whether a part was closed.
    ///
    /// A frame longer than the room left before the part target (a Wi-Fi
    /// stall, dropped frames) is written with its duration cut to fit, so
    /// the part is exactly the target; the next part's decode time carries
    /// the true time. The alternatives break Apple's part rules: letting
    /// the part run long exceeds `PART-TARGET`, and closing the part before
    /// the frame leaves it under 85%.
    fn place_video(&mut self, f: Frame, ends_segment: bool) -> Result<bool, MuxError> {
        self.place_video_with_audio(f, ends_segment, None)
    }

    fn place_video_with_audio(
        &mut self,
        f: Frame,
        ends_segment: bool,
        audio_count: Option<usize>,
    ) -> Result<bool, MuxError> {
        let (Some(t), Some(part)) = (self.timing, self.part.as_mut()) else {
            return Ok(false);
        };
        if part.video.is_empty() {
            part.video_base = f.dts as u64;
        }
        if f.sync {
            part.independent = true;
        }
        let start = part.start_dts;
        let full = f.next_dts - f.dts;
        let room = (start + t.target - f.dts).max(0);
        let (duration, end) = if full > room {
            tracing::debug!(
                frame_ms = full / 90,
                fits_ms = room / 90,
                "long frame clamped to fit the part target"
            );
            (room, start + t.target)
        } else {
            (full, f.next_dts)
        };
        let presented = f.dts + i64::from(f.cts) + duration;
        self.presented_end = Some(self.presented_end.map_or(presented, |p| p.max(presented)));
        part.video.push(Sample {
            duration: duration as u32,
            cts: f.cts,
            sync: f.sync,
            data: f.data,
        });
        if ends_segment || duration < full || end - start >= t.cut {
            if let Some(count) = audio_count {
                self.rotate_prefix(end, f.next_dts, count)?;
            } else {
                self.rotate_part(end, f.next_dts)?;
            }
            return Ok(true);
        }
        Ok(false)
    }

    /// Closes the open part at `end_dts` and opens the next at `next_start`
    /// (later than `end_dts` only after a clamped frame). Audio that starts
    /// at or after the end moves to the next part.
    fn rotate_part(&mut self, end_dts: i64, next_start: i64) -> Result<(), MuxError> {
        let Some(part) = self.part.as_ref() else {
            return Ok(());
        };
        let split = part.audio_before(end_dts);
        self.rotate_prefix(end_dts, next_start, split)
    }

    /// Seal an exact audio prefix. The next timestamp can round down
    /// inside this cut even though it belongs to the following part.
    fn rotate_prefix(
        &mut self,
        end_dts: i64,
        next_start: i64,
        split: usize,
    ) -> Result<(), MuxError> {
        let Some(mut part) = self.part.take() else {
            return Ok(());
        };
        if part.video.is_empty() {
            if split == 0 {
                self.part = Some(part);
                return Err(MuxError::InvalidTracks);
            }
            part.independent = true;
        }
        if let Some(late) = self.late_audio.as_mut()
            && part.start_dts >= late.keyframe
        {
            // The new run's first part: late audio has no later place.
            late.closed = true;
        }
        // What is kept past the window is charged to the retention pool,
        // not the live budget, so it cannot refuse this part.
        let (data, charge) = fmp4::encode_part_charged(
            (part.id + 1) as u32,
            &[
                TrackRun {
                    track_id: VIDEO_TRACK,
                    base_time: part.video_base,
                    samples: &part.video,
                },
                TrackRun {
                    track_id: AUDIO_TRACK,
                    base_time: part.audio_times.first().map_or(0, |t| t.1),
                    samples: &part.audio[..split],
                },
            ],
            self.fragment_quota.as_ref(),
        )
        .map_err(|_| {
            self.fragment_refused = true;
            MuxError::FragmentLimit
        })?;
        if data.is_empty() {
            return Err(MuxError::SegmentTooLarge);
        }
        let media_start = if self.concert_pause && part.video.is_empty() {
            part.start_dts.max(part.audio_times[0].0)
        } else {
            part.start_dts
        };
        let finished = Arc::new(Part {
            initialization: self.init.clone(),
            id: part.id,
            duration: ticks_to_duration(end_dts - media_start, VIDEO_TIMESCALE),
            span: ticks_to_duration(next_start - part.start_dts, VIDEO_TIMESCALE),
            independent: part.independent,
            recording_cut: self.recording_cut.take(),
            data,
        });
        let sound_end = self
            .video
            .as_ref()
            .and_then(|_| self.audio_ticks_up(i64::try_from(part.audio_end(0..split)?).ok()?));
        // A short picture-only part can itself fit inside the
        // previous part's final packet, especially with Opus.
        let previous_end = self.sealed_clock.map_or(end_dts, |clock| clock.end);
        self.sealed_clock = Some(SealedClock {
            end: end_dts.max(previous_end).max(sound_end.unwrap_or(end_dts)),
            presented_end: self.presented_end,
        });
        if let Some(seg) = self.next_segment.as_mut() {
            seg.parts.push(finished.clone());
            seg.media_end = end_dts;
        }
        self.parts.push_back(Held {
            part: finished,
            tracks: match (part.video.is_empty(), split) {
                (true, _) => TrackSet::AudioOnly,
                (_, 0) => TrackSet::VideoOnly,
                _ => TrackSet::AudioVideo,
            },
            charge,
        });
        self.next_part_id += 1;
        self.sealed_audio = self.sealed_audio.saturating_add(split as u64);
        // Keep the usual small sample tables and any audio for the next
        // part. Release excess capacity after unusually long runs.
        part.id = self.next_part_id;
        part.start_dts = next_start;
        part.video_base = 0;
        part.independent = false;
        part.video.clear();
        part.audio.drain(..split);
        part.audio_times.drain(..split);
        part.video.shrink_to(64);
        part.audio.shrink_to(64);
        part.audio_times.shrink_to(64);
        self.part = Some(part);
        self.retain_parts();
        Ok(())
    }

    /// The retention pool, for checks that it empties.
    #[cfg(any(test, feature = "testing"))]
    #[doc(hidden)]
    pub fn retention_pool(&self) -> Option<&Arc<FragmentQuota>> {
        self.retention_pool.as_ref()
    }

    /// Closes the open segment at `end_dts` and, unless the stream broke,
    /// opens the next. Its last part is already closed.
    fn rotate_segment(
        &mut self,
        end_dts: i64,
        _now: SystemTime,
        open_next: bool,
    ) -> Result<(), MuxError> {
        let Some(open) = self.next_segment.take() else {
            return Ok(());
        };
        let duration = ticks_to_duration(end_dts - open.start_dts, VIDEO_TIMESCALE);
        let data = SegmentData::from_chunks(open.parts.iter().map(|p| p.data.clone()).collect())
            .ok_or(MuxError::SegmentTooLarge)?;
        let seg = Arc::new(Segment {
            initialization: open.initialization,
            id: open.id,
            duration,
            start: open.start,
            discontinuity: open.discontinuity,
            parts: open.parts,
            data,
        });

        if self.entries.is_empty() {
            for _ in 0..LEADING_GAPS {
                self.entries.push_back(Entry::Gap { duration });
                self.published = self.published.saturating_add(duration);
            }
        }
        self.published = self.published.saturating_add(seg.duration);
        self.tagged.push_back(Tagged {
            msn: seg.id,
            end_part: seg.parts.last().map_or(self.next_part_id, |p| p.id + 1),
            left: None,
            appeared: self.published,
            duration: seg.duration,
            longest: Duration::ZERO,
            segment: None,
            epoch: seg.initialization.id,
            pooled: false,
            parts_freed: false,
            bytes: seg.data.len(),
            parts: seg.parts.len(),
        });
        self.entries.push_back(Entry::Segment(seg));
        // RFC 8216bis 6.2.2: no removal may leave the playlist lasting less
        // than three target durations, as printed. The target is fixed from
        // this segment if it is the first.
        let target = self.target.unwrap_or_else(|| {
            let nominal = if self.concert_audio {
                duration.max(Duration::from_secs(3))
            } else {
                duration
            };
            TargetDuration::for_first_segment(nominal)
        });
        let floor = 3 * target.secs() * 100_000;
        while self.entries.len() > self.cfg.segment_count {
            let listed: u64 = self
                .entries
                .iter()
                .skip(1)
                .map(|e| crate::playlist::extinf_units(e.duration()))
                .sum();
            let extra = self.entries.len() - self.cfg.segment_count;
            let extra_bytes: usize = self
                .entries
                .iter()
                .take(extra)
                .map(|e| match e {
                    Entry::Segment(s) => s.data.len(),
                    Entry::Gap { .. } => 0,
                })
                .sum();
            // The cap wins over the 3x rule: only a publisher making
            // segments far shorter than the target (reconnecting or
            // stalling over and over) needs more, and holding without
            // bound would let it grow the window and every render.
            let entry_capped = self.entries.len() > MAX_WINDOW_ENTRIES.max(self.cfg.segment_count);
            let byte_capped = extra_bytes > MAX_EXTRA_WINDOW_BYTES;
            if listed < floor && !entry_capped && !byte_capped {
                break;
            }
            // A render shows the entry cap (that many entries) but not the
            // byte cap: say so when only the byte cap cut the window short.
            if listed < floor && byte_capped && !entry_capped {
                self.window_byte_capped = true;
            }
            self.remove_oldest_entry();
        }
        // The time bound: a removal it asks for stops at the floor, and at
        // the fewest entries the window may list, whatever the caps.
        if let Some(window) = self.cfg.window {
            let keep = crate::playlist::extinf_units(window).max(floor);
            while self.entries.len() > LEADING_GAPS as usize {
                let rest: u64 = self
                    .entries
                    .iter()
                    .skip(1)
                    .map(|e| crate::playlist::extinf_units(e.duration()))
                    .sum();
                if rest < keep {
                    break;
                }
                self.remove_oldest_entry();
            }
        }
        // The playlist now distributed lists every entry left: the longest
        // playlist each listed segment has been in.
        let total = self
            .entries
            .iter()
            .fold(Duration::ZERO, |sum, e| sum.saturating_add(e.duration()));
        for t in self.tagged.iter_mut().rev() {
            if t.msn < self.media_sequence {
                break;
            }
            t.longest = t.longest.max(total);
        }
        if self.window_byte_capped {
            let listed: u64 = self
                .entries
                .iter()
                .map(|e| crate::playlist::extinf_units(e.duration()))
                .sum();
            self.window_byte_capped = listed < floor && self.entries.len() < MAX_WINDOW_ENTRIES;
        }
        if self.target.is_none() {
            tracing::info!(
                target_secs = target.secs(),
                "target duration fixed from the first segment; a segment longer than this is cut and video waits for the next keyframe (set the encoder's keyframe interval to at most this)"
            );
            self.target = Some(target);
        }
        self.retain_parts();

        let carried_audio_bytes = self
            .part
            .as_ref()
            .map_or(Some(0), |part| {
                part.audio
                    .iter()
                    .try_fold(0usize, |total, sample| total.checked_add(sample.data.len()))
            })
            .ok_or(MuxError::SegmentTooLarge)?;
        self.next_segment = open_next.then(|| OpenSegment {
            initialization: self.init.clone(),
            id: open.id + 1,
            start_dts: end_dts,
            // Preserve one affine clock mapping, including fractional ticks;
            // do not accumulate rounded per-segment durations or arrival times.
            start: open.wall_origin.1
                + ticks_to_duration(end_dts - open.wall_origin.0, VIDEO_TIMESCALE),
            wall_origin: open.wall_origin,
            parts: Vec::new(),
            bytes: 0,
            audio_bytes: carried_audio_bytes,
            discontinuity: false,
            media_end: end_dts,
        });
        Ok(())
    }
}

#[cfg(test)]
#[path = "fragment_quota_tests.rs"]
mod fragment_quota_tests;

#[cfg(test)]
#[path = "muxer_tests.rs"]
pub(crate) mod tests;

#[cfg(test)]
#[path = "audio_resource_tests.rs"]
mod audio_resource_tests;

#[cfg(test)]
#[path = "opus_tests.rs"]
pub(crate) mod opus_tests;

#[cfg(test)]
#[path = "video_resource_tests.rs"]
mod video_resource_tests;
