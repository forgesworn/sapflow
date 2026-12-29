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

use std::collections::VecDeque;
use std::sync::{Arc, Weak};
use std::time::{Duration, SystemTime};

use bytes::{Bytes, BytesMut};
use sapflow_core::fragment::FragmentQuota;

use crate::codec::{AacConfig, AudioConfig, H264Config, OpusConfig, VideoConfig, opus_packet};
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

    /// Reconfigure at a random-access boundary without resetting playlist or
    /// decode-time identities. Old initializations live only while referenced
    /// by the bounded segment/part window (or an in-flight response).
    pub fn reconfigure(&mut self, video: H264Config, audio: Option<AacConfig>, now: SystemTime) {
        // Keep the legacy infallible signature. Bounded callers should use
        // reconfigure_tracks for immediate refusal; failure also fences pushes
        // and is reported as media loss by interrupt until a new ingest resumes.
        let _ = self.reconfigure_tracks(Some(video), audio, now);
    }

    /// Replaces topology at a connection boundary, preserving playlist and
    /// decode-time identities while sealing accepted media under its old init.
    /// Audio-only configuration and part timing are checked before mutation;
    /// neither track may be absent simultaneously. Forward the returned update
    /// so recorders consume the sealed old parts before a new codec epoch.
    pub fn reconfigure_tracks(
        &mut self,
        video: Option<H264Config>,
        audio: Option<AacConfig>,
        now: SystemTime,
    ) -> Result<Update, MuxError> {
        self.reconfigure_with_audio(video, audio.map(AudioConfig::Aac), now)
    }

    /// [`Muxer::reconfigure_tracks`] for either audio codec. An audio-only
    /// Opus epoch is refused here if the part target it would inherit is
    /// under 120 ms, the longest valid packet; a fresh Opus part target is
    /// never under 120 ms.
    pub fn reconfigure_with_audio(
        &mut self,
        video: Option<H264Config>,
        audio: Option<AudioConfig>,
        now: SystemTime,
    ) -> Result<Update, MuxError> {
        self.reconfigure_cut(video.map(VideoConfig::H264), audio, None, now)
    }

    /// [`Muxer::reconfigure_with_audio`] for AVC, HEVC or AV1 video.
    pub fn reconfigure_with_configs(
        &mut self,
        video: Option<VideoConfig>,
        audio: Option<AudioConfig>,
        now: SystemTime,
    ) -> Result<Update, MuxError> {
        self.reconfigure_cut(video, audio, None, now)
    }

    /// [`Muxer::reconfigure_with_audio`] mid-stream, on a clock that carries
    /// on: `next_dts` is the new configuration's first keyframe, on the
    /// timeline [`Muxer::push_video`] takes, as its next call will give it.
    /// The held video frame lasts until that keyframe as far as the open
    /// part's target and the segment's limit allow, the segment ends with
    /// its media (a longer gap falls at the discontinuity), and output time
    /// is not moved. Audio past the old run's end, or arriving while the
    /// new run's first part is open with a time before the keyframe, joins
    /// that part; such audio arriving later is dropped and counted against
    /// the old epoch ([`Muxer::take_late_audio_loss`]). A gap of more than a
    /// second, or one the segment cannot hold, is cut as
    /// [`Muxer::reconfigure_with_audio`] cuts. An interrupt before the
    /// keyframe comes resumes the next run where this one ended.
    pub fn reconfigure_with_audio_at(
        &mut self,
        video: Option<H264Config>,
        audio: Option<AudioConfig>,
        next_dts: i64,
        now: SystemTime,
    ) -> Result<Update, MuxError> {
        self.reconfigure_cut(video.map(VideoConfig::H264), audio, Some(next_dts), now)
    }

    /// [`Muxer::reconfigure_with_audio_at`] for AVC, HEVC or AV1 video.
    pub fn reconfigure_with_configs_at(
        &mut self,
        video: Option<VideoConfig>,
        audio: Option<AudioConfig>,
        next_dts: i64,
        now: SystemTime,
    ) -> Result<Update, MuxError> {
        self.reconfigure_cut(video, audio, Some(next_dts), now)
    }

    fn reconfigure_cut(
        &mut self,
        video: Option<VideoConfig>,
        audio: Option<AudioConfig>,
        next_dts: Option<i64>,
        now: SystemTime,
    ) -> Result<Update, MuxError> {
        self.check_fragment_admission()?;
        if video.is_none() {
            let audio = audio.ok_or(MuxError::InvalidTracks)?;
            Self::validate_audio(audio)?;
            match audio {
                AudioConfig::Aac(aac) => {
                    self.check_audio_part_timing(aac)?;
                }
                // An inherited part target that cannot hold the longest
                // valid packet would make that packet fatal later.
                AudioConfig::Opus(_)
                    if self
                        .timing
                        .is_some_and(|t| t.target < OPUS_MAX_PACKET_TICKS) =>
                {
                    return Err(MuxError::InvalidAudio);
                }
                AudioConfig::Opus(_) => {}
            }
        } else if let Some(AudioConfig::Opus(opus)) = audio {
            Self::validate_opus(opus)?;
        }
        // What is kept past the window is charged to the retention pool,
        // not the live budget, so it cannot refuse this init.
        let (init, charge) = fmp4::init_charged_configs(
            video.as_ref(),
            audio.as_ref(),
            video.is_none().then_some(0),
            self.fragment_quota.as_ref(),
        )
        .map_err(|_| {
            self.fragment_refused = true;
            MuxError::FragmentLimit
        })?;
        if init.is_empty() {
            return Err(MuxError::InvalidTracks);
        }
        let update = self.replace_tracks(video, audio, init, next_dts, now)?;
        if let Some(charge) = charge {
            self.inits
                .push((Arc::downgrade(&self.init), Arc::downgrade(&charge)));
        }
        Ok(update)
    }

    fn replace_tracks(
        &mut self,
        video: Option<VideoConfig>,
        audio: Option<AudioConfig>,
        data: Bytes,
        next_dts: Option<i64>,
        now: SystemTime,
    ) -> Result<Update, MuxError> {
        let mut update = self.interrupt_run(next_dts, now, None);
        if audio != self.audio || video.is_none() {
            // Carried samples are of the old audio configuration, and late
            // audio will not come as such.
            if !self.carried_audio.is_empty() {
                self.carried_audio.clear();
                update.media_loss = true;
            }
            self.close_late_audio(false);
        }
        if self.fragment_refused {
            // The new init was admitted, but sealing the old tail was not.
            // Release the unused successor backing and keep the old epoch.
            return Err(MuxError::FragmentLimit);
        }
        self.pending_audio = None;
        self.audio_run = None;
        self.audio_end = None;
        self.epoch_first_part_id = self.next_part_id;
        self.init = Arc::new(Initialization {
            id: self.init.id.checked_add(1).expect("codec epoch exhausted"),
            data,
        });
        self.concert_pictures = None;
        self.video = video;
        self.audio = audio;
        Ok(update)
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

    /// Set only while the initial A/V target is still undecided. A
    /// reconnect must honour the original target and programme identity.
    pub(crate) fn enable_concert_audio(&mut self) {
        if self.target.is_none() && self.audio().is_some() {
            self.concert_audio = true;
        }
    }

    /// A damaged initial GOP has not established a public clock. Its
    /// complete AAC samples can still form a first, audio-only epoch.
    pub(crate) fn can_recover_concert_startup(&self) -> bool {
        self.concert_audio
            && self.timing.is_none()
            && !self.fragment_refused
            && self.video.is_some()
            && self.next_part_id == 0
            && self.audio.is_some()
    }

    pub(crate) fn concert_startup_break(&self, dts: i64) -> bool {
        self.can_recover_concert_startup()
            && self.pending_video.as_ref().is_some_and(|picture| {
                dts.saturating_add(self.offset).abs_diff(picture.dts) > BREAK_GAP as u64
            })
    }

    /// Transfer the bounded open samples without duplicating their
    /// backing storage. Restore source PTS prior to the pre-roll offset.
    pub(crate) fn into_startup_aac(
        mut self,
        origin: i64,
    ) -> impl DoubleEndedIterator<Item = (i64, Bytes)> {
        debug_assert!(self.can_recover_concert_startup());
        let base = origin.saturating_sub(self.offset);
        let last = self
            .pending_audio_frontier()
            .zip(self.pending_audio.take())
            .map(|(at, sample)| (at, sample.data));
        self.part
            .take()
            .into_iter()
            .flat_map(|part| {
                part.audio_times
                    .into_iter()
                    .zip(part.audio)
                    .map(|((at, _), sample)| (at, sample.data))
            })
            .chain(last)
            .map(move |(at, data)| (base.saturating_add(at), data))
    }

    /// Effective sample-clock frontier, including offset and backward-PTS
    /// clamp. The next video AU only supplies duration up to this point.
    pub(crate) fn startup_video_replayable(&self, dts: i64) -> bool {
        let at = dts.saturating_add(self.offset);
        dts >= 0
            && self
                .pending_video
                .as_ref()
                .is_some_and(|pending| at >= pending.dts)
            && self
                .pending_audio_frontier()
                .is_some_and(|frontier| at <= frontier)
    }

    /// Project the logical AAC payload/count before copying the next frame.
    /// The current pending frame becomes staged; its successor is pending.
    pub(crate) fn startup_audio_projection(&self, pts: i64, bytes: usize) -> (usize, usize) {
        if pts < 0 || pts.saturating_add(self.offset) < 0 {
            return (0, 0); // Existing pre-IDR policy drops this input outright.
        }
        let pending = self.pending_audio.as_ref();
        let part = self.part.as_ref();
        let retained = pending.map_or(0, |p| p.data.len())
            + part.map_or(0, |p| p.audio.iter().map(|a| a.data.len()).sum::<usize>());
        let frames = usize::from(pending.is_some()) + part.map_or(0, |p| p.audio.len());
        (retained.saturating_add(bytes), frames.saturating_add(1))
    }

    /// Retained effective AAC start span after one admission/replay step.
    pub(crate) fn startup_audio_span(&self) -> Option<i64> {
        self.pending_audio.as_ref()?;
        let Some(latest) = self.pending_audio_frontier() else {
            return Some(i64::MAX);
        };
        let first = self
            .part
            .as_ref()
            .and_then(|p| p.audio_times.first())
            .map_or(latest, |at| at.0);
        Some(latest.saturating_sub(first))
    }

    #[cfg(test)]
    pub(crate) fn staged_audio_for_test(&self) -> (usize, usize, Option<i64>) {
        // Logical AAC payload lower bound, frame count and effective span;
        // no allocator/capacity or RSS claim. Includes the pending AAC frame.
        let pending = self.pending_audio.as_ref();
        let part = self.part.as_ref();
        let bytes = pending.map_or(0, |p| p.data.len())
            + part.map_or(0, |p| p.audio.iter().map(|a| a.data.len()).sum::<usize>());
        let frames = usize::from(pending.is_some()) + part.map_or(0, |p| p.audio.len());
        let span = self.audio.and_then(|config| {
            let latest = pending?.dts * 90_000 / i64::from(config.sample_rate());
            let first = part
                .and_then(|p| p.audio_times.first())
                .map_or(latest, |a| a.0);
            Some(latest - first)
        });
        (bytes, frames, span)
    }

    /// Counts whole access units exactly once as audio moves from the
    /// held frame to the open part, across a cut, then into a sealed part.
    pub(crate) fn audio_units(&self) -> (u64, usize) {
        let staged = usize::from(self.pending_audio.is_some())
            + self.carried_audio.len()
            + self.part.as_ref().map_or(0, |p| p.audio.len());
        (self.sealed_audio, staged)
    }

    /// TS or RTMP startup has a real pending IDR and immutable A/V configuration,
    /// but must stage its first AAC batch before replay can close parts.
    /// This opens metadata only: the second video AU still supplies duration,
    /// and normal callers continue to open the run in push_video as before.
    pub(crate) fn prepare_startup_audio(&mut self, now: SystemTime) {
        if self.video.is_some()
            && self.audio.is_some()
            && let Some(dts) = self.pending_video.as_ref().map(|frame| frame.dts)
        {
            self.open_video_part(dts, now);
        }
    }

    /// RTMP and TS interleave by wire order. A short contiguous AAC run received
    /// before the first IDR may start before, at or *after* that picture.
    /// Only the duration preceding it shifts video. Discard distant stamps
    /// and leave room for a picture inside the first part.
    pub(crate) fn prepend_startup_audio(
        &mut self,
        idr: i64,
        lead: &mut VecDeque<(i64, Bytes)>,
        now: SystemTime,
    ) -> Result<(), MuxError> {
        self.prepend_lead(idr, lead, now, false)
    }

    /// TS lost a picture before the first segment. The ingress bound still
    /// applies and only contiguous AAC following the last gap is eligible.
    pub(crate) fn prepend_after_loss(
        &mut self,
        idr: i64,
        lead: &mut VecDeque<(i64, Bytes)>,
        now: SystemTime,
    ) -> Result<(), MuxError> {
        self.prepend_lead(idr, lead, now, true)
    }

    fn prepend_lead(
        &mut self,
        idr: i64,
        lead: &mut VecDeque<(i64, Bytes)>,
        now: SystemTime,
        transport_loss: bool,
    ) -> Result<(), MuxError> {
        let (Some(video), Some(config), Some(&(last, _))) =
            (&self.pending_video, self.audio(), lead.back())
        else {
            return Ok(());
        };
        if !video.sync
            || video.dts != self.offset
            || self.pending_audio.is_some()
            || !self.carried_audio.is_empty()
            || self.part.as_ref().is_some_and(|p| {
                p.start_dts != video.dts || !p.video.is_empty() || !p.audio.is_empty()
            })
        {
            return Ok(());
        }
        let rate = config.sample_rate;
        if rate == 0 {
            return Err(MuxError::InvalidAudio);
        }
        let frame_ms = (AAC_FRAME * 1000 + i64::from(rate) - 1) / i64::from(rate);
        let max_lead = if self.concert_audio {
            self.concert_aac_step().unwrap_or(0)
        } else {
            frame_ms * 90
        };
        if idr.saturating_sub(last) > max_lead {
            return Ok(()); // stale pre-roll across a clock gap
        }
        const MAX_SKEW: i64 = 160 * 90;
        let cut = self.timing.map_or_else(
            || duration_to_ticks(self.cfg.part_min, VIDEO_TIMESCALE),
            |timing| timing.cut,
        );
        // No frame interval from this connection exists yet. A stall just
        // before the previous disconnect must not consume the new lead.
        // For a fresh, damaged TS programme only, retain complete parts
        // before the first IDR. With 200 ms parts the 15% cutting window
        // fits at least one 32 kHz or faster AAC frame. A published run
        // keeps its previous first-picture contract and segment deadline.
        let available = if transport_loss
            && self.timing.is_none()
            && self.cfg.part_min >= Duration::from_millis(200)
            && rate >= 32_000
        {
            90_000
        } else {
            cut.saturating_sub(3000).clamp(0, MAX_SKEW)
        };
        let skip = lead
            .iter()
            .take_while(|(at, _)| idr.saturating_sub(*at) > available)
            .count();
        let count = lead
            .iter()
            .skip(skip)
            .take_while(|(at, _)| at.saturating_sub(idr) <= MAX_SKEW)
            .count();
        if count == 0 {
            return Ok(());
        }
        let start = idr.min(lead[skip].0);
        let next = self
            .offset
            .checked_add(idr - start)
            .ok_or(MuxError::Timestamp)?;

        // Admit the entire batch, including space for the pending IDR,
        // before opening the part, draining a packet or moving a clock.
        if count > MAX_OPEN_AUDIO_SAMPLES {
            return Err(MuxError::SegmentTooLarge);
        }
        let mut bytes = video.data.len();
        for (at, data) in lead.iter().skip(skip).take(count) {
            let pts = at.checked_sub(start).ok_or(MuxError::Timestamp)?;
            self.offset
                .checked_add(pts)
                .and_then(|t| t.checked_mul(i64::from(rate)))
                .ok_or(MuxError::Timestamp)?;
            bytes = bytes
                .checked_add(data.len())
                .ok_or(MuxError::SegmentTooLarge)?;
        }
        self.check_audio_admission(0, bytes)?;
        self.prepare_startup_audio(now);
        for (at, data) in lead.drain(skip..skip + count) {
            self.stage_admitted_audio(at - start + self.offset, rate, AAC_FRAME, data);
        }
        self.offset = next;
        self.pending_video.as_mut().expect("initial IDR").dts = next;
        Ok(())
    }

    /// An IDR rounded up to the next millisecond can precede an AAC
    /// packet rounded down on the wire. Only continue an already admitted
    /// prefix inside this open part, exactly one quantised frame later.
    pub(crate) fn push_rounded_lead_tail(&mut self, payload: &[u8]) -> Result<(), MuxError> {
        let (Some(video), Some(part), Some(prev), Some(config)) = (
            &self.pending_video,
            &self.part,
            &self.pending_audio,
            self.audio(),
        ) else {
            return Ok(());
        };
        let rate = config.sample_rate;
        let Some(at) = self.offset.checked_sub(90) else {
            return Ok(());
        };
        if rate == 0
            || !video.sync
            || video.dts != self.offset
            || part.start_dts > at
            || !part.video.is_empty()
            || at < 0
        {
            return Ok(());
        }
        let scale = i64::from(rate);
        at.checked_mul(scale).ok_or(MuxError::Timestamp)?;
        // Adjacent rounded timestamps can differ by either the floor
        // or ceiling of the interval. Check against the actual previous
        // sample, including any rebase of a published timeline.
        let lo = AAC_FRAME * 1000 / scale;
        let hi = (AAC_FRAME * 1000 + scale - 1) / scale;
        if !(lo..=hi).any(|step| {
            let last = at - step * 90;
            last >= part.start_dts && last * scale / i64::from(VIDEO_TIMESCALE) == prev.dts
        }) {
            return Ok(());
        }
        let bytes = payload
            .len()
            .checked_add(video.data.len())
            .ok_or(MuxError::SegmentTooLarge)?;
        self.check_audio_admission(0, bytes)?;
        let data = self.copy_sample(payload);
        self.stage_admitted_audio(at, rate, AAC_FRAME, data);
        Ok(())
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

    /// Before any segment is served, the provisional audio lead belongs
    /// solely to this attempt. Abandon the offset together with its data.
    fn discard_unpublished_run(&mut self) {
        debug_assert!(self.timing.is_none());
        self.pending_video = None;
        self.pending_audio = None;
        self.placed_audio = None;
        self.last_frame_ticks = None;
        self.offset = 0;
        self.audio_floor = 0;
        self.learning.clear();
        self.next_segment = None;
        self.part = None;
    }

    /// Ends the stream's current run at `end` (output time), dropping the
    /// frame there unless a transport hold preserves its AAC tail.
    /// Called for a hole or jump of over `BREAK_GAP` before `next`, or a
    /// segment about to outrun the target duration. The open part and
    /// segment close at `end` (a segment's last part may be short), video
    /// waits for a keyframe, and that keyframe is moved to `end` so output
    /// time carries straight on; the playlist marks the new segment as a
    /// discontinuity, since media was lost. A segment cannot be cut on a
    /// frame that is not a keyframe: the multivariant playlist promises
    /// `EXT-X-INDEPENDENT-SEGMENTS`.
    fn break_stream(
        &mut self,
        end: i64,
        next: Pending,
        now: SystemTime,
        continuous_clock: bool,
    ) -> Result<Update, MuxError> {
        let held_video = self.pending_video.take();
        if self.timing.is_none() {
            // Nothing is served before the first segment completes: start
            // over, so the targets come from a whole segment.
            tracing::warn!("timestamps broke before the first segment was complete; starting over");
            let mut next = next;
            next.dts = next.dts.saturating_sub(self.offset);
            let media_loss = self.audio_units().1 != 0;
            self.discard_unpublished_run();
            self.pending_video = (next.sync && next.dts >= 0).then_some(next);
            return Ok(Update {
                media_loss,
                ..Update::default()
            });
        }
        tracing::warn!(
            gap_ms = (next.dts - end) / 90,
            keyframe = next.sync,
            "media broke off (stall, late keyframe or jump in time); new segment from the next keyframe, marked as a discontinuity"
        );
        // An explicit transport hold means audio and the returning IDR
        // share the same clock. Keep whole AAC units up to the existing
        // segment deadline before rebasing. Never carry audio from a
        // stalled or reset clock into the next run.
        let (end, media_loss) = match held_video {
            Some(cur)
                if (continuous_clock || (self.concert_audio && next.dts >= end))
                    && self.audio().is_some() =>
            {
                self.flush_held(cur, now, true, None)?
            }
            _ => (end, false),
        };
        let (closed, end) = self.close_run(end, now)?;
        let rebase = Rebase {
            end,
            continuous_clock,
        };
        if next.sync {
            let mut next = next;
            next.dts = self.resume_video(rebase, next.dts, next.cts);
            self.pending_video = Some(next);
            self.prepare_startup_audio(now);
        } else {
            self.rebase_to = Some(rebase);
            self.open_at_keyframe = true;
        }
        Ok(Update {
            part: closed,
            segment: closed,
            media_loss,
            ..Update::default()
        })
    }

    /// Ingest found transport damage and is withholding video until the
    /// next keyframe. Its timestamps are still the encoder's, so when that
    /// keyframe moves forward by more than `BREAK_GAP` the last good frame is
    /// held across the gap, as a shorter stall is, and the gap's audio is
    /// kept, instead of breaking the run and dropping it. The segment length
    /// limit still applies, and before the part timing is fixed, or on a jump
    /// back, the gap breaks as before.
    pub fn hold_next_gap(&mut self) {
        self.hold_gap = true;
    }

    pub(crate) fn awaiting_concert_idr(&self) -> bool {
        self.concert_audio
            && self.video.is_some()
            && self.pending_video.is_none()
            && self.rebase_to.is_some()
            && self.next_segment.is_none()
    }

    /// A returning IDR can also lead the sound. Let TS hold the picture
    /// on its existing bounded queue until the sound reaches it. Rebasing
    /// the IDR to an earlier sealed AAC edge would erase the audio in flight.
    pub(crate) fn wait_for_concert_audio(&self, dts: i64) -> bool {
        if !self.concert_audio || !self.hold_gap || self.video.is_none() {
            return false;
        }
        let at = dts.saturating_add(self.offset);
        let late = self
            .target
            .zip(self.next_segment.as_ref())
            .is_some_and(|(target, segment)| {
                at > segment.start_dts.saturating_add(target.limit_ticks())
            });
        (self.concert_pause || late)
            && self
                .pending_audio_frontier()
                .is_some_and(|last| (1..=BREAK_GAP).contains(&at.saturating_sub(last)))
    }

    pub(crate) fn stale_concert_idr(&self, dts: i64) -> bool {
        self.concert_pause
            && self.part.as_ref().is_some_and(|part| {
                let late = part
                    .start_dts
                    .saturating_sub(dts.saturating_add(self.offset));
                (1..=BREAK_GAP).contains(&late)
            })
    }

    /// Whether a gap before `next_dts` is held rather than broken.
    fn holds_gap(&self, hold: bool, current_dts: i64, next_dts: i64, sync: bool) -> bool {
        hold && sync && next_dts > current_dts && self.timing.is_some()
    }

    /// The encoder went away; another connection may carry on the stream.
    /// Ends the current run, keeping what it holds: the held audio frame
    /// with its own duration, and the held video frame, whose duration is
    /// unknown, for as long as the frame before it, or until the end of the
    /// audio received if that is later (the last picture holds). Audio past
    /// a full part goes in one short final part, with additional whole
    /// parts permitted for AAC during a transport hold. What cannot fit
    /// the part target and the segment limit is dropped, and then the
    /// update says `media_loss`. Whatever video arrives next, from any
    /// clock, waits for a keyframe, is moved to carry straight on in output
    /// time, opens its part at once, and starts a segment marked as a
    /// discontinuity. Audio-only seals every accepted frame, whose duration
    /// is known, then rebases the next run after a discontinuity. For a cut
    /// on a clock that carries on, see [`Muxer::reconfigure_with_audio_at`].
    pub fn interrupt(&mut self, now: SystemTime) -> Update {
        self.buffers = PayloadBuffers::default();
        self.interrupt_run(None, now, None)
    }

    /// A mixed RTMP disconnect. The last AAC unit has a known end but
    /// the last picture has no successor to give it a duration. Repeating
    /// the previous interval (possibly a skipped picture) can otherwise
    /// insert a hole in the next connection's continuous audio.
    pub(crate) fn finish_with_aac(&mut self, now: SystemTime) -> Update {
        let boundary = self.pending_audio.as_ref().and_then(|sample| {
            // A fragment carries one base time and sample durations. If
            // the source jumped inside this part the last wire timestamp
            // can be ahead of that stored clock. Keep the existing break.
            if let Some(part) = &self.part
                && !part.audio.is_empty()
            {
                let placed = part.audio_end(0..part.audio.len())?;
                if i64::try_from(placed).ok()? != sample.dts {
                    return None;
                }
            }
            self.audio_ticks_up(sample.dts.checked_add(sample.samples)?)
        });
        self.buffers = PayloadBuffers::default();
        self.interrupt_run(None, now, boundary)
    }

    /// [`Muxer::interrupt`], or with `next_dts` a cut on a continuing clock
    /// ([`Muxer::reconfigure_with_audio_at`]).
    fn interrupt_run(
        &mut self,
        next_dts: Option<i64>,
        now: SystemTime,
        aac_boundary: Option<i64>,
    ) -> Update {
        let held = std::mem::take(&mut self.hold_gap);
        if self.fragment_refused {
            self.concert_pause = false;
            return self.interrupt_refused(now);
        }
        if self.concert_pause {
            return self
                .end_concert_pause(None, now)
                .unwrap_or_else(|_| self.interrupt_refused(now));
        }
        if self.video.is_none() {
            self.close_late_audio(false);
            self.audio_run = None;
            let Some(end) = self.audio_end.take() else {
                return Update::default();
            };
            let (closed, end, media_loss) = match self.close_run(end, now) {
                Ok((closed, end)) => (closed, end, false),
                Err(_) if self.fragment_refused => return self.interrupt_refused(now),
                Err(_) => (false, end, true),
            };
            self.rebase_to = Some(Rebase::unknown(end));
            return Update {
                part: closed,
                segment: closed,
                media_loss,
                ..Update::default()
            };
        }
        if self.timing.is_none() {
            self.close_late_audio(false);
            let media_loss = self.audio_units().1 != 0;
            self.discard_unpublished_run();
            return Update {
                media_loss,
                ..Update::default()
            };
        }
        let Some(cur) = self.pending_video.take() else {
            self.close_late_audio(false);
            // Between a cut on a continuing clock and its keyframe: what
            // comes next resumes where the old run ended, as after any cut.
            // The audio carried for the keyframe's part has no part now.
            // A non-keyframe break closed the previous segment, but the
            // last audio frame can still be waiting for a successor. It
            // has no part now and belongs to the departing input clock.
            let mut media_loss = self.pending_audio.take().is_some();
            if let Some(end) = self.cut_end.take() {
                self.rebase_to = Some(Rebase::unknown(end));
                media_loss |= !self.carried_audio.is_empty();
                self.carried_audio.clear();
            }
            return Update {
                media_loss,
                ..Update::default()
            };
        };
        let continuing = next_dts
            .map(|next| next.saturating_add(self.offset))
            .filter(|&next| self.continues(cur.dts, next));
        if let Some(next) = continuing {
            return match self.cut_continuing(cur, next, now) {
                Ok(update) => update,
                Err(_) => self.interrupt_refused(now),
            };
        }
        self.open_at_keyframe = true;
        let (end, lost) = match self.flush_held(cur, now, held && next_dts.is_none(), aac_boundary)
        {
            Ok(flushed) => flushed,
            Err(_) => return self.interrupt_refused(now),
        };
        self.close_late_audio(false);
        let (closed, end, media_loss) = match self.close_run(end, now) {
            Ok((closed, end)) => (closed, end, lost),
            Err(_) if self.fragment_refused => return self.interrupt_refused(now),
            Err(_) => (false, end, true),
        };
        self.rebase_to = Some(Rebase::unknown(end));
        // A clock that carries on past a gap too long to hold: its audio
        // stamped before the next keyframe can still arrive, and has no
        // part to join once the next run is rebased. It is counted.
        if let Some(next) = next_dts.map(|next| next.saturating_add(self.offset)) {
            self.open_late_audio(next, true);
        }
        Update {
            part: closed,
            segment: closed,
            media_loss,
            ..Update::default()
        }
    }

    /// Whether a cut on a continuing clock can end the run at the next
    /// keyframe, `next` (output time): later than the held frame, by no
    /// more than a break, and inside the open segment's limit.
    fn continues(&self, held: i64, next: i64) -> bool {
        let start = self.next_segment.as_ref().map_or(held, |s| s.start_dts);
        next > held
            && next - held <= BREAK_GAP
            && self.target.is_none_or(|t| next - start <= t.limit_ticks())
    }

    /// A cut on a continuing clock: the held audio and video frames go into
    /// the run, the video frame lasting until the next keyframe at `next`
    /// as far as the open part's target and the segment's limit allow, and
    /// the segment ends with its media, so `EXTINF` is the sum of its parts.
    /// A longer gap falls at the discontinuity. Output time is not moved.
    /// Audio past the segment's end is carried to the next run's first
    /// part, and the late-audio window opens ([`Muxer::late_audio_epoch`]).
    fn cut_continuing(
        &mut self,
        cur: Pending,
        next: i64,
        now: SystemTime,
    ) -> Result<Update, MuxError> {
        let held = cur.dts;
        self.open_video_part(cur.dts, now);
        let mut lost = self.flush_held_audio();
        // A window an earlier cut left open ends here.
        self.close_late_audio(false);
        let audio = self.placed_audio;
        let mut end = next;
        if let (Some(timing), Some(part)) = (self.timing, self.part.as_ref()) {
            end = end.min(part.start_dts.saturating_add(timing.target));
        }
        if let (Some(target), Some(segment)) = (self.target, self.next_segment.as_ref()) {
            end = end.min(segment.start_dts.saturating_add(target.limit_ticks()));
        }
        let fits = end > cur.dts
            && self.next_segment.as_ref().is_some_and(|segment| {
                segment
                    .bytes
                    .checked_add(segment.audio_bytes)
                    .and_then(|n| n.checked_add(cur.data.len()))
                    .is_some_and(|n| n <= MAX_SEGMENT_BYTES)
            });
        if fits {
            if let Some(segment) = self.next_segment.as_mut() {
                segment.bytes += cur.data.len();
            }
            let frame = Frame {
                dts: cur.dts,
                next_dts: end,
                cts: cur.cts,
                sync: cur.sync,
                data: cur.data,
            };
            self.place_video(frame, true)?;
        } else {
            lost = true;
            if self.part.as_ref().is_some_and(|p| !p.video.is_empty()) {
                self.rotate_part(cur.dts, cur.dts)?;
            }
        }
        // The part after the cut holds only the audio past the old end.
        let leftover = self.part.take();
        let closed = self
            .next_segment
            .as_ref()
            .is_some_and(|s| !s.parts.is_empty());
        // The segment ends with its media.
        let end = match &self.next_segment {
            Some(segment) if closed => segment.media_end,
            _ => end,
        };
        if closed {
            self.note_run_end();
            self.rotate_segment(end, now, false)?;
        } else {
            self.next_segment = None;
        }
        if let Some(part) = leftover {
            self.carried_audio = part.audio_times.into_iter().zip(part.audio).collect();
        }
        tracing::debug!(
            gap_ms = (next - held) / 90,
            held_ms = (end - held) / 90,
            audio_past_ms = audio.map_or(0, |(_, a)| (a - held) / 90),
            carried = self.carried_audio.len(),
            "codec change cut: the old run ends with its media"
        );
        self.pending_video = None;
        self.discontinuity_next = true;
        self.breaks += 1;
        self.rebase_to = None;
        self.cut_end = Some(end);
        self.open_late_audio(next, false);
        self.open_at_keyframe = true;
        Ok(Update {
            part: fits || closed,
            segment: closed,
            media_loss: lost,
            ..Update::default()
        })
    }

    /// Opens the late-audio window of a cut whose next keyframe is at
    /// `keyframe` (output time), from half-way through the last audio frame
    /// taken: a repeat of that frame is refused, and the frame after it,
    /// whatever its rounding, is late audio. With no audio short of the
    /// keyframe, there is nothing to wait for. `closed`: the next run has
    /// no part late audio may join.
    fn open_late_audio(&mut self, keyframe: i64, closed: bool) {
        let Some((at, end)) = self.placed_audio.filter(|_| self.audio.is_some()) else {
            self.audio_floor = self.audio_floor.max(keyframe);
            return;
        };
        let floor = at + (end - at) / 2;
        self.audio_floor = floor;
        if floor >= keyframe {
            return;
        }
        self.late_audio = Some(LateAudio {
            epoch: self.init.id,
            floor,
            keyframe,
            closed,
            reached: end,
            frame: end - at,
            dropped: 0,
        });
    }

    /// Ends the late-audio window. `caught_up`: audio stamped at or after
    /// the keyframe has arrived, so no more is late. Otherwise (the next
    /// cut, video two seconds on, a change of audio) the epoch is also
    /// counted as lost if its audio ends more than one frame short of the
    /// keyframe, or the held frame is late and will be dropped. Anything
    /// stamped before the keyframe that arrives later is refused.
    fn close_late_audio(&mut self, caught_up: bool) {
        let Some(late) = self.late_audio.take() else {
            return;
        };
        let held_late = self
            .pending_audio
            .as_ref()
            .and_then(|held| self.audio_ticks(held.dts))
            .is_some_and(|at| at >= late.floor && at < late.keyframe);
        let short = late.reached.saturating_add(late.frame) < late.keyframe;
        let lost = late.dropped > 0 || (!caught_up && (short || held_late));
        if lost {
            self.note_late_loss(late.epoch);
        }
        self.audio_floor = self.audio_floor.max(late.keyframe);
        tracing::debug!(
            epoch = late.epoch,
            dropped = late.dropped,
            caught_up,
            short_ms = (late.keyframe - late.reached) / 90,
            lost,
            "late audio window closed"
        );
    }

    fn note_late_loss(&mut self, epoch: u64) {
        if !self.late_lost.contains(&epoch) {
            // Bounded for a caller that never drains it: the oldest go.
            if self.late_lost.len() >= MAX_LATE_LOST {
                self.late_lost.remove(0);
            }
            self.late_lost.push(epoch);
        }
    }

    /// Whether audio at `at` (output time) is late audio with no part to
    /// join: stamped in the window, arriving after the new run's first
    /// part closed (or before it opened). It is counted against its epoch.
    fn drop_late(&mut self, at: i64) -> bool {
        let no_part = self.part.is_none();
        let Some(late) = self.late_audio.as_mut() else {
            return false;
        };
        if !(late.closed || no_part) || at < late.floor || at >= late.keyframe {
            return false;
        }
        late.dropped += 1;
        self.late_dropped += 1;
        let epoch = late.epoch;
        self.note_late_loss(epoch);
        true
    }

    /// A run took the audio frame from `at` to `end` (output time).
    fn took_audio(&mut self, at: i64, end: i64) {
        self.placed_audio = Some((at, end));
        if let Some(late) = self.late_audio.as_mut() {
            late.reached = late.reached.max(end);
        }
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

    /// Before an interrupt cuts a video-led run: writes the held audio frame
    /// and the held video frame into it, so the cut loses nothing it has.
    /// Returns where the run now ends, and whether anything still had to go.
    ///
    /// - The held audio frame keeps its own duration (1024 samples for AAC,
    ///   the TOC duration for Opus), as a frame before a gap does.
    /// - The held video frame's duration is unknown, since no frame follows
    ///   it. It lasts as long as the frame before it did (or, with no frame
    ///   before it, the SPS frame rate's interval, else 1/30 s), and longer
    ///   if audio already received runs past that: then until the audio's
    ///   end, so the run ends with both tracks and the next run does not
    ///   overlap this one's audio. The last picture holds while that audio
    ///   plays.
    /// - Neither may carry the open part past the part target or the
    ///   segment past its limit, or `EXTINF` and `PART DURATION` would not
    ///   match the media. The video frame then ends at the part's target,
    ///   and audio past it goes in one short final part of the segment, as
    ///   long as that part fits within a part target and the segment limit.
    ///   After transport damage, consecutive AAC can instead fill several
    ///   complete parts before that final part, within the same segment.
    ///   What still cannot fit is dropped and reported as lost.
    fn flush_held(
        &mut self,
        cur: Pending,
        now: SystemTime,
        transport_hold: bool,
        aac_boundary: Option<i64>,
    ) -> Result<(i64, bool), MuxError> {
        let Some(timing) = self.timing else {
            return Ok((cur.dts, true));
        };
        self.open_video_part(cur.dts, now);
        let mut lost = self.flush_held_audio();
        let (Some(part), Some(segment)) = (self.part.as_ref(), self.next_segment.as_ref()) else {
            return Ok((cur.dts, true));
        };
        // Round the absolute end only once. Adding a rounded duration
        // to a floored start can end a separate 44.1 kHz tail part one
        // tick early and overlap the next connection by one AAC sample.
        let stored_end = |range| self.audio_ticks_up(i64::try_from(part.audio_end(range)?).ok()?);
        let units = part.audio.len();
        let audio_end = stored_end(0..units);
        let frame = self.last_frame_ticks.filter(|t| *t > 0).unwrap_or_else(|| {
            self.video
                .as_ref()
                .and_then(VideoConfig::fps)
                .filter(|fps| *fps >= 1.0)
                .map_or(3000, |fps| {
                    (f64::from(VIDEO_TIMESCALE) / fps).round() as i64
                })
        });
        // A terminal RTMP picture can end at the sealed AAC boundary.
        // Keep every real DTS/PTS, including reordering, and never treat
        // missing or stopped audio as a continuous tail. RTMP rounds each
        // timestamp to milliseconds, so a tie may be just under 1 ms
        // before the picture. It still needs one positive video tick.
        let wanted = match (aac_boundary, audio_end) {
            (Some(end), Some(placed))
                if !transport_hold
                    && !lost
                    && cur.cts == 0
                    && self.presented_end.is_none_or(|p| p <= cur.dts)
                    && end == placed
                    && end > cur.dts.saturating_sub(90) =>
            {
                end.max(cur.dts + 1)
            }
            _ => audio_end.map_or(cur.dts + frame, |a| a.max(cur.dts + frame)),
        };
        let part_limit = part.start_dts + timing.target;
        let segment_limit = self.target.map_or(i64::MAX, |t| {
            segment.start_dts.saturating_add(t.limit_ticks())
        });
        let limit = part_limit.min(segment_limit);
        let mut end = wanted.min(limit);
        if end <= cur.dts {
            return Ok((cur.dts, true));
        }
        // Decide membership separately from the rounded video cut.
        // A late wire stamp inside this part can follow the video end
        // while its entire encoded sample still fits. A new part has
        // its own base time, so measure each candidate run separately.
        let mut split = part.audio_times.partition_point(|&(at, _)| at < limit);
        let retain_aac = transport_hold && self.audio().is_some();
        let tail_end = |from: usize, start| {
            if part.audio_times.get(from)?.0 < start {
                return None;
            }
            stored_end(from..units)
                .filter(|&to| to > start && to <= segment_limit && to - start <= timing.target)
        };
        // A straddling unit can itself be the whole tail. Leave it
        // for that part if the picture can end on its real boundary.
        // Never shorten an interior part below the 85% cut.
        if let Some(index) = split.checked_sub(1)
            && stored_end(0..split).is_some_and(|to| to > end)
        {
            let (at, base) = part.audio_times[index];
            if at > cur.dts
                && at < end
                && at - part.start_dts >= timing.cut
                && end < segment_limit
                && (retain_aac || tail_end(index, at).is_some())
            {
                // A damaged tail may stop before even its first unit.
                // The preceding unit must still end before the resume.
                end = if retain_aac {
                    i64::try_from(base)
                        .ok()
                        .and_then(|n| self.audio_ticks_up(n))
                        .unwrap_or(at)
                } else {
                    at
                };
                split = index;
            } else {
                // The picture cannot end before this unit. Keep it only
                // if a following part moves the resume point beyond it.
                let follows = if retain_aac {
                    end - part.start_dts >= timing.cut
                        && self
                            .aac_tail_part(split, end, segment_limit, timing)
                            .is_some()
                } else {
                    tail_end(split, end).is_some()
                };
                if !follows {
                    split = index;
                }
            }
        }
        let can_append = split < units && end - part.start_dts >= timing.cut && end < segment_limit;
        let tail = tail_end(split, end);
        let total = segment
            .bytes
            .checked_add(segment.audio_bytes)
            .and_then(|n| n.checked_add(cur.data.len()));
        if total.is_none_or(|n| n > MAX_SEGMENT_BYTES) {
            return Ok((cur.dts, true));
        }
        if let Some(segment) = self.next_segment.as_mut() {
            segment.bytes += cur.data.len();
        }
        let frame = Frame {
            dts: cur.dts,
            next_dts: end,
            cts: cur.cts,
            sync: cur.sync,
            data: cur.data,
        };
        self.place_video_with_audio(frame, true, Some(split))?;
        if can_append {
            if retain_aac {
                end = self.seal_aac_tail(end, segment_limit, timing)?;
            } else if let Some(tail) = tail {
                self.rotate_prefix(tail, tail, units - split)?;
                end = tail;
            }
        }
        lost |= self.part.as_ref().is_some_and(|p| !p.audio.is_empty());
        Ok((end, lost))
    }

    /// Plan one legal AAC part before moving any samples. The picture
    /// cut and the actual tail writer must agree on whether a part follows.
    fn aac_tail_part(
        &self,
        from: usize,
        end: i64,
        limit: i64,
        timing: PartTiming,
    ) -> Option<(i64, usize)> {
        let part = self.part.as_ref()?;
        let &(at, mut next) = part.audio_times.get(from)?;
        let first = next;
        let rate = self.audio()?.sample_rate;
        // As with AAC clock checks on input, allow up to two milliseconds
        // of timestamp quantisation, plus one sample for rounding.
        let tolerance = self
            .audio()
            .filter(|_| self.concert_audio)
            .map_or(2, |a| concert_aac_tolerance(a.sample_rate) as u64);
        let maximum_lead = if self.concert_audio {
            self.concert_aac_step()
        } else {
            self.audio_ticks_up(AAC_FRAME)
        }
        .unwrap_or(0);
        let rounded_start = i64::try_from(next)
            .ok()
            .and_then(|n| self.audio_ticks_up(n));
        if (at < end && rounded_start != Some(end)) || at - end > maximum_lead {
            return None;
        }
        // As during a live pause, a late first unit leaves a hole after
        // the clamped picture. Only actual audio spends the part target.
        let media_start = if self.concert_pause { end.max(at) } else { end };
        let deadline = media_start.saturating_add(timing.target).min(limit);
        let mut cut = end;
        let mut count = 0;
        for (index, (&(_, base), sample)) in part.audio_times[from..]
            .iter()
            .zip(&part.audio[from..])
            .enumerate()
        {
            if base != next || i64::from(sample.duration).abs_diff(AAC_FRAME) > tolerance {
                break;
            }
            next = base.saturating_add(u64::from(sample.duration));
            if i128::from(next - first) * i128::from(VIDEO_TIMESCALE)
                > i128::from(timing.target) * i128::from(rate)
            {
                break;
            }
            // The next wire timestamp is rounded down. The next
            // unit might not seal, so close after this exact sample.
            let boundary = i64::try_from(next)
                .ok()
                .and_then(|n| self.audio_ticks_up(n));
            let Some(at) = boundary.filter(|&at| at > cut && at <= deadline) else {
                break;
            };
            cut = at;
            count = index + 1;
        }
        (count != 0).then_some((cut, count))
    }

    /// A damaged picture does not invalidate the complete AAC after it.
    /// Cut only at real sample boundaries. Do not span a missing PES with
    /// one track run, invent frames or open a segment without a keyframe.
    fn seal_aac_tail(
        &mut self,
        mut end: i64,
        limit: i64,
        timing: PartTiming,
    ) -> Result<i64, MuxError> {
        // Bound work even with a very long first segment or tiny parts.
        for _ in 0..64 {
            let Some((cut, count)) = self.aac_tail_part(0, end, limit, timing) else {
                break;
            };
            // A crossing AAC unit in the preceding picture part is not
            // part of this trun. Both clocks must meet the interior cut.
            let last = cut - end < timing.cut || !self.full_aac_part(count, timing);
            self.rotate_prefix(cut, cut, count)?;
            end = cut;
            if last {
                break;
            }
        }
        Ok(end)
    }

    fn full_aac_part(&self, count: usize, timing: PartTiming) -> bool {
        let (Some(part), Some(audio)) = (&self.part, self.audio()) else {
            return false;
        };
        let samples: u64 = part.audio[..count]
            .iter()
            .map(|s| u64::from(s.duration))
            .sum();
        i128::from(samples) * i128::from(VIDEO_TIMESCALE) * 100
            >= i128::from(timing.target) * 85 * i128::from(audio.sample_rate)
    }

    /// The held audio frame into the open part, with its own duration.
    /// Returns whether it had to be dropped. A frame from before this run
    /// (under the floor a rebase set) is not this run's to keep, and late
    /// audio with no part to join is dropped as [`Muxer::push_audio`]
    /// drops it, counted against its own epoch.
    fn flush_held_audio(&mut self) -> bool {
        let Some(held) = self.pending_audio.take() else {
            return false;
        };
        if self.audio.is_none() {
            return false;
        }
        let Some(at) = self.audio_ticks(held.dts) else {
            return true;
        };
        if self.drop_late(at) || at < self.audio_floor {
            return false;
        }
        let end = self
            .audio_ticks_up(held.samples)
            .map_or(at, |ticks| at.saturating_add(ticks));
        let (Some(part), Some(segment)) = (self.part.as_mut(), self.next_segment.as_mut()) else {
            return true;
        };
        let bytes = segment
            .bytes
            .checked_add(segment.audio_bytes)
            .and_then(|n| n.checked_add(held.data.len()));
        if part.audio.len() >= MAX_OPEN_AUDIO_SAMPLES || bytes.is_none_or(|n| n > MAX_SEGMENT_BYTES)
        {
            return true;
        }
        segment.audio_bytes += held.data.len();
        part.audio_times.push((at, held.dts as u64));
        part.audio.push(Sample {
            duration: held.samples as u32,
            cts: 0,
            sync: true,
            data: held.data,
        });
        self.took_audio(at, end);
        false
    }

    // A refused unsealed suffix must not extend the accepted prefix's duration.
    // Seal only already-admitted parts, then discard unencoded pending input.
    fn interrupt_refused(&mut self, now: SystemTime) -> Update {
        self.close_late_audio(false);
        self.cut_end = None;
        self.carried_audio.clear();
        let had_run =
            self.next_segment.is_some() || self.pending_video.is_some() || self.audio_run.is_some();
        self.part = None;
        self.pending_video = None;
        self.pending_audio = None;
        self.learning.clear();
        self.audio_run = None;
        self.audio_end = None;
        // A refused first part has no open segment media to close. The
        // last admitted part still owns the audio and presentation clocks,
        // even when a new segment or codec epoch has already opened.
        if let Some(clock) = self.sealed_clock {
            self.presented_end = clock.presented_end;
            self.rebase_to = Some(Rebase::unknown(clock.end));
            self.open_at_keyframe = true;
        } else {
            self.presented_end = None;
        }
        let end = self
            .next_segment
            .as_ref()
            .filter(|segment| !segment.parts.is_empty())
            .map(|segment| segment.media_end);
        let closed = if let Some(end) = end {
            self.note_run_end();
            self.rotate_segment(end, now, false).is_ok()
        } else {
            self.next_segment = None;
            false
        };
        self.discontinuity_next = true;
        if had_run {
            self.breaks += 1;
        }
        Update {
            segment: closed,
            media_loss: true,
            ..Update::default()
        }
    }

    /// Closes the open part and segment at `end`, drops the held frame,
    /// and marks the next segment as a discontinuity. Returns whether a
    /// segment was closed, and where it ends: with its media, so before
    /// `end` if the last part was a clamped frame's or the open part,
    /// with no video, is dropped. The next run resumes there.
    fn close_run(&mut self, end: i64, now: SystemTime) -> Result<(bool, i64), MuxError> {
        if let Some(part) = self.part.as_ref().filter(|p| !p.video.is_empty()) {
            // A timestamp break can leave an unsealed picture shorter
            // than its final audio packet. Hold that last picture through
            // the packet where both targets permit, without bringing
            // another packet into this run or retiming reordered frames.
            let split = part.audio_before(end);
            let mut cut = end;
            if self.presented_end == Some(end)
                && let Some(at) = part.audio_end(0..split)
                && let Ok(sample) = i64::try_from(at)
                && let Some(at) = self.audio_ticks_up(sample)
                && at > end
                && self.timing.is_some_and(|t| at - part.start_dts <= t.target)
                && let (Some(target), Some(segment)) = (self.target, &self.next_segment)
                && at - segment.start_dts <= target.limit_ticks()
                && let Some(frame) = self.part.as_mut().and_then(|p| p.video.last_mut())
                && frame.cts == 0
            {
                frame.duration += (at - end) as u32;
                self.presented_end = Some(at);
                cut = at;
            }
            self.rotate_prefix(cut, cut, split)?;
        } else if self.video.is_none() && self.part.as_ref().is_some_and(|p| !p.audio.is_empty()) {
            self.rotate_part(end, end)?;
        }
        // An open part with no video (audio alone) is dropped.
        self.part = None;
        let closed = self
            .next_segment
            .as_ref()
            .is_some_and(|s| !s.parts.is_empty());
        let end = match &self.next_segment {
            Some(segment) if closed => segment.media_end,
            _ => end,
        };
        let result = if closed {
            self.note_run_end();
            self.rotate_segment(end, now, false)
        } else {
            self.next_segment = None;
            Ok(())
        };
        self.pending_video = None;
        self.discontinuity_next = true;
        self.breaks += 1;
        // EXTINF still describes just the admitted part spans. Resume
        // after both tracks if the final audio unit straddles a video cut.
        let resume = self.sealed_clock.map_or(end, |clock| clock.end.max(end));
        result.map(|()| (closed, resume))
    }

    /// Where a keyframe with composition offset `cts` resumes a run that
    /// ended at `end`: there, unless the old run's reordered frames are still
    /// presented past it. Then later, so display time never steps back; the
    /// decode-time hole this leaves is at most the old run's reorder delay.
    fn resume_at(&self, end: i64, cts: i32) -> i64 {
        self.presented_end
            .map_or(end, |presented| end.max(presented - i64::from(cts)))
    }

    fn resume_video(&mut self, rebase: Rebase, from: i64, cts: i32) -> i64 {
        let to = self.resume_at(rebase.end, cts);
        let skipped = (rebase.continuous_clock && from >= to)
            .then(|| ticks_to_duration(from.saturating_sub(to), VIDEO_TIMESCALE));
        self.note_recording_cut(to.saturating_add(i64::from(cts)), skipped);
        self.rebase(from, to);
        to
    }

    fn note_recording_cut(&mut self, pts: i64, skipped: Option<Duration>) {
        // If another cut happens before this run ever seals a part, keep
        // the next real resume position, but the missing span is uncertain.
        self.recording_cut = u64::try_from(pts).ok().map(|pts_90khz| RecordingCut {
            pts_90khz,
            skipped: if self.recording_cut.is_some() {
                None
            } else {
                skipped
            },
        });
    }

    /// Moves output time so that input now at output `from` lands at `to`.
    fn rebase(&mut self, from: i64, to: i64) {
        self.hold_gap = false;
        let shift = to.saturating_sub(from);
        self.offset = self.offset.saturating_add(shift);
        // The first aligned packet is timestamped in whole audio samples.
        // Compare it with the same round trip through the audio clock.
        self.audio_floor = match self.audio.map(|a| a.sample_rate()) {
            Some(rate) if rate > 0 => {
                let samples = to.saturating_mul(i64::from(rate)) / i64::from(VIDEO_TIMESCALE);
                self.audio_ticks(samples).unwrap_or(to)
            }
            _ => to,
        };
        if let Some(late) = self.late_audio.as_mut() {
            // Late audio is stamped on the input clock.
            late.floor = late.floor.saturating_add(shift);
            late.keyframe = late.keyframe.saturating_add(shift);
            late.reached = late.reached.saturating_add(shift);
        }
        // Its timestamp was taken with the old offset.
        self.pending_audio = None;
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

    /// If a pause is about to exhaust its fixed segment, or AAC itself
    /// breaks, move to a separate run before accepting the next sample.
    /// Only switch when a whole AAC part fits the inherited timing.
    pub(crate) fn concert_fallback(&self, pts: i64) -> Option<ConcertFallback> {
        if !self.concert_audio || !self.hold_gap || self.video.is_none() {
            return None;
        }
        let aac = self.audio()?;
        let segment = self.next_segment.as_ref()?;
        let target = self.target?;
        let frame = self.audio_ticks_up(AAC_FRAME)?;
        let at = pts.saturating_add(self.offset);
        let limit = segment.start_dts.saturating_add(target.limit_ticks());
        // Compare in the sample timescale used by stage_admitted_audio.
        // Converting the held sample back to ticks first can add several
        // ticks of rounding at 16 kHz, making a legal 2 ms step look lost.
        let sample = at.saturating_mul(i64::from(aac.sample_rate)) / i64::from(VIDEO_TIMESCALE);
        let gap = self.pending_audio.as_ref().is_some_and(|p| {
            sample.abs_diff(p.dts.saturating_add(AAC_FRAME))
                > concert_aac_tolerance(aac.sample_rate) as u64
        });
        let reason = if gap {
            ConcertFallback::AudioGap
        } else if at.saturating_add(frame) > limit {
            ConcertFallback::Deadline
        } else {
            return None;
        };
        self.check_audio_part_timing(*aac).ok().map(|_| reason)
    }

    /// A complete AAC successor proves the encoder clock has passed
    /// this part. Publish one part now, without waiting for the IDR.
    /// No synthetic video, new timing or unbounded batch of held parts.
    pub(crate) fn advance_concert_audio(&mut self) -> Result<Update, MuxError> {
        if !self.concert_audio || !self.hold_gap || self.video.is_none() || self.audio().is_none() {
            return Ok(Update::default());
        }
        let (Some(frontier), Some(timing), Some(target), Some(part), Some(segment)) = (
            self.pending_audio_frontier(),
            self.timing,
            self.target,
            &self.part,
            &self.next_segment,
        ) else {
            return Ok(Update::default());
        };
        let deadline = segment.start_dts.saturating_add(target.limit_ticks());
        let start = part.start_dts;
        let maximum = start.saturating_add(timing.target);
        // Keep two frames of interleave without adding a startup-sized
        // delay to every hold. Reject an already sealed IDR at ingest.
        let safe = frontier.saturating_sub(self.audio_ticks_up(2 * AAC_FRAME).unwrap_or(0));
        if maximum > deadline {
            return Ok(Update::default());
        }
        if !self.concert_pause {
            let Some(frame) = self.pending_video.as_ref() else {
                return Ok(Update::default());
            };
            if safe < maximum || frame.dts >= maximum {
                return Ok(Update::default());
            }
            // Start the first independent AAC part on its own sample.
            // A cut at the picture limit could leave almost a full AAC
            // frame playing from the mixed part and too little sound
            // in the next trun to satisfy the 85% rule.
            let boundary = part
                .audio_times
                .iter()
                .rev()
                .map(|&(at, _)| at)
                .find(|&at| at > frame.dts && (start + timing.cut..=maximum).contains(&at))
                .unwrap_or(maximum);
            // The real trailing picture covers the first complete part.
            // As for any clamped stall it can be displayed for longer.
            let bytes = segment
                .bytes
                .checked_add(frame.data.len())
                .filter(|bytes| {
                    bytes
                        .saturating_add(segment.audio_bytes)
                        .saturating_add(self.pending_audio.as_ref().map_or(0, |a| a.data.len()))
                        <= MAX_SEGMENT_BYTES
                })
                .ok_or(MuxError::SegmentTooLarge)?;
            self.next_segment.as_mut().expect("open segment").bytes = bytes;
            let frame = self.pending_video.take().expect("held picture");
            self.place_video(
                Frame {
                    dts: frame.dts,
                    next_dts: boundary,
                    cts: frame.cts,
                    sync: frame.sync,
                    data: frame.data,
                },
                true,
            )?;
            self.concert_pause = true;
        } else {
            if safe.saturating_sub(start) < timing.cut {
                return Ok(Update::default());
            }
            // Sound can start late. As for a clamped picture the hole
            // stays in the span, never in the advertised media duration.
            let Some(&(first, _)) = part.audio_times.first() else {
                return Ok(Update::default());
            };
            if first.saturating_sub(start) > self.concert_aac_step().unwrap_or(0) {
                return Ok(Update::default());
            }
            let media_start = start.max(first);
            let Some((cut, count)) = self.aac_tail_part(0, media_start, safe.min(deadline), timing)
            else {
                return Ok(Update::default());
            };
            if cut - media_start < timing.cut || !self.full_aac_part(count, timing) {
                return Ok(Update::default());
            }
            self.rotate_prefix(cut, cut, count)?;
        }
        Ok(Update {
            part: true,
            ..Update::default()
        })
    }

    /// A returning keyframe continues the original clock. An interrupt
    /// or a late keyframe seals only whole AAC that fits the fixed target.
    fn end_concert_pause(
        &mut self,
        resume: Option<i64>,
        now: SystemTime,
    ) -> Result<Update, MuxError> {
        // Keep the same late-audio timing through the final rotation,
        // including when admission fails and the caller must recover.
        let result = self.finish_concert_pause(resume, now);
        self.concert_pause = false;
        result
    }

    fn finish_concert_pause(
        &mut self,
        resume: Option<i64>,
        now: SystemTime,
    ) -> Result<Update, MuxError> {
        let (Some(part), Some(segment), Some(timing), Some(target)) =
            (&self.part, &self.next_segment, self.timing, self.target)
        else {
            return Err(MuxError::InvalidTracks);
        };
        let limit = segment.start_dts.saturating_add(target.limit_ticks());
        let start = part.start_dts;
        if let Some(at) = resume.filter(|&at| (start..=limit).contains(&at))
            && self
                .pending_audio_frontier()
                .is_none_or(|last| at.saturating_sub(last) <= BREAK_GAP)
        {
            // Do not invent media between the last sealed part and an
            // early IDR. Close on whole AAC, keeping a straddling sample
            // and any late interleaved audio with the returning picture.
            if self.pending_audio_frontier().is_some_and(|p| {
                at.saturating_sub(p) >= timing.cut
                    && p.saturating_add(self.audio_ticks_up(AAC_FRAME).unwrap_or(0)) <= at
            }) && self.flush_held_audio()
            {
                return Err(MuxError::SegmentTooLarge);
            }
            let end = self.seal_aac_tail(start, at, timing)?;
            if at.saturating_sub(end) < timing.cut {
                self.rotate_segment(end, now, true)?;
                return Ok(Update {
                    part: true,
                    segment: true,
                    ..Update::default()
                });
            }
        }
        let start = self.part.as_ref().map_or(start, |p| p.start_dts);
        self.open_at_keyframe = true;
        let mut media_loss = self.flush_held_audio();
        // A returning picture outside the available AAC clock cannot
        // preserve the unobserved interval. Report the discontinuity.
        media_loss |= resume.is_some();
        let end = self.seal_aac_tail(start, limit, timing)?;
        media_loss |= self
            .part
            .as_ref()
            .is_some_and(|part| !part.audio.is_empty());
        self.close_late_audio(false);
        let (closed, end) = self.close_run(end, now)?;
        self.rebase_to = Some(Rebase {
            end,
            continuous_clock: resume.is_some(),
        });
        Ok(Update {
            part: closed,
            segment: closed,
            media_loss,
            ..Update::default()
        })
    }

    fn concert_aac_step(&self) -> Option<i64> {
        self.audio_ticks_up(AAC_FRAME + concert_aac_tolerance(self.audio()?.sample_rate))
    }

    /// A concert programme can change from mixed to audio and back.
    /// Ensure the cutting window always contains an AAC boundary, even at
    /// 16 or 24 kHz. Keep the original picture cadence whenever it fits.
    fn concert_timing(&self, timing: PartTiming) -> PartTiming {
        if !self.concert_audio {
            return timing;
        }
        let Some(frame) = self.concert_aac_step() else {
            return timing;
        };
        // Fifteen percent of 90 ticks per millisecond, with rounding
        // slack at both sample boundaries, rounded up to whole ms.
        let minimum_ms = ((frame + 2) * 100 + (15 * 90 - 1)) / (15 * 90);
        let target = timing.target.max(minimum_ms * 90);
        PartTiming {
            target,
            cut: (target * 85 + 99) / 100,
        }
    }

    pub(crate) fn can_begin_concert_audio(&self, config: AacConfig) -> bool {
        self.check_audio_part_timing(config).is_ok()
    }

    /// Keep the learned target if a complete AAC part fits even after a
    /// frame straddling the longest picture part. A frame beginning at
    /// or after the cut can instead start the tail itself. Otherwise its
    /// maximum lead into that tail is one AAC frame less the cut window.
    /// Reserve rounding room at each boundary, as for audio-only input.
    fn allow_aac_tail(&self, timing: PartTiming, durations: &[u32]) -> PartTiming {
        let Some(audio) = self.audio().filter(|a| a.sample_rate != 0) else {
            return timing;
        };
        let Some(step) = self.audio_ticks_up(AAC_FRAME) else {
            return timing;
        };
        let lead = (step + 2 - (timing.target - timing.cut)).max(0);
        let end = Self::aac_part_end(timing.cut, audio.sample_rate);
        if end + i128::from(lead) < i128::from(timing.target) {
            return timing;
        }
        // Before first publication only, select a whole picture group
        // whose 15% window spans an AAC frame. Preserve the same 1 ms
        // jitter allowance as PartTiming::new, including at 50 and 60 fps.
        let minimum_ms = ((step + 2) * 100 + (15 * 90 - 1)) / (15 * 90);
        let cut = (minimum_ms * 90 * 85 + 99) / 100;
        let frame = crate::typical_frame(durations).clamp(90, 200 * 90);
        let frames = (cut + crate::JITTER + frame - 1) / frame;
        PartTiming::new(
            ticks_to_duration(frames * frame, VIDEO_TIMESCALE),
            durations,
        )
    }

    fn aac_part_end(cut: i64, rate: u32) -> i128 {
        let frame_ticks = i128::from(AAC_FRAME) * i128::from(VIDEO_TIMESCALE);
        let rate = i128::from(rate);
        let count = (i128::from(cut) * rate + frame_ticks - 1) / frame_ticks;
        (count * frame_ticks + rate - 1) / rate
    }

    fn check_audio_part_timing(&self, audio: AacConfig) -> Result<PartTiming, MuxError> {
        let rate = i64::from(audio.sample_rate);
        let frame = (AAC_FRAME * i64::from(VIDEO_TIMESCALE) + rate - 1) / rate;
        let timing = self.timing.unwrap_or_else(|| {
            if self.concert_audio {
                // With no picture yet use the default H.264 cadence. It
                // accommodates 15, 23.976, 24, 25, 30, 50 and 60 fps.
                self.concert_timing(PartTiming::new(self.cfg.part_min, &[]))
            } else {
                PartTiming::new(self.cfg.part_min, &[frame as u32])
            }
        });
        // AAC frames cannot be split or shortened to fit an inherited target.
        let end = Self::aac_part_end(timing.cut, audio.sample_rate);
        if end + 1 > i128::from(timing.target) {
            return Err(MuxError::InvalidAudio);
        }
        Ok(timing)
    }

    /// Audio-only Opus part timing: fixed, like AAC's, from the first packet's
    /// duration, so a stream of 20 ms packets gets the same parts as a 30 fps
    /// stream of five-frame multiples. A later packet must fit the fixed part
    /// target on its own. Opus frame sizes are whole multiples of 120 samples,
    /// 225 ticks at 90 kHz, so the conversion is exact.
    fn check_opus_part_timing(&self, samples: i64) -> Result<PartTiming, MuxError> {
        let ticks =
            samples * i64::from(VIDEO_TIMESCALE) / i64::from(crate::codec::OPUS_SAMPLE_RATE);
        let timing = self
            .timing
            .unwrap_or_else(|| Self::opus_part_timing(self.cfg.part_min, ticks));
        // Unreachable for a valid packet: a fresh target is at least 120 ms
        // and reconfiguration refuses a shorter inherited one.
        if ticks > timing.target {
            return Err(MuxError::InvalidAudio);
        }
        Ok(timing)
    }

    /// The part timing a first Opus packet of `ticks` fixes: as for any
    /// frame duration, but never a target under the longest valid packet
    /// (120 ms), so every later packet fits a part of its own. A
    /// `part_min` that would give less gives 120 ms parts.
    fn opus_part_timing(part_min: Duration, ticks: i64) -> PartTiming {
        let timing = PartTiming::new(part_min, &[ticks as u32]);
        if timing.target >= OPUS_MAX_PACKET_TICKS {
            return timing;
        }
        PartTiming {
            target: OPUS_MAX_PACKET_TICKS,
            cut: (OPUS_MAX_PACKET_TICKS * 85 + 99) / 100,
        }
    }

    /// Audio-only Opus, every refusal before any change: a malformed packet,
    /// a negative or unrepresentable timestamp, a packet the part target
    /// cannot hold, or one that would carry the segment past its byte limit
    /// leaves the muxer as it was, and `payload` is only called (to copy a
    /// borrowed packet) once the packet is admitted. Then a timestamp more
    /// than 2 ms from the previous one plus that packet's TOC duration (a
    /// missing, repeated or backward packet) starts a discontinuous run, and
    /// a packet the open part has no room for closes that part first.
    /// Comparing step by step carries a timeline's slew instead of measuring
    /// it against the whole run: decode time is the sample count either way,
    /// so the timestamps are only there to find breaks. A fragment budget
    /// failure while sealing is the one exception: it fences the muxer, as it
    /// does for AAC.
    fn push_opus_audio_only(
        &mut self,
        pts: i64,
        packet: &[u8],
        payload: impl FnOnce() -> Bytes,
        now: SystemTime,
    ) -> Result<Update, MuxError> {
        if pts < 0 || packet.is_empty() {
            return Err(MuxError::Timestamp);
        }
        let samples = i64::from(opus_packet(packet).ok_or(MuxError::InvalidAudio)?.samples());
        let timing = self.check_opus_part_timing(samples)?;
        let rate = i128::from(crate::codec::OPUS_SAMPLE_RATE);
        let scale = i128::from(VIDEO_TIMESCALE);
        let ticks = |n: i64| -> Result<i64, MuxError> {
            i64::try_from(i128::from(n) * scale / rate).map_err(|_| MuxError::Timestamp)
        };
        // Plan.
        let discontinuous = self
            .audio_run
            .as_ref()
            .and_then(|run| run.next_input)
            .is_some_and(|expected| (i128::from(pts) - i128::from(expected)).abs() > 180);
        let next_input = pts
            .checked_add(ticks(samples)?)
            .ok_or(MuxError::Timestamp)?;
        let (sample, run_samples) = match &self.audio_run {
            Some(run) if !discontinuous => (run.next_sample, run.samples),
            _ => {
                // A new run starts where the old one ended after a
                // discontinuity (interrupt rebases there), else where a
                // rebase or this timestamp puts it.
                let at = match (discontinuous, self.rebase_to) {
                    (true, _) => self.audio_end.ok_or(MuxError::Timestamp)?,
                    (false, Some(rebase)) => rebase.end,
                    (false, None) => pts.checked_add(self.offset).ok_or(MuxError::Timestamp)?,
                };
                if at < 0 {
                    return Err(MuxError::Timestamp);
                }
                let first = i64::try_from((i128::from(at) * rate + scale - 1) / scale)
                    .map_err(|_| MuxError::Timestamp)?;
                (first, 0)
            }
        };
        let next_sample = sample.checked_add(samples).ok_or(MuxError::Timestamp)?;
        let total = run_samples
            .checked_add(samples)
            .ok_or(MuxError::Timestamp)?;
        if sample < 0 {
            return Err(MuxError::Timestamp);
        }
        let at = ticks(sample)?;
        let end = ticks(next_sample)?;
        let open = if discontinuous {
            None
        } else {
            self.part.as_ref()
        };
        let early = open.is_some_and(|p| !p.audio.is_empty() && end - p.start_dts > timing.target);
        let part_start = match open {
            Some(p) if !early => p.start_dts,
            _ => at,
        };
        if end - part_start > timing.target {
            return Err(MuxError::InvalidAudio);
        }
        let segment_bytes = if discontinuous {
            0
        } else {
            self.next_segment.as_ref().map_or(0, |s| s.bytes)
        };
        let bytes = segment_bytes
            .checked_add(packet.len())
            .ok_or(MuxError::SegmentTooLarge)?;
        if bytes > MAX_SEGMENT_BYTES {
            return Err(MuxError::SegmentTooLarge);
        }
        // Admitted: apply.
        let data = payload();
        let mut update = Update::default();
        if discontinuous {
            update.merge(self.interrupt(now));
            update.media_loss = true;
            if self.fragment_refused {
                return Err(MuxError::FragmentLimit);
            }
        }
        if self.audio_run.is_none() {
            if self.rebase_to.take().is_some() {
                self.note_recording_cut(at, None);
            }
            self.audio_run = Some(AudioRun {
                input_origin: pts,
                samples: 0,
                next_sample: sample,
                next_input: None,
            });
        }
        if early {
            // Only the part: an INDEPENDENT=YES part is exempt from the 85%
            // floor (RFC 8216bis 4.4.4.9), and closing the segment too would
            // shrink the count-limited window to single-part segments.
            self.rotate_part(at, at)?;
            update.part = true;
        }
        if self.next_segment.is_none() {
            let id = if self.entries.is_empty() {
                LEADING_GAPS
            } else {
                self.next_segment_id()
            };
            let start = match self.entries.back() {
                Some(Entry::Segment(previous)) => now.max(previous.start + previous.duration),
                _ => now,
            };
            self.next_segment = Some(OpenSegment {
                initialization: self.init.clone(),
                id,
                start_dts: at,
                start,
                wall_origin: (at, start),
                parts: Vec::new(),
                bytes: 0,
                audio_bytes: 0,
                discontinuity: std::mem::take(&mut self.discontinuity_next),
                media_end: at,
            });
        }
        if self.part.is_none() {
            self.part = Some(OpenPart::new(self.next_part_id, at));
        }
        let seg = self.next_segment.as_mut().ok_or(MuxError::Timestamp)?;
        seg.bytes = bytes;
        let seg_start = seg.start_dts;
        let part = self.part.as_mut().ok_or(MuxError::Timestamp)?;
        let part_start = part.start_dts;
        part.independent = true;
        part.audio_times.push((at, sample as u64));
        part.audio.push(Sample {
            duration: samples as u32,
            cts: 0,
            sync: true,
            data,
        });
        self.timing = Some(timing);
        self.audio_end = Some(end);
        if let Some(run) = self.audio_run.as_mut() {
            run.next_sample = next_sample;
            run.samples = total;
            run.next_input = Some(next_input);
        }
        let end_segment =
            ticks_to_duration(end - seg_start, VIDEO_TIMESCALE) >= self.cfg.segment_min;
        if end_segment || end - part_start >= timing.cut {
            self.rotate_part(end, end)?;
            update.part = true;
        }
        if end_segment {
            self.rotate_segment(end, now, true)?;
            update.segment = true;
        }
        Ok(update)
    }

    /// [`Muxer::push_audio_at`] for an Opus packet the caller has borrowed:
    /// refused before it is copied, in both modes.
    pub(crate) fn push_opus_slice_at(
        &mut self,
        pts: i64,
        packet: &[u8],
        now: SystemTime,
    ) -> Result<Update, MuxError> {
        self.push_opus_slice_at_with(pts, packet, now, Bytes::copy_from_slice)
    }

    /// [`Muxer::push_audio`] for an Opus packet the caller has borrowed:
    /// refused before it is copied, and not copied at all when it would only
    /// be dropped (no audio track, or a timestamp before the stream starts).
    pub(crate) fn push_opus_slice(&mut self, pts: i64, packet: &[u8]) -> Result<(), MuxError> {
        self.push_opus_slice_with(pts, packet, Bytes::copy_from_slice)
    }

    /// The one place a borrowed audio-only Opus packet is copied.
    pub(crate) fn push_opus_slice_at_with(
        &mut self,
        pts: i64,
        packet: &[u8],
        now: SystemTime,
        copy: impl FnOnce(&[u8]) -> Bytes,
    ) -> Result<Update, MuxError> {
        self.check_fragment_admission()?;
        if !matches!(self.audio, Some(AudioConfig::Opus(_))) {
            return Err(MuxError::InvalidAudio);
        }
        if self.video.is_some() {
            self.push_opus_slice_with(pts, packet, copy)?;
            return Ok(Update::default());
        }
        self.push_opus_audio_only(pts, packet, || copy(packet), now)
    }

    /// The one place a borrowed video-led Opus packet is copied: the same
    /// checks as [`Muxer::push_audio`], in the same order, first.
    pub(crate) fn push_opus_slice_with(
        &mut self,
        pts: i64,
        packet: &[u8],
        copy: impl FnOnce(&[u8]) -> Bytes,
    ) -> Result<(), MuxError> {
        self.check_fragment_admission()?;
        self.check_audio_admission(pts, packet.len())?;
        if self.video.is_none() {
            return Ok(());
        }
        match self.audio {
            None => return Ok(()),
            Some(AudioConfig::Opus(_)) => {}
            Some(AudioConfig::Aac(_)) => return Err(MuxError::InvalidAudio),
        }
        opus_packet(packet).ok_or(MuxError::InvalidAudio)?;
        if pts < 0 || pts.saturating_add(self.offset) < 0 {
            return Ok(());
        }
        self.push_audio(pts, copy(packet))
    }

    /// Explicit audio-only mode. Each accepted AAC-LC frame contributes exactly
    /// 1024 sample ticks, and each Opus packet its TOC duration; no rounded
    /// per-frame 90 kHz increment is accumulated. A malformed Opus packet is
    /// refused before anything changes. Opus packet durations may change
    /// mid-stream: a packet that would carry the open part past the fixed
    /// part target first closes that part, short but independent, which RFC
    /// 8216bis 4.4.4.9 exempts from the 85% floor. The segment carries on.
    /// The wall clock is supplied only for run anchoring, as on the video path.
    pub fn push_audio_at(
        &mut self,
        pts: i64,
        data: Bytes,
        now: SystemTime,
    ) -> Result<Update, MuxError> {
        self.check_fragment_admission()?;
        if self.video.is_some() {
            self.push_audio(pts, data)?;
            return Ok(Update::default());
        }
        let audio = self.audio.ok_or(MuxError::InvalidTracks)?;
        Self::validate_audio(audio)?;
        let AudioConfig::Aac(aac) = audio else {
            let packet = data.clone();
            return self.push_opus_audio_only(pts, &packet, move || data, now);
        };
        if pts < 0 || data.is_empty() {
            return Err(MuxError::Timestamp);
        }
        let rate = i64::from(aac.sample_rate);
        let frame_samples = AAC_FRAME;
        let timing = self.check_audio_part_timing(aac)?;
        let mut update = Update::default();
        if let Some(run) = &self.audio_run {
            let expected = i128::from(run.input_origin)
                + i128::from(run.samples) * i128::from(VIDEO_TIMESCALE) / i128::from(rate);
            // TS tick rounding and RTMP's millisecond timestamps are tolerated;
            // missing/repeated AAC frames start a discontinuous new run.
            if (i128::from(pts) - expected).abs() > 180 {
                update.merge(self.interrupt(now));
                update.media_loss = true;
            }
        }
        if self.audio_run.is_none() {
            let rebase = self.rebase_to.take();
            let at = rebase
                .map(|rebase| rebase.end)
                .unwrap_or(pts.checked_add(self.offset).ok_or(MuxError::Timestamp)?);
            if at < 0 {
                return Err(MuxError::Timestamp);
            }
            if rebase.is_some() {
                self.note_recording_cut(at, None);
            }
            let next_sample = i64::try_from(
                (i128::from(at) * i128::from(rate) + i128::from(VIDEO_TIMESCALE) - 1)
                    / i128::from(VIDEO_TIMESCALE),
            )
            .map_err(|_| MuxError::Timestamp)?;
            self.audio_run = Some(AudioRun {
                input_origin: pts,
                samples: 0,
                next_sample,
                next_input: None,
            });
        }
        let run = self.audio_run.as_ref().ok_or(MuxError::Timestamp)?;
        let sample = run.next_sample;
        let next_sample = sample
            .checked_add(frame_samples)
            .ok_or(MuxError::Timestamp)?;
        let samples = run
            .samples
            .checked_add(frame_samples)
            .ok_or(MuxError::Timestamp)?;
        let ticks = |n: i64| -> Result<i64, MuxError> {
            i64::try_from(i128::from(n) * i128::from(VIDEO_TIMESCALE) / i128::from(rate))
                .map_err(|_| MuxError::Timestamp)
        };
        let at = ticks(sample)?;
        let end = ticks(next_sample)?;
        if sample < 0 {
            return Err(MuxError::Timestamp);
        }
        if self.next_segment.is_none() {
            let id = if self.entries.is_empty() {
                LEADING_GAPS
            } else {
                self.next_segment_id()
            };
            let start = match self.entries.back() {
                Some(Entry::Segment(previous)) => now.max(previous.start + previous.duration),
                _ => now,
            };
            self.next_segment = Some(OpenSegment {
                initialization: self.init.clone(),
                id,
                start_dts: at,
                start,
                wall_origin: (at, start),
                parts: Vec::new(),
                bytes: 0,
                audio_bytes: 0,
                discontinuity: std::mem::take(&mut self.discontinuity_next),
                media_end: at,
            });
        }
        if self.part.is_none() {
            self.part = Some(OpenPart::new(self.next_part_id, at));
        }
        let seg = self.next_segment.as_mut().ok_or(MuxError::Timestamp)?;
        let bytes = seg
            .bytes
            .checked_add(data.len())
            .ok_or(MuxError::SegmentTooLarge)?;
        if bytes > MAX_SEGMENT_BYTES {
            return Err(MuxError::SegmentTooLarge);
        }
        let part = self.part.as_mut().ok_or(MuxError::Timestamp)?;
        if end - part.start_dts > timing.target {
            return Err(MuxError::InvalidAudio);
        }
        seg.bytes = bytes;
        part.independent = true;
        part.audio_times.push((at, sample as u64));
        part.audio.push(Sample {
            duration: frame_samples as u32,
            cts: 0,
            sync: true,
            data,
        });
        self.timing = Some(timing);
        self.audio_end = Some(end);
        let run = self.audio_run.as_mut().ok_or(MuxError::Timestamp)?;
        run.next_sample = next_sample;
        run.samples = samples;
        let end_segment =
            ticks_to_duration(end - seg.start_dts, VIDEO_TIMESCALE) >= self.cfg.segment_min;
        if end_segment || end - part.start_dts >= timing.cut {
            self.rotate_part(end, end)?;
            update.part = true;
        }
        if end_segment {
            self.rotate_segment(end, now, true)?;
            update.segment = true;
        }
        Ok(update)
    }

    /// Checks video-led AAC before a borrowed payload is copied by ingest.
    /// Pending video and payload backing capacity remain separately scoped.
    pub(crate) fn check_audio_admission(&self, pts: i64, bytes: usize) -> Result<(), MuxError> {
        self.check_fragment_admission()?;
        let Some(audio) = self.audio else {
            return Ok(());
        };
        if self.video.is_none() || pts < 0 || pts.saturating_add(self.offset) < 0 {
            return Ok(());
        }
        if audio.sample_rate() == 0 {
            return Err(MuxError::InvalidAudio);
        }
        let staged = self.pending_audio.as_ref().filter(|pending| {
            self.part.is_some()
                && i128::from(pending.dts) * i128::from(VIDEO_TIMESCALE)
                    / i128::from(audio.sample_rate())
                    >= i128::from(self.audio_floor)
        });
        let samples = self
            .part
            .as_ref()
            .map_or(0, |part| part.audio.len())
            .checked_add(usize::from(staged.is_some()))
            .and_then(|n| n.checked_add(1))
            .ok_or(MuxError::SegmentTooLarge)?;
        if samples > MAX_OPEN_AUDIO_SAMPLES {
            return Err(MuxError::SegmentTooLarge);
        }
        let total = self
            .next_segment
            .as_ref()
            .map_or(Some(0), |segment| {
                segment.bytes.checked_add(segment.audio_bytes)
            })
            .and_then(|n| n.checked_add(staged.map_or(0, |pending| pending.data.len())))
            .and_then(|n| n.checked_add(bytes))
            .ok_or(MuxError::SegmentTooLarge)?;
        if total > MAX_SEGMENT_BYTES {
            return Err(MuxError::SegmentTooLarge);
        }
        Ok(())
    }

    /// Feeds one audio frame: an AAC frame, or an Opus packet for an Opus
    /// track, which is refused if malformed. `pts` is 90 kHz on the same
    /// timeline as video. Each frame lasts until the next one's timestamp,
    /// unless that leaves a gap of more than three of its own durations (the
    /// audio stopped): then it keeps its own duration, 1024 samples for AAC
    /// or the packet's TOC duration for Opus.
    /// Refuses the new frame before mutation when payload or live AAC sample
    /// bounds are exhausted. This pre-release API now returns the refusal;
    /// callers must propagate it and mark any accepted recording incomplete.
    /// Use `push_audio_at` for an entry point that also supports audio-only.
    pub fn push_audio(&mut self, pts: i64, data: Bytes) -> Result<(), MuxError> {
        self.check_audio_admission(pts, data.len())?;
        self.push_admitted_audio(pts, data)
    }

    pub(crate) fn copy_sample(&mut self, payload: &[u8]) -> Bytes {
        self.buffers.copy(payload)
    }

    pub(crate) fn push_audio_slice(&mut self, pts: i64, payload: &[u8]) -> Result<(), MuxError> {
        self.check_audio_admission(pts, payload.len())?;
        let data = self.copy_sample(payload);
        self.push_admitted_audio(pts, data)
    }

    fn push_admitted_audio(&mut self, pts: i64, data: Bytes) -> Result<(), MuxError> {
        // This compatibility path needs video to supply cuts and wall time.
        // Audio-only callers must use the checked, updating `push_audio_at`.
        if self.video.is_none() {
            return Ok(());
        }
        let Some(audio) = self.audio else {
            return Ok(());
        };
        let samples = match audio {
            AudioConfig::Opus(_) => {
                i64::from(opus_packet(&data).ok_or(MuxError::InvalidAudio)?.samples())
            }
            AudioConfig::Aac(_) => AAC_FRAME,
        };
        if pts < 0 {
            return Ok(());
        }
        let rate = audio.sample_rate();
        let pts = pts.saturating_add(self.offset);
        if pts < 0 {
            return Ok(());
        }
        self.stage_admitted_audio(pts, rate, samples, data);
        Ok(())
    }

    fn stage_admitted_audio(&mut self, pts: i64, rate: u32, samples: i64, data: Bytes) {
        let mut next = Pending {
            dts: pts.saturating_mul(i64::from(rate)) / i64::from(VIDEO_TIMESCALE),
            cts: 0,
            sync: true,
            data,
            samples,
        };
        let Some(cur) = self.pending_audio.take() else {
            self.pending_audio = Some(next);
            self.late_audio_caught_up();
            return;
        };
        if next.dts < cur.dts {
            next.dts = cur.dts;
        }
        // Timestamp jitter is kept; a gap (the audio stopped) is not.
        let mut duration = next.dts - cur.dts;
        if duration > 3 * cur.samples {
            duration = cur.samples;
        }
        self.pending_audio = Some(next);
        self.take_audio(cur, duration);
        self.late_audio_caught_up();
    }

    /// The video-led audio frame `cur`, lasting `duration` samples, into
    /// the open part, unless it is late audio with no part to join, from
    /// before the floor, or before the first part.
    fn take_audio(&mut self, cur: Pending, duration: i64) {
        let at = self
            .audio_ticks(cur.dts)
            .expect("nonnegative audio input converted within the 90 kHz input range");
        if self.drop_late(at) || at < self.audio_floor {
            return;
        }
        let end = self
            .audio_ticks_up(duration)
            .map_or(at, |ticks| at.saturating_add(ticks));
        // Audio waits for video to open the first part.
        let Some(part) = self.part.as_mut() else {
            return;
        };
        let segment = self
            .next_segment
            .as_mut()
            .expect("open video part has a segment");
        segment.audio_bytes = segment
            .audio_bytes
            .checked_add(cur.data.len())
            .expect("AAC byte projection checked before mutation");
        part.audio_times.push((at, cur.dts as u64));
        part.audio.push(Sample {
            duration: duration as u32,
            cts: 0,
            sync: true,
            data: cur.data,
        });
        self.took_audio(at, end);
    }

    /// Closes the late-audio window once the frame now held is stamped at
    /// or after the keyframe: the frame before it has been placed or
    /// dropped, and no later one can be late.
    fn late_audio_caught_up(&mut self) {
        let (Some(late), Some(held)) = (self.late_audio, self.pending_audio.as_ref()) else {
            return;
        };
        if self
            .audio_ticks(held.dts)
            .is_some_and(|at| at >= late.keyframe)
        {
            self.close_late_audio(true);
        }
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

    /// The published edge: every `EXTINF` the window has listed, plus the
    /// open parts' spans.
    fn edge(&self) -> Duration {
        self.open_parts()
            .iter()
            .fold(self.published, |sum, part| sum.saturating_add(part.span))
    }

    fn part_window(&self) -> Duration {
        Duration::from_secs(self.target_duration().saturating_mul(3))
    }

    /// The index of the first entry whose parts the media playlist lists.
    /// RFC 8216bis 6.2.2 uses media duration, not a count of parents, for
    /// recent part tags: whole parent part sets are kept while their end
    /// lies within three target durations of the published edge
    /// (inclusive), counting published open-part spans, decode-time gaps
    /// included. The playlist and part retention both use this.
    /// Never before an entry whose tags an earlier render left out.
    pub(crate) fn part_tags_from(&self) -> usize {
        use std::sync::atomic::Ordering;
        let window = self.part_window();
        let mut age = self
            .open_parts()
            .iter()
            .fold(Duration::ZERO, |sum, part| sum.saturating_add(part.span));
        let mut from = self.entries.len();
        for (i, entry) in self.entries.iter().enumerate().rev() {
            if age > window {
                break;
            }
            from = i;
            age = age.saturating_add(entry.duration());
        }
        let msn = (self.media_sequence + from as u64).max(
            self.part_tags_floor
                .fetch_max(self.media_sequence + from as u64, Ordering::Relaxed),
        );
        usize::try_from(msn - self.media_sequence)
            .map_or(self.entries.len(), |from| from.min(self.entries.len()))
    }

    /// RFC 8216bis 6.2.2 (drafts 19 and 22): "Clients MUST be able to
    /// download the Partial Segment for at least three Target Durations
    /// after the EXT-X-PART tag is removed from the Playlist", and, for a
    /// playlist without `EXT-X-ENDLIST` (sapflow never writes one), "clients
    /// MUST be able to download the segment until the time at which it first
    /// appeared in the Playlist plus the segment's Availability Duration",
    /// "the duration of the segment plus the duration of the longest-duration
    /// Playlist distributed by the server containing that segment".
    ///
    /// Time is the published edge. Stamps each segment whose part tags the
    /// playlist has stopped listing; frees, in id order, the parts of
    /// segments out of the window once the edge is three target durations
    /// past that stamp; drops each segment out of the window once the edge
    /// is past its appearance plus its Availability Duration. Past
    /// [`MAX_RETAINED_BYTES`], [`MAX_RETAINED_PARTS`] or
    /// [`MAX_RETAINED_SEGMENTS`], the oldest go early.
    fn retain_parts(&mut self) {
        let edge = self.edge();
        let listed_from = self.media_sequence + self.part_tags_from() as u64;
        for t in &mut self.tagged {
            if t.msn >= listed_from {
                break;
            }
            t.left.get_or_insert(edge);
        }
        self.keep_in_pool();
        // A stamp is taken as a part is sealed, and one call can seal
        // another after it (an interrupt's short final part of audio)
        // before any client sees the playlist: hold a part target more.
        let window = self.part_window().saturating_add(self.part_target());
        for i in 0..self.tagged.len() {
            let t = &self.tagged[i];
            if t.msn >= self.media_sequence {
                break;
            }
            if t.parts_freed {
                continue;
            }
            if t.left.is_none_or(|left| edge < left.saturating_add(window)) {
                break;
            }
            let (end_part, parts) = (t.end_part, t.parts);
            self.free_parts_before(end_part);
            self.tagged[i].parts_freed = true;
            self.retained.1 -= parts;
        }
        for t in &mut self.tagged {
            if t.msn >= self.media_sequence {
                break;
            }
            let available_until = t
                .appeared
                .saturating_add(t.duration)
                .saturating_add(t.longest);
            if t.segment.is_some() && edge >= available_until {
                t.segment = None;
                self.retained.2 -= 1;
            }
        }
        // Over a count cap, the oldest of that kind go early: parts in id
        // order, leaving their segment, or segments, leaving later parts.
        while self.retained.1 > MAX_RETAINED_PARTS {
            let Some(i) = self
                .tagged
                .iter()
                .position(|t| t.msn < self.media_sequence && !t.parts_freed)
            else {
                break;
            };
            let (end_part, parts) = (self.tagged[i].end_part, self.tagged[i].parts);
            self.free_parts_before(end_part);
            self.tagged[i].parts_freed = true;
            self.retained.1 -= parts;
            self.parts_released_early += parts as u64;
        }
        while self.retained.2 > MAX_RETAINED_SEGMENTS {
            let media_sequence = self.media_sequence;
            let Some(t) = self
                .tagged
                .iter_mut()
                .find(|t| t.msn < media_sequence && t.segment.is_some())
            else {
                break;
            };
            t.segment = None;
            self.retained.2 -= 1;
            self.segments_released_early += 1;
        }
        while self
            .tagged
            .front()
            .is_some_and(|t| t.msn < self.media_sequence && t.parts_freed && t.segment.is_none())
        {
            if let Some(t) = self.tagged.pop_front() {
                self.retained.0 -= t.bytes;
            }
        }
        // Over the byte cap, whole segments and their parts go: they share
        // their bytes, so freeing only one would free nothing.
        while self.retained.0 > MAX_RETAINED_BYTES && self.release_oldest() {}
    }

    /// Moves what has just left the window from the live budget to the
    /// retention pool: each new kept segment's parts, and each init that
    /// only kept media still uses. If the pool is full, this stream's own
    /// oldest kept media goes early to make room, and what still does not
    /// fit goes too, so nothing kept stays on the live budget.
    fn keep_in_pool(&mut self) {
        self.inits
            .retain(|(init, charge)| init.strong_count() > 0 && charge.strong_count() > 0);
        let Some(pool) = self.retention_pool.clone() else {
            return;
        };
        let mut i = 0;
        while i < self.tagged.len() && self.tagged[i].msn < self.media_sequence {
            if self.tagged[i].pooled || self.tagged[i].parts_freed {
                self.tagged[i].pooled = true;
                i += 1;
                continue;
            }
            let (end, count) = (self.tagged[i].end_part, self.tagged[i].parts as u64);
            let first = self.parts.front().map_or(end, |h| h.part.id);
            let lo = end.saturating_sub(count).saturating_sub(first) as usize;
            let hi = (end.saturating_sub(first) as usize).min(self.parts.len());
            let fits = self
                .parts
                .range(lo.min(hi)..hi)
                .all(|h| h.charge.as_ref().is_none_or(|c| c.keep_in(&pool)));
            if fits {
                self.tagged[i].pooled = true;
                i += 1;
            } else if !self.release_oldest() {
                break;
            } else {
                // The oldest went; this record is now one nearer the front.
                i = i.saturating_sub(1);
            }
        }
        let used: std::collections::BTreeSet<u64> = self
            .entries
            .iter()
            .filter_map(|e| match e {
                Entry::Segment(s) => Some(s.initialization.id),
                Entry::Gap { .. } => None,
            })
            .chain(self.next_segment.as_ref().map(|s| s.initialization.id))
            .chain(std::iter::once(self.init.id))
            .collect();
        let mut k = 0;
        while k < self.inits.len() {
            let (Some(id), Some(charge)) = (
                self.inits[k].0.upgrade().map(|init| init.id),
                self.inits[k].1.upgrade(),
            ) else {
                self.inits.swap_remove(k);
                continue;
            };
            if used.contains(&id) || charge.keep_in(&pool) {
                k += 1;
                continue;
            }
            drop(charge);
            // Only kept media holds this init, and the pool is full: that
            // media goes early, oldest first, and the init with it.
            while self.tagged.iter().any(|t| {
                t.msn < self.media_sequence
                    && t.epoch == id
                    && (t.segment.is_some() || !t.parts_freed)
            }) && self.release_oldest()
            {}
            if self.inits[k].0.strong_count() == 0 {
                self.inits.swap_remove(k);
            } else {
                k += 1;
            }
        }
    }

    /// The retention pool, for checks that it empties.
    #[cfg(any(test, feature = "testing"))]
    #[doc(hidden)]
    pub fn retention_pool(&self) -> Option<&Arc<FragmentQuota>> {
        self.retention_pool.as_ref()
    }

    /// Frees every part with an id below `end`. Parts left by a segment
    /// that never entered the window go with the next one.
    fn free_parts_before(&mut self, end: u64) {
        while self.parts.front().is_some_and(|h| h.part.id < end) {
            self.parts.pop_front();
        }
    }

    /// Frees the oldest segment kept past the window, and its parts, before
    /// their time, and counts what went early. Returns whether there was one.
    fn release_oldest(&mut self) -> bool {
        if self
            .tagged
            .front()
            .is_none_or(|t| t.msn >= self.media_sequence)
        {
            return false;
        }
        let Some(t) = self.tagged.pop_front() else {
            return false;
        };
        if !t.parts_freed {
            self.parts_released_early += t.parts as u64;
            self.retained.1 -= t.parts;
            self.free_parts_before(t.end_part);
        }
        if t.segment.is_some() {
            self.segments_released_early += 1;
            self.retained.2 -= 1;
        }
        self.retained.0 -= t.bytes;
        true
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

    // ---- the window, for playlists and HTTP ----

    /// The playlist window, oldest first: gaps and segments.
    pub fn entries(&self) -> &VecDeque<Entry> {
        &self.entries
    }

    /// `EXT-X-MEDIA-SEQUENCE`: the sequence number of the oldest entry.
    pub fn media_sequence(&self) -> u64 {
        self.media_sequence
    }

    /// `EXT-X-TARGETDURATION` in seconds; 1 until the first segment fixes it.
    pub fn target_duration(&self) -> u64 {
        self.target.map_or(1, TargetDuration::secs)
    }

    /// `EXT-X-DISCONTINUITY-SEQUENCE`.
    pub fn discontinuity_sequence(&self) -> u64 {
        self.discontinuity_sequence
    }

    /// Whether the segment being written follows a break.
    pub fn open_discontinuity(&self) -> bool {
        self.next_segment.as_ref().is_some_and(|s| s.discontinuity)
    }

    /// The published media time: every `EXTINF` the window has listed, once
    /// each, plus the open parts' spans. It runs on with the media, through
    /// reconnects and codec epochs, and can step back a little when a run
    /// ends with its media after a clamped part. A clock for budgets kept
    /// in media time.
    pub fn published_media(&self) -> Duration {
        self.edge()
    }

    /// `PART-TARGET`: zero until the first segment is complete, then fixed.
    pub fn part_target(&self) -> Duration {
        self.timing
            .map_or(Duration::ZERO, PartTiming::target_duration)
    }

    /// Parts of the segment still being written.
    pub fn open_parts(&self) -> &[Arc<Part>] {
        self.next_segment.as_ref().map_or(&[], |s| &s.parts)
    }

    /// The id of the part now being written, which `EXT-X-PRELOAD-HINT` names.
    pub fn next_part_id(&self) -> u64 {
        self.next_part_id
    }

    fn next_segment_id(&self) -> u64 {
        self.media_sequence + self.entries.len() as u64
    }

    /// The bytes the live window's segments and the open segment hold now.
    pub fn held_window_bytes(&self) -> usize {
        let listed: usize = self
            .entries
            .iter()
            .map(|e| match e {
                Entry::Segment(s) => s.data.len(),
                Entry::Gap { .. } => 0,
            })
            .sum();
        listed.saturating_add(self.next_segment.as_ref().map_or(0, |s| s.bytes))
    }

    /// What the live window is expected to hold once it is full, in bytes,
    /// for admission: the average completed segment's size times the
    /// segments the window keeps at their average length (`segment_count`,
    /// fewer under `window`, never under [`LEADING_GAPS`] entries, more
    /// while three target durations need them), plus one open segment, and
    /// at least what it holds now. `None` until a segment completes (no
    /// part is sealed before then either). An estimate: a publisher whose
    /// bitrate or keyframe interval rises later holds more.
    pub fn projected_window_bytes(&self) -> Option<usize> {
        let (mut count, mut bytes, mut span) = (0usize, 0usize, Duration::ZERO);
        for e in &self.entries {
            if let Entry::Segment(s) = e {
                count += 1;
                bytes = bytes.saturating_add(s.data.len());
                span = span.saturating_add(s.duration);
            }
        }
        if count == 0 {
            return None;
        }
        let average = span.as_nanos() / count as u128;
        // The fewest segments whose all-but-oldest still last `keep`, as the
        // removal loops stop: one more than whole averages in it.
        let lasting = |keep: Duration| (keep.as_nanos() / average.max(1)) as usize + 1;
        let floor = Duration::from_secs(3 * self.target_duration());
        let mut kept = self.cfg.segment_count;
        if let Some(window) = self.cfg.window {
            kept = kept.min(lasting(window.max(floor)).max(LEADING_GAPS as usize));
        }
        kept = kept
            .max(lasting(floor))
            .min(MAX_WINDOW_ENTRIES.max(self.cfg.segment_count));
        let projected = (bytes / count).saturating_mul(kept + 1);
        Some(projected.max(self.held_window_bytes()))
    }

    /// Removes the oldest window entry. A segment moves to the retention
    /// pool if there is one, or goes with its parts.
    fn remove_oldest_entry(&mut self) {
        let removed = self.entries.pop_front();
        self.media_sequence += 1;
        if let Some(Entry::Segment(old)) = removed {
            if old.discontinuity {
                self.discontinuity_sequence += 1;
            }
            if let Some(i) = self.tagged.iter().position(|t| t.msn == old.id) {
                if self.retention_pool.is_some() {
                    // It and its parts stay until RFC 8216bis 6.2.2 lets
                    // them go (`retain_parts`). Their charges move to
                    // the pool now, as main freed them now, so the live
                    // budget never holds more than main's at any point.
                    let t = &mut self.tagged[i];
                    self.retained.0 += t.bytes;
                    self.retained.1 += t.parts;
                    self.retained.2 += 1;
                    t.segment = Some(old);
                    self.keep_in_pool();
                } else {
                    // No retention: it goes with the window, as in rc.1.
                    drop(old);
                    let end = self.tagged[i].end_part;
                    self.tagged.remove(i);
                    self.free_parts_before(end);
                }
            }
        }
    }

    /// True once the first segment exists: the stream is servable.
    ///
    /// Leading gaps only precede the first segment, so the newest entry is a
    /// segment from then on. Counting entries instead would never succeed
    /// with a seven-entry window, which evicts a gap to admit that segment.
    pub fn has_content(&self) -> bool {
        matches!(self.entries.back(), Some(Entry::Segment(_)))
    }

    /// Whether a media playlist request can be answered now
    /// (`_HLS_msn`, `_HLS_part` blocking reload).
    pub fn readiness(&self, msn: Option<u64>, part: Option<u64>) -> Readiness {
        let Some(msn) = msn else {
            if part.is_some() {
                return Readiness::BadRequest;
            }
            return if self.has_content() {
                Readiness::Ready
            } else {
                Readiness::Wait
            };
        };
        if msn > self.next_segment_id() + 1 {
            return Readiness::BadRequest;
        }
        if self.has_content() && msn < self.media_sequence {
            // RFC 8216bis 6.2.5.2: an evicted request still receives the
            // entire current playlist, allowing the client to catch up.
            return Readiness::Ready;
        }
        let available = match part {
            // Without _HLS_part, the requested parent must be complete.
            // Its first published part alone does not satisfy the request.
            None => msn < self.next_segment_id(),
            Some(part) => self.has_part(msn, part),
        };
        if self.has_content() && available {
            Readiness::Ready
        } else {
            Readiness::Wait
        }
    }

    fn has_part(&self, mut msn: u64, mut part: u64) -> bool {
        loop {
            let next = self.next_segment_id();
            if msn == next {
                return part < self.open_parts().len() as u64;
            }
            if msn > next {
                return false;
            }
            let Some(idx) = msn.checked_sub(self.media_sequence) else {
                return false;
            };
            match self.entries.get(idx as usize) {
                Some(Entry::Segment(seg)) => {
                    // A part index past the end means part 0 of the next one.
                    if part >= seg.parts.len() as u64 {
                        msn += 1;
                        part = 0;
                        continue;
                    }
                    return true;
                }
                Some(Entry::Gap { .. }) => return true,
                None => return false,
            }
        }
    }

    /// The real segment with media sequence number `id`, in the window or
    /// still kept for its Availability Duration after leaving it (RFC 8216bis
    /// 6.2.2); `None` for a gap or any other number.
    pub fn segment(&self, id: u64) -> Option<Arc<Segment>> {
        let Some(idx) = id.checked_sub(self.media_sequence) else {
            return self
                .tagged
                .iter()
                .find(|t| t.msn == id)
                .and_then(|t| t.segment.clone());
        };
        match self.entries.get(idx as usize)? {
            Entry::Segment(s) => Some(s.clone()),
            Entry::Gap { .. } => None,
        }
    }

    /// Whether a player fetching the segment with media sequence number `id`
    /// is well behind the live edge. Also true of a number with no segment.
    pub fn well_behind(&self, id: u64) -> bool {
        let far = Duration::from_secs(self.target_duration()) * WELL_BEHIND_TARGETS;
        // Only the newest few are looked at, however long the window is.
        let newest = self.tagged.iter().rev();
        let mut near = newest.take_while(|t| self.published.saturating_sub(t.appeared) <= far);
        !near.any(|t| t.msn == id)
    }

    fn held_part(&self, id: u64) -> Option<&Held> {
        let first = self.parts.front()?.part.id;
        self.parts
            .get(usize::try_from(id.checked_sub(first)?).ok()?)
            .filter(|h| h.part.id == id)
    }

    /// Tracks with actual media in this part. The init can declare more
    /// tracks than a particular fragment contains during an interruption.
    pub fn part_tracks(&self, id: u64) -> Option<TrackSet> {
        self.held_part(id).map(|h| h.tracks)
    }

    /// Looks up part `id`, parts of the segment still being written included.
    pub fn part(&self, id: u64) -> PartLookup {
        if id == self.next_part_id {
            return PartLookup::Next;
        }
        self.held_part(id)
            .map_or(PartLookup::Missing, |h| PartLookup::Found(h.part.clone()))
    }

    pub(crate) fn observe_concert_picture(&mut self, dts: i64, bytes: usize) {
        if !self.concert_audio || self.video.is_some() || self.init.id != 0 {
            return;
        }
        let (start, total, peak) = self.concert_pictures.get_or_insert((dts, 0, 0));
        let elapsed = dts.saturating_sub(*start);
        if !(0..45_000).contains(&elapsed) {
            if (45_000..=90_000).contains(&elapsed) {
                *peak = (*peak).max(total.saturating_mul(8 * 90_000) / elapsed as u64);
            }
            *start = dts;
            *total = 0;
        }
        *total = total.saturating_add(bytes as u64);
    }

    /// The first master can reach a player before the picture returns.
    /// Include the measured incoming video rate until actual mixed media
    /// replaces this provisional estimate. Never alter segment metrics.
    pub(crate) fn variant_bandwidth(&self) -> (u64, u64) {
        let (peak, average) = self.bandwidth();
        let video = self.concert_pictures.map_or(0, |(_, _, peak)| peak);
        (peak.saturating_add(video), average.saturating_add(video))
    }

    /// Peak and average bits per second over the real segments in the window.
    pub fn bandwidth(&self) -> (u64, u64) {
        let (mut peak, mut bytes, mut secs) = (0u64, 0u64, 0f64);
        for e in &self.entries {
            if let Entry::Segment(s) = e {
                let d = s.duration.as_secs_f64();
                if d > 0.0 {
                    let bps = (s.data.len() as f64 * 8.0 / d) as u64;
                    peak = peak.max(bps);
                }
                bytes += s.data.len() as u64;
                secs += d;
            }
        }
        let avg = if secs > 0.0 {
            (bytes as f64 * 8.0 / secs) as u64
        } else {
            0
        };
        (peak.max(1), avg.max(1))
    }

    /// Breaks in the media since the stream started.
    pub fn breaks(&self) -> u64 {
        self.breaks
    }

    /// Over the newest `n` segments: the average bitrate (bits per second)
    /// and the median segment length, which is the encoder's keyframe
    /// interval when that is at least the segment target. `None` before the
    /// first segment.
    pub fn recent(&self, n: usize) -> Option<(u64, Duration)> {
        let segs: Vec<&Segment> = self
            .entries
            .iter()
            .rev()
            .filter_map(|e| match e {
                Entry::Segment(s) if !s.duration.is_zero() => Some(s.as_ref()),
                _ => None,
            })
            .take(n.max(1))
            .collect();
        if segs.is_empty() {
            return None;
        }
        let bytes: u64 = segs.iter().map(|s| s.data.len() as u64).sum();
        let secs: f64 = segs.iter().map(|s| s.duration.as_secs_f64()).sum();
        let mut lens: Vec<Duration> = segs.iter().map(|s| s.duration).collect();
        lens.sort();
        Some(((bytes as f64 * 8.0 / secs) as u64, lens[lens.len() / 2]))
    }
}

#[cfg(test)]
#[path = "fragment_quota_tests.rs"]
mod fragment_quota_tests;

#[cfg(test)]
pub(crate) mod tests {
    #[test]
    fn mixed_input_reuses_only_released_backing() {
        let mut pool = PayloadBuffers::default();
        let bytes = [1; PayloadBuffers::SIZE / 4];
        let first = pool.copy(&bytes);
        let ptr = first.as_ptr();
        for _ in 0..3 {
            drop(pool.copy(&bytes));
        }
        let second = pool.copy(&bytes);
        assert_ne!(second.as_ptr(), ptr);
        drop(first);
        for _ in 0..3 {
            drop(pool.copy(&bytes));
        }
        assert_eq!(pool.copy(&[2]).as_ptr(), ptr);
        assert_eq!(&second[..], &bytes);
        let huge = pool.copy(&[3; PayloadBuffers::SIZE / 4 + 1]);
        assert!(huge.is_unique());
    }

    use super::*;

    #[test]
    fn negative_keyframe_after_a_provisional_lead_is_not_rebased_as_unsigned() {
        let now = SystemTime::UNIX_EPOCH;
        let mut m = Muxer::new(MuxerConfig::default(), video(), Some(aac()));
        let data = Bytes::from_static(b"idr");
        m.push_video(0, 0, true, data.clone(), now).expect("IDR");
        m.prepend_startup_audio(
            1920,
            &mut VecDeque::from([(0, Bytes::from_static(b"aac"))]),
            now,
        )
        .expect("lead");
        m.push_video(90_000, 90_000, false, data.clone(), now)
            .expect("picture");
        m.push_video(-1, -1, true, data.clone(), now)
            .expect("clock break");
        assert!(m.pending_video.is_none());
        assert_eq!(m.offset, 0);
        m.push_video(0, 0, true, data, now).expect("new keyframe");
        assert_eq!(m.pending_video.expect("new pending frame").dts, 0);
    }

    #[test]
    fn refused_first_idr_rolls_back_every_unpublished_lead_part() {
        let now = SystemTime::UNIX_EPOCH;
        let quota = Arc::new(FragmentQuota::new(32 * 1024));
        let mut m = Muxer::with_fragment_quota(
            MuxerConfig::default(),
            Some(video()),
            Some(aac()),
            quota.clone(),
        )
        .expect("init");
        let init_charge = quota.used();
        m.push_video(0, 0, true, Bytes::from(vec![0; 40 * 1024]), now)
            .expect("IDR");
        let mut lead = (0..40)
            .map(|i| (i * 1920, Bytes::from_static(b"aac")))
            .collect();
        m.prepend_after_loss(40 * 1920, &mut lead, now)
            .expect("lead");
        assert!(lead.is_empty());
        for i in 1..30 {
            m.push_video(i * 3000, i * 3000, false, Bytes::from_static(b"p"), now)
                .expect("30 fps");
        }
        assert!(matches!(
            m.push_video(90_000, 90_000, true, Bytes::from_static(b"idr"), now),
            Err(MuxError::FragmentLimit)
        ));
        assert_eq!(m.next_part_id(), 0);
        assert_eq!(m.audio_units(), (0, 0));
        assert!(!m.interrupt(now).segment);
        assert!(!m.has_content() && m.open_parts().is_empty());
        assert_eq!(quota.used(), init_charge);
    }

    #[test]
    fn invalid_second_lead_boundary_leaves_learning_and_parts_untouched() {
        let mut m = Muxer::new(MuxerConfig::default(), video(), Some(aac()));
        let now = SystemTime::UNIX_EPOCH;
        m.open_video_part(0, now);
        for i in 0..15 {
            m.push_audio(i * 1920, Bytes::from_static(b"aac"))
                .expect("AAC");
        }
        m.learning.push(Frame {
            dts: 64_000,
            next_dts: 67_000,
            cts: 0,
            sync: true,
            data: Bytes::from_static(b"idr"),
        });
        let before = m.internal_state();
        assert!(matches!(
            m.choose_part_timing(),
            Err(MuxError::InvalidAudio)
        ));
        assert_eq!(before, m.internal_state());
    }

    #[test]
    fn refused_rtmp_lead_cannot_partially_move_audio_or_video() {
        let now = SystemTime::UNIX_EPOCH;
        let mut m = Muxer::new(MuxerConfig::default(), video(), Some(aac()));
        m.push_video(0, 0, true, Bytes::from_static(&[1]), now)
            .expect("IDR");
        m.prepare_startup_audio(now);
        let mut lead = VecDeque::from([
            (0, Bytes::from_static(&[1])),
            (21 * 90, Bytes::from_static(&[2])),
        ]);
        let original = lead.clone();
        // The original per-frame loop admitted one packet before failing.
        // Reserve a byte for the pending IDR as well as both AAC packets.
        for spare in [1, 2] {
            m.next_segment.as_mut().expect("segment").bytes = MAX_SEGMENT_BYTES - spare;
            let before = m.internal_state();
            assert!(matches!(
                m.prepend_startup_audio(33 * 90, &mut lead, now),
                Err(MuxError::SegmentTooLarge)
            ));
            assert_eq!(before, m.internal_state());
            assert_eq!(lead, original);
        }
        m.next_segment.as_mut().expect("segment").bytes = MAX_SEGMENT_BYTES - 3;
        m.prepend_startup_audio(33 * 90, &mut lead, now)
            .expect("exact capacity");
        assert!(lead.is_empty());
        assert_eq!(m.audio_units(), (0, 2));
        assert_eq!(m.pending_video.as_ref().expect("IDR").dts, 33 * 90);
    }

    #[test]
    fn checked_aac_accounting_overflow_refuses_without_retaining_input() {
        let mut m = Muxer::new(MuxerConfig::default(), video(), Some(aac()));
        m.push_video(0, 0, true, Bytes::from_static(&[1]), SystemTime::UNIX_EPOCH)
            .expect("IDR");
        m.push_video(
            3000,
            3000,
            false,
            Bytes::from_static(&[1]),
            SystemTime::UNIX_EPOCH,
        )
        .expect("successor");
        m.next_segment.as_mut().expect("segment").audio_bytes = usize::MAX;
        assert!(matches!(
            m.push_audio(0, Bytes::from_static(&[1])),
            Err(MuxError::SegmentTooLarge)
        ));
        assert!(m.pending_audio.is_none());
        assert!(m.part.as_ref().expect("part").audio.is_empty());
        assert!(matches!(
            m.push_video(
                6000,
                6000,
                false,
                Bytes::from_static(&[1]),
                SystemTime::UNIX_EPOCH
            ),
            Err(MuxError::SegmentTooLarge)
        ));
        assert_eq!(
            m.pending_video
                .as_ref()
                .expect("accepted pending video")
                .dts,
            3000
        );
    }

    #[test]
    fn live_aac_sample_credit_returns_after_real_video_part_rotation() {
        let mut m = Muxer::new(MuxerConfig::default(), video(), Some(aac()));
        m.push_video(0, 0, true, Bytes::from_static(&[1]), SystemTime::UNIX_EPOCH)
            .expect("IDR");
        m.push_video(
            3000,
            3000,
            false,
            Bytes::from_static(&[1]),
            SystemTime::UNIX_EPOCH,
        )
        .expect("successor");
        for _ in 0..MAX_OPEN_AUDIO_SAMPLES {
            m.push_audio(0, Bytes::from_static(&[1]))
                .expect("within sample limit");
        }
        assert!(matches!(
            m.push_audio(0, Bytes::from_static(&[1])),
            Err(MuxError::SegmentTooLarge)
        ));
        for frame in 2..=30 {
            m.push_video(
                frame * 3000,
                frame * 3000,
                frame == 30,
                Bytes::from_static(&[1]),
                SystemTime::UNIX_EPOCH,
            )
            .expect("real duration and part cuts");
        }
        assert!(m.timing.is_some());
        assert!(m.part.as_ref().expect("next part").audio.is_empty());
        m.push_audio(90_000, Bytes::from_static(&[1]))
            .expect("released sample credit");
        assert!(m.part.as_ref().expect("next part").audio.len() <= 1);
    }

    pub fn video() -> H264Config {
        H264Config::new(
            &[
                0x67, 0x4d, 0x40, 0x0d, 0xec, 0xa0, 0xa0, 0xcf, 0xcf, 0x80, 0x88, 0x00, 0x00, 0x03,
                0x00, 0x08, 0x00, 0x00, 0x03, 0x01, 0xe0, 0x78, 0xa1, 0x4c, 0xb0,
            ],
            &[0x68, 0xef, 0xbc, 0x80],
        )
        .expect("valid sps")
    }

    pub fn aac() -> AacConfig {
        AacConfig {
            object_type: 2,
            sample_rate_index: 3,
            sample_rate: 48000,
            channels: 2,
        }
    }

    /// Feeds `secs` of 30 fps video with a keyframe every `gop` frames, plus
    /// 48 kHz audio, interleaved in timestamp order.
    pub fn feed(m: &mut Muxer, frames: std::ops::Range<i64>, gop: i64) -> Vec<Update> {
        let mut out = Vec::new();
        let mut next_audio = frames.start * 3000;
        for i in frames {
            let dts = i * 3000;
            while next_audio <= dts {
                m.push_audio(next_audio, Bytes::from_static(b"aac"))
                    .expect("bounded test AAC");
                next_audio += 1920; // 1024 samples at 48 kHz in 90 kHz ticks
            }
            let up = m
                .push_video(
                    dts,
                    dts,
                    i % gop == 0,
                    Bytes::from(vec![0u8; 100]),
                    SystemTime::UNIX_EPOCH,
                )
                .expect("push");
            out.push(up);
        }
        out
    }

    /// Arrival remains monotonic, but its latency ramps between 0 and 145ms.
    /// Video timestamps stay perfectly regular. Segment arrival dates must not
    /// inherit that network latency jitter as overlapping PROGRAM-DATE-TIME.
    fn feed_jittered_arrival(m: &mut Muxer, input_start: i64, wall: SystemTime, frames: i64) {
        for i in 0..frames {
            let latency_ms = if (i / 30) % 2 == 0 {
                (i % 30) * 5
            } else {
                (29 - i % 30) * 5
            };
            let dts = input_start + i * 3000;
            m.push_video(
                dts,
                dts,
                i % 30 == 0,
                Bytes::from_static(b"video"),
                wall + ticks_to_duration(i * 3000, VIDEO_TIMESCALE)
                    + Duration::from_millis(latency_ms as u64),
            )
            .expect("jittered video");
        }
    }

    fn completed_segments(m: &Muxer) -> Vec<&Segment> {
        m.entries()
            .iter()
            .filter_map(|entry| match entry {
                Entry::Segment(segment) => Some(segment.as_ref()),
                Entry::Gap { .. } => None,
            })
            .collect()
    }

    #[test]
    fn program_dates_follow_one_media_clock_despite_packet_arrival_jitter() {
        let mut m = Muxer::new(MuxerConfig::default(), video(), None);
        let wall = SystemTime::UNIX_EPOCH + Duration::from_secs(1000);
        feed_jittered_arrival(&mut m, 0, wall, 360);
        let segments = completed_segments(&m);
        assert!(segments.len() >= 10);
        let anchor = wall + ticks_to_duration(3000, VIDEO_TIMESCALE) + Duration::from_millis(5);
        assert_eq!(segments[0].start, anchor);
        for (i, segment) in segments.iter().enumerate() {
            assert_eq!(segment.start, anchor + Duration::from_secs(i as u64));
            assert_eq!(segment.duration, Duration::from_secs(1));
            assert!(!segment.discontinuity);
        }
        let playlist = crate::playlist::media(&m, "p");
        for segment in &segments[segments.len() - 2..] {
            assert!(playlist.contains(&format!(
                "#EXT-X-PROGRAM-DATE-TIME:{}\n",
                crate::time::rfc3339_millis(segment.start)
            )));
        }
    }

    #[test]
    fn program_dates_do_not_accumulate_fractional_tick_rounding() {
        let mut m = Muxer::new(MuxerConfig::default(), video(), None);
        let wall = SystemTime::UNIX_EPOCH + Duration::from_secs(1000);
        for i in 0..600 {
            let dts = i * 3001;
            m.push_video(
                dts,
                dts,
                i % 30 == 0,
                Bytes::from_static(b"video"),
                wall + ticks_to_duration(dts, VIDEO_TIMESCALE),
            )
            .expect("video");
        }
        let segments = completed_segments(&m);
        assert!(segments.len() >= 10);
        let anchor = wall + ticks_to_duration(3001, VIDEO_TIMESCALE);
        for segment in segments {
            let ticks = (segment.id - LEADING_GAPS) as i64 * 30 * 3001;
            assert_eq!(
                segment.start,
                anchor + ticks_to_duration(ticks, VIDEO_TIMESCALE)
            );
        }
    }

    #[test]
    fn program_dates_reanchor_only_after_a_real_break_or_reconnect() {
        for kind in ["interrupt", "timestamp-gap", "codec-epoch"] {
            let mut m = Muxer::new(MuxerConfig::default(), video(), None);
            let wall = SystemTime::UNIX_EPOCH + Duration::from_secs(1000);
            feed_jittered_arrival(&mut m, 0, wall, 180);
            let first_id = m.next_segment_id();
            let input_start = match kind {
                "interrupt" => {
                    m.interrupt(wall + Duration::from_secs(10));
                    0 // The replacement encoder starts its clock again.
                }
                "codec-epoch" => {
                    m.reconfigure(video(), None, wall + Duration::from_secs(10));
                    0
                }
                _ => 8 * 90_000, // A genuine input timestamp hole, no detach.
            };
            let resumed_wall = wall + Duration::from_secs(30);
            feed_jittered_arrival(&mut m, input_start, resumed_wall, 120);
            let segments = completed_segments(&m);
            let resumed: Vec<_> = segments.iter().filter(|s| s.id > first_id).collect();
            assert!(resumed.len() >= 2, "{kind}");
            // After a cut the run opens at its keyframe, so its date is the
            // keyframe's arrival; after a timestamp gap, as at the start of
            // a stream, the second frame's.
            let anchor = if kind == "timestamp-gap" {
                resumed_wall + ticks_to_duration(3000, VIDEO_TIMESCALE) + Duration::from_millis(5)
            } else {
                resumed_wall
            };
            assert_eq!(resumed[0].start, anchor, "{kind}");
            assert!(resumed[0].discontinuity, "{kind}");
            assert!(!resumed[1].discontinuity, "{kind}");
            assert_eq!(resumed[1].start, anchor + resumed[0].duration, "{kind}");
            let previous = segments
                .iter()
                .find(|s| s.id == first_id)
                .expect("old tail");
            assert!(previous.start + previous.duration < anchor, "{kind}");
            assert_eq!(m.breaks(), 1, "{kind}");
        }
    }

    #[test]
    fn a_new_run_never_overlaps_previous_dates_when_the_wall_clock_steps_back() {
        let mut m = Muxer::new(MuxerConfig::default(), video(), None);
        let wall = SystemTime::UNIX_EPOCH + Duration::from_secs(1000);
        feed_jittered_arrival(&mut m, 0, wall, 180);
        m.interrupt(wall + Duration::from_secs(6));
        let (floor, previous_id) = {
            let segments = completed_segments(&m);
            let previous = segments.last().expect("old tail");
            (previous.start + previous.duration, previous.id)
        };
        feed_jittered_arrival(&mut m, 0, wall - Duration::from_secs(60), 120);
        let segments = completed_segments(&m);
        let resumed: Vec<_> = segments.iter().filter(|s| s.id > previous_id).collect();
        assert!(resumed.len() >= 2);
        assert!(resumed[0].discontinuity);
        assert_eq!(resumed[0].start, floor);
        assert_eq!(resumed[1].start, floor + resumed[0].duration);
    }

    /// Pushes video at the given decode times (keyframe flag alongside)
    /// with 48 kHz AAC running underneath, interleaved in timestamp order,
    /// and checks the playlist rules after every push. Audio stops where
    /// video stops for over a second (a network drop loses both). Returns
    /// every playlist rendered.
    pub fn feed_checked(m: &mut Muxer, frames: &[(i64, bool)]) -> Vec<String> {
        let mut rendered = Vec::new();
        let mut rules = crate::playlist::RuleCheck::default();
        let mut next_audio = frames.first().map_or(0, |f| f.0);
        let mut prev = next_audio;
        for &(dts, sync) in frames {
            if (dts - prev).abs() > 90_000 {
                next_audio = dts;
            }
            prev = dts;
            while next_audio <= dts {
                m.push_audio(next_audio, Bytes::from_static(b"aac"))
                    .expect("bounded test AAC");
                next_audio += 1920;
            }
            m.push_video(
                dts,
                dts,
                sync,
                Bytes::from(vec![0u8; 100]),
                SystemTime::UNIX_EPOCH,
            )
            .expect("push");
            if m.has_content() {
                let pl = crate::playlist::media(m, "p");
                if let Err(e) = rules.check(&pl) {
                    panic!("at dts {dts}: {e}\n{pl}");
                }
                rendered.push(pl);
            }
        }
        rendered
    }

    fn part_targets(rendered: &[String]) -> Vec<String> {
        rendered
            .iter()
            .filter_map(|pl| {
                pl.lines()
                    .find_map(|l| l.strip_prefix("#EXT-X-PART-INF:PART-TARGET="))
                    .map(str::to_string)
            })
            .collect()
    }

    /// A small deterministic generator, so the jitter is the same every run.
    struct Lcg(u64);
    impl Lcg {
        fn next(&mut self, n: u64) -> u64 {
            self.0 = self
                .0
                .wrapping_mul(6_364_136_223_846_793_005)
                .wrapping_add(1);
            (self.0 >> 33) % n
        }
    }

    /// Larix Broadcaster on an iPhone over Wi-Fi, as recorded on
    /// 2026-10-20: 30 fps whose frames last 2998 to 3004 ticks, a keyframe
    /// every 60 frames, and the occasional long frame from a Wi-Fi stall
    /// (one of 0.367 s, a 9000-tick step) or a dropped frame. Some land in
    /// the first segment, one just before a keyframe, one just after.
    pub fn larix_frames(count: usize) -> Vec<(i64, bool)> {
        let mut rng = Lcg(7);
        let mut dts = 0i64;
        let mut out = Vec::with_capacity(count);
        for i in 0..count {
            out.push((dts, i % 60 == 0));
            dts += match i {
                20 | 1500 | 2100 | 2701 | 2702 => 6000,
                45 | 381 => 33_030,
                119 | 900 => 9000,
                181 => 21_000,
                _ => 2998 + rng.next(7) as i64,
            };
        }
        out
    }

    /// RTMP carries milliseconds, so 30 fps arrives as 33 and 34 ms frames.
    pub fn rtmp_frames(count: usize) -> Vec<(i64, bool)> {
        (0..count as i64)
            .map(|i| ((i * 1000 + 15) / 30 * 90, i % 60 == 0))
            .collect()
    }

    #[test]
    fn larix_timing_keeps_apples_part_rules() {
        let mut m = Muxer::new(MuxerConfig::default(), video(), Some(aac()));
        // Two minutes: the 24-segment window rolls past every long frame.
        assert!(!feed_checked(&mut m, &larix_frames(3600)).is_empty());
    }

    #[test]
    fn rtmp_millisecond_timing_keeps_apples_part_rules() {
        let mut m = Muxer::new(MuxerConfig::default(), video(), Some(aac()));
        assert!(!feed_checked(&mut m, &rtmp_frames(3600)).is_empty());
    }

    #[test]
    fn part_target_never_changes_once_the_stream_is_servable() {
        for frames in [larix_frames(3600), rtmp_frames(3600)] {
            let mut m = Muxer::new(MuxerConfig::default(), video(), Some(aac()));
            let targets = part_targets(&feed_checked(&mut m, &frames));
            assert!(
                targets.iter().all(|t| *t == targets[0]),
                "PART-TARGET changed: {:?}",
                {
                    let mut d = targets.clone();
                    d.dedup();
                    d
                }
            );
        }
    }

    #[test]
    fn regular_30fps_parts_are_six_frames() {
        let mut m = Muxer::new(MuxerConfig::default(), video(), Some(aac()));
        let frames: Vec<(i64, bool)> = (0..600).map(|i| (i * 3000, i % 30 == 0)).collect();
        feed_checked(&mut m, &frames);
        let seg = m.segment(LEADING_GAPS + 3).expect("segment");
        assert_eq!(seg.parts.len(), 5);
        for p in &seg.parts {
            assert_eq!(p.duration, Duration::from_millis(200));
        }
    }

    #[test]
    fn jittered_parts_do_not_alternate_between_six_and_seven_frames() {
        let mut m = Muxer::new(MuxerConfig::default(), video(), Some(aac()));
        feed_checked(&mut m, &larix_frames(3600));
        let mut lens = std::collections::BTreeMap::<u64, usize>::new();
        for e in m.entries() {
            if let Entry::Segment(s) = e {
                let n = s.parts.len();
                for p in &s.parts[..n - 1] {
                    *lens.entry(p.duration.as_millis() as u64).or_default() += 1;
                }
            }
        }
        // Every whole part is six frames (199 or 200 ms) bar the few that
        // hold a long frame.
        let six: usize = lens.range(199..=200).map(|(_, n)| n).sum();
        let all: usize = lens.values().sum();
        assert!(six * 10 >= all * 9, "part lengths in ms: {lens:?}");
    }

    /// Decode time and summed sample durations of one track in a part.
    fn track_run(part: &Part, track: u32) -> Option<(u64, u64, Vec<u64>)> {
        use mp4_atom::Decode;
        let mut cur = std::io::Cursor::new(&part.data[..]);
        let moof = mp4_atom::Moof::decode(&mut cur).expect("moof");
        let traf = moof.traf.iter().find(|t| t.tfhd.track_id == track)?;
        let base = traf.tfdt.as_ref().expect("tfdt").base_media_decode_time;
        let mut starts = Vec::new();
        let mut t = base;
        for e in traf.trun[0].samples.iter() {
            starts.push(t);
            t += u64::from(e.duration.expect("duration"));
        }
        Some((base, t - base, starts))
    }

    /// Long frames are clamped, not dropped: the media timeline, the
    /// segments' EXTINF and the recording's length stay true, and audio sits
    /// in the part covering its time.
    #[test]
    fn clamped_frames_keep_the_timeline() {
        let cfg = MuxerConfig {
            segment_count: 1000,
            ..MuxerConfig::default()
        };
        let mut m = Muxer::new(cfg, video(), Some(aac()));
        let frames = larix_frames(3600);
        feed_checked(&mut m, &frames);
        let target = m.part_target();
        // Durations hold whole nanoseconds; round back to whole ticks.
        let ticks = |d: Duration| ((d.as_nanos() * 90_000 + 500_000_000) / 1_000_000_000) as u64;
        let mut clamped = 0;
        let mut video_end = 0u64;
        let mut audio_end: Option<u64> = None;
        let mut prev_end = 0u64;
        for e in m.entries() {
            let Entry::Segment(seg) = e else { continue };
            let spans: u64 = seg.parts.iter().map(|p| ticks(p.span)).sum();
            assert_eq!(spans, ticks(seg.duration), "segment {}", seg.id);
            for p in &seg.parts {
                let (base, len, _) = track_run(p, VIDEO_TRACK).expect("video");
                assert_eq!(len, ticks(p.duration), "part {}", p.id);
                if video_end > 0 {
                    assert!(base >= video_end, "part {} overlaps", p.id);
                }
                video_end = base + ticks(p.span);
                // Every part starts on a real frame time.
                assert!(frames.iter().any(|f| f.0 as u64 == base), "part {}", p.id);
                if p.span > p.duration {
                    clamped += 1;
                    assert_eq!(p.duration, target);
                }
                if let Some((abase, alen, starts)) = track_run(p, AUDIO_TRACK) {
                    if let Some(end) = audio_end {
                        assert_eq!(abase, end, "audio continuous into part {}", p.id);
                    }
                    audio_end = Some(abase + alen);
                    let end = base + ticks(p.duration);
                    // An AAC frame is placed when the next one arrives, so
                    // one straddling the cut can land a frame late.
                    for a in starts {
                        let at = a * 90_000 / 48_000 + 1920;
                        assert!(
                            at >= prev_end && at - 1920 < end,
                            "part {}: audio at {at}",
                            p.id
                        );
                    }
                }
                prev_end = base + ticks(p.duration);
            }
        }
        assert!(clamped >= 3, "the stalls were clamped ({clamped})");
    }

    /// Moves every frame from `at` on later by `hole` ticks (negative: a
    /// jump back), as a Wi-Fi drop or an encoder restart does.
    fn with_hole(mut frames: Vec<(i64, bool)>, at: usize, hole: i64) -> Vec<(i64, bool)> {
        for f in &mut frames[at..] {
            f.0 += hole;
        }
        frames
    }

    /// Every part of every segment in the window, in order.
    fn all_parts(m: &Muxer) -> Vec<(bool, Arc<Part>)> {
        let mut out = Vec::new();
        for e in m.entries() {
            if let Entry::Segment(s) = e {
                for (i, p) in s.parts.iter().enumerate() {
                    out.push((i == 0 && s.discontinuity, p.clone()));
                }
            }
        }
        out
    }

    /// Output decode times only move forward and leave no hole at a break
    /// (they are rebased; these fixtures do not reorder frames, which may
    /// leave a hole up to the reorder delay), every segment after a break
    /// starts on a keyframe, and no AAC frame lasts more than one frame's
    /// time.
    fn assert_clean_timeline(m: &Muxer) -> usize {
        check_timeline(m, false)
    }

    fn check_timeline(m: &Muxer, allow_aac_tail: bool) -> usize {
        let mut breaks = 0;
        let (mut video_end, mut audio_end) = (None::<u64>, None::<u64>);
        for (after_break, p) in all_parts(m) {
            if let Some((base, len, _)) = track_run(&p, VIDEO_TRACK) {
                if let Some(end) = video_end {
                    assert!(base >= end, "part {} goes back", p.id);
                }
                if after_break {
                    breaks += 1;
                    assert!(p.independent, "part {} after a break", p.id);
                    assert_eq!(Some(base), video_end, "part {}: rebased onto the end", p.id);
                }
                video_end = Some(base + len + (ticks_of(p.span) - ticks_of(p.duration)));
            } else {
                assert!(allow_aac_tail && !after_break && video_end.is_some());
                let (base, len, _) = track_run(&p, AUDIO_TRACK).expect("audio during held picture");
                assert_eq!(Some(base), audio_end, "AAC continuous through the hold");
                let end = video_end.expect("held video") + ticks_of(p.span);
                assert_eq!(end, (base + len) * 90_000 / 48_000);
                video_end = Some(end);
            }
            if let Some((abase, alen, starts)) = track_run(&p, AUDIO_TRACK) {
                if let Some(end) = audio_end {
                    assert!(abase >= end, "audio in part {} goes back", p.id);
                }
                audio_end = Some(abase + alen);
                let mut all = starts.clone();
                all.push(abase + alen);
                for w in all.windows(2) {
                    assert!(
                        w[1] - w[0] <= 1024,
                        "part {}: AAC frame of {}",
                        p.id,
                        w[1] - w[0]
                    );
                }
            }
        }
        breaks
    }

    fn ticks_of(d: Duration) -> u64 {
        ((d.as_nanos() * 90_000 + 500_000_000) / 1_000_000_000) as u64
    }

    fn header(pl: &str, tag: &str) -> u64 {
        pl.lines()
            .find_map(|l| l.strip_prefix(tag))
            .and_then(|v| v.parse().ok())
            .unwrap_or_else(|| panic!("no {tag}"))
    }

    /// Wi-Fi off for 3 s and later 4 s: both tracks stop, and the frame
    /// after each hole is not a keyframe.
    fn wifi_drop_frames() -> Vec<(i64, bool)> {
        with_hole(with_hole(larix_frames(3600), 1000, 270_000), 2000, 360_000)
    }

    #[test]
    fn a_network_drop_never_changes_the_target_duration() {
        let mut m = Muxer::new(MuxerConfig::default(), video(), Some(aac()));
        let rendered = feed_checked(&mut m, &wifi_drop_frames());
        let first = &rendered[0];
        assert_eq!(header(first, "#EXT-X-TARGETDURATION:"), 3);
        let last = rendered.last().expect("rendered");
        // Both breaks have left the window, and were counted as they went.
        assert_eq!(header(last, "#EXT-X-DISCONTINUITY-SEQUENCE:"), 2);
        assert!(
            rendered
                .iter()
                .any(|pl| pl.contains("#EXT-X-DISCONTINUITY\n"))
        );
    }

    #[test]
    fn a_network_drop_breaks_the_timeline_cleanly() {
        let cfg = MuxerConfig {
            segment_count: 1000,
            ..MuxerConfig::default()
        };
        let mut m = Muxer::new(cfg, video(), Some(aac()));
        feed_checked(&mut m, &wifi_drop_frames());
        assert_eq!(assert_clean_timeline(&m), 2);
    }

    /// No hole, but no keyframe for 6 s: the segment may not run past the
    /// target, so it ends and video waits for the keyframe.
    #[test]
    fn a_late_keyframe_never_changes_the_target_duration() {
        let frames: Vec<(i64, bool)> = (0..3600)
            .map(|i| (i * 3000, i % 60 == 0 && !(660..840).contains(&i)))
            .collect();
        let cfg = MuxerConfig {
            segment_count: 1000,
            ..MuxerConfig::default()
        };
        let mut m = Muxer::new(cfg, video(), Some(aac()));
        feed_checked(&mut m, &frames);
        assert_eq!(assert_clean_timeline(&m), 1);
    }

    /// The encoder restarts its clock: a jump back of 30 s.
    #[test]
    fn a_jump_back_breaks_instead_of_freezing_time() {
        let frames = with_hole(larix_frames(3600), 1200, -2_700_000);
        let cfg = MuxerConfig {
            segment_count: 1000,
            ..MuxerConfig::default()
        };
        let mut m = Muxer::new(cfg, video(), Some(aac()));
        feed_checked(&mut m, &frames);
        assert_eq!(assert_clean_timeline(&m), 1);
        // Media after the jump still made segments.
        let parts = all_parts(&m);
        assert!(parts.len() > 400, "{} parts", parts.len());
    }

    /// The encoder drops and comes back on a new connection: its clock
    /// restarts from zero, or carries on where it was. Either way the
    /// stream resumes at the next keyframe after one discontinuity, and the
    /// playlist rules hold throughout.
    #[test]
    fn an_interrupted_stream_resumes_from_any_clock() {
        let cfg = MuxerConfig {
            segment_count: 1000,
            ..MuxerConfig::default()
        };
        let frames = larix_frames(1200);
        for resumed in [&frames[..600], &frames[600..]] {
            let mut m = Muxer::new(cfg, video(), Some(aac()));
            feed_checked(&mut m, &frames[..600]);
            let before = m.next_part_id();
            m.interrupt(SystemTime::UNIX_EPOCH);
            assert!(m.next_part_id() > before, "the open part was closed");
            // Nothing more until the new encoder's first keyframe.
            assert!(m.interrupt(SystemTime::UNIX_EPOCH) == Update::default());
            feed_checked(&mut m, resumed);
            assert_eq!(assert_clean_timeline(&m), 1);
            let after: usize = all_parts(&m).iter().skip_while(|(brk, _)| !brk).count();
            assert!(after > 80, "{after} parts after the resume");
        }
    }

    /// Every video sample as (dts, pts, duration), and whether it follows a
    /// break, read back from the parts' moof boxes.
    fn presented_video(m: &Muxer) -> Vec<(bool, i64, i64, i64)> {
        use mp4_atom::Decode;
        let mut out = Vec::new();
        let mut after = false;
        for (brk, part) in all_parts(m) {
            after |= brk;
            let mut cur = std::io::Cursor::new(&part.data[..]);
            let moof = mp4_atom::Moof::decode(&mut cur).expect("moof");
            let traf = moof
                .traf
                .iter()
                .find(|t| t.tfhd.track_id == VIDEO_TRACK)
                .expect("video traf");
            let mut dts = traf.tfdt.as_ref().expect("tfdt").base_media_decode_time as i64;
            for e in traf.trun[0].samples.iter() {
                let duration = i64::from(e.duration.expect("duration"));
                out.push((after, dts, dts + e.cts.unwrap_or(0), duration));
                dts += duration;
            }
        }
        out
    }

    /// I P B B at 30 fps from a fresh encoder clock: decode order n shows
    /// frame p, with presentation 6000 ticks (two frames) after decode at
    /// the keyframe. Keyframes fall on anchor frames, every two seconds.
    fn ipbb(count: i64) -> Vec<(i64, i64, bool)> {
        (0..count)
            .map(|n| {
                let p = match n {
                    0 => 0,
                    n if (n - 1) % 3 == 0 => n + 2,
                    n => n - 1,
                };
                (n * 3000, p * 3000 + 6000, n == 0 || n % 60 == 1)
            })
            .collect()
    }

    /// A resume after reordered frames: the old run's last anchor frame is
    /// presented after the dropped frame's decode time, so a keyframe moved
    /// onto that decode time would be shown before it. It is moved later
    /// instead, by no more than the old run's reorder delay.
    #[test]
    fn a_resume_never_steps_display_time_back_after_reordered_frames() {
        let cfg = MuxerConfig {
            segment_count: 1000,
            ..MuxerConfig::default()
        };
        let mut m = Muxer::new(cfg, video(), None);
        let push = |m: &mut Muxer, frames: &[(i64, i64, bool)]| {
            for &(dts, pts, sync) in frames {
                m.push_video(
                    dts,
                    pts,
                    sync,
                    Bytes::from(vec![0u8; 100]),
                    SystemTime::UNIX_EPOCH,
                )
                .expect("push");
            }
        };
        let frames = ipbb(300);
        push(&mut m, &frames);
        m.interrupt(SystemTime::UNIX_EPOCH);
        push(&mut m, &frames);
        let samples = presented_video(&m);
        let (before, after): (Vec<&(bool, i64, i64, i64)>, Vec<_>) =
            samples.iter().partition(|s| !s.0);
        assert!(before.len() > 200 && after.len() > 200);
        let presented = before.iter().map(|s| s.2 + s.3).max().expect("old run");
        let decoded = before.last().map(|s| s.1 + s.3).expect("old run");
        let reorder = before.iter().map(|s| s.2 - s.1).max().expect("old run");
        assert!(presented > decoded, "the fixture reorders past the run end");
        for s in &after {
            assert!(
                s.2 >= presented,
                "resumed frame shown at {} before {presented}",
                s.2
            );
        }
        let hole = after[0].1 - decoded;
        assert!((0..=reorder).contains(&hole), "decode-time hole {hole}");
        // Without reordering a resume still leaves no hole: see
        // an_interrupted_stream_resumes_from_any_clock.
    }

    /// The health report's measures: keyframe interval from segment
    /// lengths, bitrate from their bytes.
    #[test]
    fn recent_measures_follow_the_keyframe_interval() {
        let mut m = Muxer::new(MuxerConfig::default(), video(), Some(aac()));
        assert_eq!(m.recent(6), None);
        feed(&mut m, 0..600, 60);
        let (bps, len) = m.recent(6).expect("segments");
        assert_eq!(len, Duration::from_secs(2));
        assert!(bps > 0);
        assert_eq!(m.breaks(), 0);
        m.interrupt(SystemTime::UNIX_EPOCH);
        assert_eq!(m.breaks(), 1);
    }

    /// A player that has just joined is about three targets back at most, so
    /// one further back than that has been left behind.
    #[test]
    fn a_player_is_well_behind_after_three_target_durations() {
        let mut m = Muxer::new(MuxerConfig::default(), video(), Some(aac()));
        // Two-second segments on a three-second target, through a reconnect.
        feed(&mut m, 0..900, 60);
        m.interrupt(SystemTime::UNIX_EPOCH);
        feed(&mut m, 900..2400, 60);
        assert_eq!(m.target_duration(), 3);
        let newest = m.media_sequence() + m.entries().len() as u64 - 1;
        assert!(m.segment(newest).is_some());
        for (back, behind) in [(0, false), (1, false), (4, false), (5, true), (23, true)] {
            let id = newest - back;
            assert!(m.segment(id).is_some(), "{back} segments back is served");
            assert_eq!(m.well_behind(id), behind, "{back} segments back");
        }
        assert!(m.well_behind(LEADING_GAPS), "left the window long ago");
        assert!(m.well_behind(0), "a gap has no segment");
    }

    /// A drop before the first segment is complete: nothing was served, so
    /// the stream starts over and the targets come from a whole segment.
    #[test]
    fn a_drop_in_the_first_segment_starts_over() {
        let mut m = Muxer::new(MuxerConfig::default(), video(), Some(aac()));
        let rendered = feed_checked(&mut m, &with_hole(larix_frames(600), 30, 270_000));
        assert_eq!(header(&rendered[0], "#EXT-X-TARGETDURATION:"), 3);
        assert!(
            !rendered
                .iter()
                .any(|pl| pl.contains("#EXT-X-DISCONTINUITY\n"))
        );
    }

    /// The policy's failure mode: an early extra keyframe (a scene cut)
    /// makes the first segment short, so the target is too small for the
    /// encoder's 4 s keyframe interval and every later segment is cut short
    /// with video dropped to the next keyframe. The rules still hold.
    #[test]
    fn a_short_first_segment_still_keeps_the_rules() {
        let frames: Vec<(i64, bool)> = (0..3600)
            .map(|i| (i * 3000, i == 35 || i % 120 == 0))
            .collect();
        let mut m = Muxer::new(MuxerConfig::default(), video(), Some(aac()));
        let rendered = feed_checked(&mut m, &frames);
        assert_eq!(header(&rendered[0], "#EXT-X-TARGETDURATION:"), 2);
    }

    /// While the stream waits for a keyframe after a break, blocking
    /// requests for the next segment wait too, and the preload hint still
    /// names the part that will come.
    #[test]
    fn blocking_reload_waits_across_a_break() {
        let frames = with_hole(larix_frames(1100), 1000, 270_000);
        let mut m = Muxer::new(MuxerConfig::default(), video(), Some(aac()));
        feed_checked(&mut m, &frames[..1001]);
        let next = m.media_sequence() + m.entries().len() as u64;
        // The break closed the segment: nothing is open.
        assert!(m.open_parts().is_empty());
        assert_eq!(m.readiness(Some(next), Some(0)), Readiness::Wait);
        assert!(matches!(m.part(m.next_part_id()), PartLookup::Next));
        let hint = m.next_part_id();
        feed_checked(&mut m, &frames[1001..]);
        let seg = m.segment(next).expect("segment after the break");
        assert!(seg.discontinuity);
        assert_eq!(seg.parts[0].id, hint);
        assert_eq!(m.readiness(Some(next), Some(0)), Readiness::Ready);
    }

    #[test]
    fn waits_for_a_keyframe_and_then_cuts_one_second_segments() {
        let mut m = Muxer::new(MuxerConfig::default(), video(), Some(aac()));
        // Starts on a non-keyframe: ignored until frame 30.
        feed(&mut m, 25..30, 30);
        assert!(!m.has_content());
        assert_eq!(m.readiness(None, None), Readiness::Wait);
        feed(&mut m, 30..61, 30);
        assert!(m.has_content());
        assert_eq!(m.media_sequence(), 0);
        // Seven gaps then the first real segment, msn 7.
        assert_eq!(m.entries().len(), 8);
        let seg = m.segment(LEADING_GAPS).expect("segment 7");
        assert_eq!(seg.duration, Duration::from_secs(1));
        // One second of headroom over the first segment.
        assert_eq!(m.target_duration(), 2);
        for e in m.entries().iter().take(7) {
            assert!(matches!(e, Entry::Gap { duration } if *duration == Duration::from_secs(1)));
        }
    }

    #[test]
    fn the_minimum_seven_entry_window_becomes_servable() {
        let cfg = MuxerConfig {
            segment_count: LEADING_GAPS as usize,
            ..MuxerConfig::default()
        };
        let mut m = Muxer::new(cfg, video(), Some(aac()));
        // Starts on a non-keyframe, so frames 30 to 59 form the first segment.
        feed(&mut m, 25..30, 30);
        assert!(!m.has_content());
        assert_eq!(m.readiness(None, None), Readiness::Wait);
        feed(&mut m, 30..61, 30);
        // The first segment evicts one leading gap to stay within the window.
        assert_eq!(m.entries().len(), 7);
        assert_eq!(m.media_sequence(), 1);
        assert!(m.segment(LEADING_GAPS).is_some());
        assert!(m.has_content());
        assert_eq!(m.readiness(None, None), Readiness::Ready);
        feed(&mut m, 61..400, 30);
        assert_eq!(m.entries().len(), 7);
        assert!(m.entries().iter().all(|e| matches!(e, Entry::Segment(_))));
        assert!(m.has_content());
    }

    #[test]
    fn parts_are_about_200ms_and_the_first_of_a_segment_is_independent() {
        let mut m = Muxer::new(MuxerConfig::default(), video(), Some(aac()));
        feed(&mut m, 0..121, 30);
        let seg = m.segment(LEADING_GAPS).expect("segment");
        assert_eq!(seg.parts.len(), 5);
        assert!(seg.parts[0].independent);
        assert!(!seg.parts[1].independent);
        for p in &seg.parts {
            assert_eq!(p.duration, Duration::from_millis(200));
        }
        assert_eq!(m.part_target(), Duration::from_millis(234));
        let joined: Vec<u8> = seg.parts.iter().flat_map(|p| p.data.to_vec()).collect();
        let wire: Vec<u8> = seg
            .data
            .chunks()
            .iter()
            .flat_map(|chunk| chunk.iter().copied())
            .collect();
        assert_eq!(wire, joined);
        assert_eq!(seg.data.len(), wire.len());
    }

    #[test]
    fn segment_data_keeps_chunk_order_empty_chunks_and_shared_metadata() {
        let first = Bytes::from(vec![1, 2, 3]);
        let second = Bytes::from(vec![4, 5]);
        let data = SegmentData::from_chunks(vec![first.clone(), Bytes::new(), second.clone()])
            .expect("representable fragment lengths");
        assert_eq!(data.len(), 5);
        assert!(!data.is_empty());
        assert_eq!(
            data.chunks(),
            &[first.clone(), Bytes::new(), second.clone()]
        );
        assert_eq!(data.chunks()[0].as_ptr(), first.as_ptr());
        assert_eq!(data.chunks()[2].as_ptr(), second.as_ptr());
        let cloned = data.clone();
        assert_eq!(cloned.chunks().as_ptr(), data.chunks().as_ptr());
        drop(data);
        assert_eq!(cloned.chunks()[0], first);
        assert_eq!(cloned.chunks()[2], second);
        for chunks in [vec![], vec![Bytes::new(), Bytes::new()]] {
            let empty = SegmentData::from_chunks(chunks).expect("empty body");
            assert!(empty.is_empty());
            assert_eq!(empty.len(), 0);
        }
        assert_eq!(
            checked_segment_len([usize::MAX - 1, 1].into_iter()),
            Some(usize::MAX)
        );
        assert_eq!(checked_segment_len([usize::MAX, 1].into_iter()), None);
    }

    #[test]
    fn segment_data_preserves_part_granular_backing_release() {
        use std::sync::atomic::{AtomicUsize, Ordering};

        struct Payload {
            bytes: Vec<u8>,
            drops: Arc<AtomicUsize>,
        }
        impl AsRef<[u8]> for Payload {
            fn as_ref(&self) -> &[u8] {
                &self.bytes
            }
        }
        impl Drop for Payload {
            fn drop(&mut self) {
                self.drops.fetch_add(1, Ordering::SeqCst);
            }
        }
        let first_drops = Arc::new(AtomicUsize::new(0));
        let second_drops = Arc::new(AtomicUsize::new(0));
        let body = SegmentData::from_chunks(vec![
            Bytes::from_owner(Payload {
                bytes: vec![1; 4096],
                drops: first_drops.clone(),
            }),
            Bytes::from_owner(Payload {
                bytes: vec![2; 8192],
                drops: second_drops.clone(),
            }),
        ])
        .expect("bounded generated fragments");
        let narrow_part_response = body.chunks()[0].clone();
        let whole_segment_response = body.clone();
        drop(body);
        assert_eq!(first_drops.load(Ordering::SeqCst), 0);
        assert_eq!(second_drops.load(Ordering::SeqCst), 0);
        drop(whole_segment_response);
        assert_eq!(first_drops.load(Ordering::SeqCst), 0);
        assert_eq!(second_drops.load(Ordering::SeqCst), 1);
        assert_eq!(narrow_part_response.as_ref(), &[1; 4096]);
        drop(narrow_part_response);
        assert_eq!(first_drops.load(Ordering::SeqCst), 1);
    }

    #[test]
    fn segment_rotation_shares_original_part_backings_and_indexes() {
        let mut m = Muxer::new(MuxerConfig::default(), video(), Some(aac()));
        feed(&mut m, 0..49, 30);
        let before = m.open_parts().to_vec();
        assert!(
            !before.is_empty(),
            "second segment has published open parts"
        );
        let pointers: Vec<_> = before.iter().map(|part| part.data.as_ptr()).collect();
        feed(&mut m, 49..61, 30);
        let segment = m.segment(LEADING_GAPS + 1).expect("second segment");
        assert_eq!(segment.data.chunks().len(), segment.parts.len());
        for (index, part) in segment.parts.iter().enumerate() {
            let chunk = &segment.data.chunks()[index];
            assert_eq!(chunk.as_ptr(), part.data.as_ptr());
            assert_eq!(chunk, &part.data);
            let PartLookup::Found(indexed) = m.part(part.id) else {
                panic!("the same part remains in the lookup index");
            };
            assert!(Arc::ptr_eq(part, &indexed));
            if let Some(old) = before.get(index) {
                assert!(Arc::ptr_eq(part, old), "published Part Arc is unchanged");
                assert_eq!(part.data.as_ptr(), pointers[index]);
            }
        }
        assert_eq!(
            segment.data.len(),
            segment
                .parts
                .iter()
                .map(|part| part.data.len())
                .sum::<usize>()
        );
    }

    #[test]
    fn segment_and_part_owners_survive_eviction_and_codec_replacement() {
        let mut m = Muxer::new(MuxerConfig::default(), video(), Some(aac()));
        feed(&mut m, 0..61, 30);
        let segment = m.segment(LEADING_GAPS).expect("original segment");
        let body = segment.data.clone();
        let held_part = segment.parts[0].clone();
        let part_id = held_part.id;
        let original_pointer = held_part.data.as_ptr();
        let weak_part = Arc::downgrade(&held_part);
        let expected: Vec<_> = body
            .chunks()
            .iter()
            .flat_map(|chunk| chunk.iter().copied())
            .collect();
        drop(segment);
        m.reconfigure(
            video(),
            Some(aac()),
            SystemTime::UNIX_EPOCH + Duration::from_secs(3),
        );
        feed(&mut m, 0..(40 * 30 + 1), 30);
        assert!(m.segment(LEADING_GAPS).is_none());
        assert!(matches!(m.part(part_id), PartLookup::Missing));
        assert!(m.initialization(0).is_none());
        assert_eq!(held_part.initialization.id, 0);
        assert_eq!(held_part.data.as_ptr(), original_pointer);
        assert_eq!(body.chunks()[0].as_ptr(), original_pointer);
        assert!(weak_part.upgrade().is_some());
        drop(held_part);
        assert!(
            weak_part.upgrade().is_none(),
            "body retains bytes, not Part metadata"
        );
        assert!(
            body.chunks()[0].is_unique(),
            "only shared body metadata owns this allocation"
        );
        assert_eq!(body.len(), expected.len());
        assert_eq!(
            body.chunks()
                .iter()
                .flat_map(|chunk| chunk.iter().copied())
                .collect::<Vec<_>>(),
            expected
        );
    }

    #[test]
    fn keeps_the_configured_window() {
        let mut m = Muxer::new(MuxerConfig::default(), video(), Some(aac()));
        feed(&mut m, 0..(30 * 40 + 1), 30);
        assert_eq!(m.entries().len(), 24);
        // 40 segments + 7 gaps produced, 24 kept.
        assert_eq!(m.media_sequence(), 47 - 24);
        assert!(m.entries().iter().all(|e| matches!(e, Entry::Segment(_))));
        assert!(m.segment(m.media_sequence() - 1).is_none());
        let first = m.segment(m.media_sequence()).expect("oldest kept");
        match m.part(first.parts[0].id) {
            PartLookup::Found(p) => assert_eq!(p.id, first.parts[0].id),
            other => panic!("expected part, got {other:?}"),
        }
        assert!(matches!(m.part(first.parts[0].id - 1), PartLookup::Missing));
    }

    #[test]
    fn blocking_reload_rules() {
        let mut m = Muxer::new(MuxerConfig::default(), video(), Some(aac()));
        assert_eq!(m.readiness(None, Some(0)), Readiness::BadRequest);
        feed(&mut m, 0..31, 30); // segment 7 done, segment 8 open with 0 parts
        assert_eq!(m.readiness(Some(7), None), Readiness::Ready);
        assert_eq!(m.readiness(Some(7), Some(4)), Readiness::Ready);
        // Part 5 of segment 7 does not exist: it means part 0 of segment 8.
        assert_eq!(m.readiness(Some(7), Some(5)), Readiness::Wait);
        assert_eq!(m.readiness(Some(8), Some(0)), Readiness::Wait);
        assert_eq!(m.readiness(Some(9), None), Readiness::Wait);
        assert_eq!(m.readiness(Some(10), None), Readiness::BadRequest);
        feed(&mut m, 31..37, 30);
        assert_eq!(m.readiness(Some(8), Some(0)), Readiness::Ready);
        assert_eq!(m.readiness(Some(8), None), Readiness::Wait);
        assert_eq!(m.readiness(Some(7), Some(5)), Readiness::Ready);
        assert!(matches!(m.part(m.next_part_id()), PartLookup::Next));
        feed(&mut m, 37..61, 30);
        assert_eq!(m.readiness(Some(8), None), Readiness::Ready);
    }

    #[test]
    fn blocking_reload_of_evicted_media_returns_current_playlist() {
        let mut m = Muxer::new(MuxerConfig::default(), video(), Some(aac()));
        feed(&mut m, 0..(30 * 40 + 1), 30);
        let evicted = m.media_sequence() - 1;
        assert!(m.segment(evicted).is_none());
        assert_eq!(m.readiness(Some(evicted), None), Readiness::Ready);
        assert_eq!(m.readiness(Some(evicted), Some(0)), Readiness::Ready);
        assert_eq!(m.readiness(Some(evicted), Some(u64::MAX)), Readiness::Ready);
        // Catch-up does not weaken validation of genuinely future requests.
        assert_eq!(
            m.readiness(Some(m.next_segment_id() + 2), None),
            Readiness::BadRequest
        );
    }

    #[test]
    fn long_gop_sets_the_target_duration() {
        let mut m = Muxer::new(MuxerConfig::default(), video(), None);
        feed(&mut m, 0..(30 * 9 + 1), 90);
        assert_eq!(m.target_duration(), 4);
        let seg = m.segment(LEADING_GAPS).expect("segment");
        assert_eq!(seg.duration, Duration::from_secs(3));
    }

    #[test]
    fn decode_times_start_at_zero() {
        let mut m = Muxer::new(MuxerConfig::default(), video(), Some(aac()));
        feed(&mut m, 0..31, 30);
        let seg = m.segment(LEADING_GAPS).expect("segment");
        use mp4_atom::Decode;
        let mut cur = std::io::Cursor::new(&seg.parts[0].data[..]);
        let moof = mp4_atom::Moof::decode(&mut cur).expect("moof");
        let v = moof.traf[0].tfdt.as_ref().map(|t| t.base_media_decode_time);
        assert_eq!(v, Some(0));
        let a = moof.traf[1].tfdt.as_ref().map(|t| t.base_media_decode_time);
        // The first AAC frame arrives before video opens a part, so it is
        // dropped: the audio run starts one frame (1024 samples) later.
        assert_eq!(a, Some(1024));
    }

    /// 2 s keyframes with 48 kHz AAC underneath, checking the playlist rules
    /// after every push. Video frames strictly between `damaged` and
    /// `resume` are missing (ingest withheld them after transport damage);
    /// audio carries on through, as it does over SRT. With `hold`, ingest
    /// tells the muxer before the resuming keyframe.
    fn feed_loss_gap(damaged: i64, resume: i64, hold: bool) -> Muxer {
        feed_loss_gap_with_mode(damaged, resume, hold, false)
    }

    #[test]
    fn concert_final_aac_tail_allows_millisecond_clock_jitter() {
        let mut m = Muxer::new(MuxerConfig::default(), video(), Some(aac()));
        m.enable_concert_audio();
        let now = SystemTime::UNIX_EPOCH;
        for i in 0..=60 {
            m.push_video(
                i * 3000,
                i * 3000,
                i == 0 || i == 30,
                Bytes::from_static(b"v"),
                now,
            )
            .expect("video");
        }
        m.pending_video = None;
        m.hold_next_gap();
        m.concert_pause = true;
        for i in 0..10 {
            let at = 180_000 + i * 1920 + (i % 2) * 90;
            assert!(m.concert_fallback(at).is_none());
            m.push_audio(at, Bytes::from_static(b"aac")).expect("AAC");
        }
        let update = m.interrupt(now);
        assert!(!update.media_loss);
        assert_eq!(m.audio_units(), (10, 0));
        let seg = m.segment(LEADING_GAPS + 1).expect("hold");
        let final_part = seg.parts.last().expect("AAC tail");
        assert!(final_part.independent);
        assert_eq!(m.part_tracks(final_part.id), Some(TrackSet::AudioOnly));
        crate::playlist::RuleCheck::default()
            .check(&crate::playlist::media(&m, "p"))
            .expect("valid jittered tail");
    }

    #[test]
    fn concert_pending_aac_belongs_to_the_sealed_clock_before_an_early_idr() {
        let mut m = Muxer::new(MuxerConfig::default(), video(), Some(aac()));
        m.enable_concert_audio();
        let now = SystemTime::UNIX_EPOCH;
        for i in 0..=60 {
            m.push_video(
                i * 3000,
                i * 3000,
                i == 0 || i == 30,
                Bytes::from_static(b"v"),
                now,
            )
            .expect("video");
        }
        assert_eq!(m.part.as_ref().expect("open").start_dts, 180_000);
        m.pending_video = None;
        m.hold_next_gap();
        m.concert_pause = true;
        m.push_audio(180_000, Bytes::from_static(b"aac"))
            .expect("AAC");
        m.push_video(198_000, 198_000, true, Bytes::from_static(b"idr"), now)
            .expect("resume");
        let seg = m.segment(LEADING_GAPS + 1).expect("sealed");
        let last = seg.parts.last().expect("AAC tail");
        assert!(last.independent);
        assert_eq!(m.part_tracks(last.id), Some(TrackSet::AudioOnly));
        assert_eq!(track_run(last, AUDIO_TRACK).expect("AAC").0, 96_000);
        assert_eq!(m.audio_units(), (1, 0));
        let span: Duration = seg.parts.iter().map(|p| p.span).sum();
        assert!(span.abs_diff(seg.duration) < Duration::from_micros(1));
        assert_eq!(m.part.as_ref().expect("new part").start_dts, 181_920);
    }

    #[test]
    fn concert_jitter_fits_at_the_first_and_last_aac_cut() {
        let now = SystemTime::UNIX_EPOCH;
        for (rate, index) in [(48_000, 3), (44_100, 4), (24_000, 6), (16_000, 8)] {
            let config = AacConfig {
                sample_rate: rate,
                sample_rate_index: index,
                ..aac()
            };
            let frame = AAC_FRAME * 90_000 / i64::from(rate);
            for count in [2, 20] {
                let mut m = Muxer::new(MuxerConfig::default(), video(), Some(config));
                m.enable_concert_audio();
                for i in 0..=60 {
                    m.push_video(
                        i * 3000,
                        i * 3000,
                        i % 30 == 0,
                        Bytes::from_static(b"v"),
                        now,
                    )
                    .expect("video");
                }
                m.hold_next_gap();
                let timing = m.timing.expect("video timing");
                // Enter the pause through its real held picture. It ends
                // at the full target, one jittered AAC frame before sound.
                let start = m.part.as_ref().expect("held").start_dts + timing.target;
                assert!(timing.target - timing.cut >= frame + 180);
                let mut advances = 0;
                for i in 0..count {
                    // The cut may fall just after the previous AU, one
                    // real, jittered frame earlier. The next is not lost.
                    let dts = start
                        + (i + 1) * AAC_FRAME * 90_000 / i64::from(rate)
                        + if i % 2 == 0 { 180 } else { 0 };
                    assert_eq!(m.concert_fallback(dts), None, "{rate} Hz, AU {i}");
                    m.push_audio(dts, Bytes::from_static(b"aac")).expect("AAC");
                    advances += usize::from(m.advance_concert_audio().expect("advance").part);
                }
                if count == 20 {
                    assert!(advances > 1, "held picture and at least one real AAC part");
                }
                let update = m.interrupt(now);
                assert!(!update.media_loss, "{rate} Hz, count {count}");
                assert_eq!(m.audio_units(), (count as u64, 0));
                let seg = m.segment(LEADING_GAPS + 2).expect("jittered tail");
                assert_eq!(seg.parts[0].duration, m.part_target());
                for p in seg.parts.iter().take(seg.parts.len() - 1).skip(1) {
                    let (_, samples, _) = track_run(p, AUDIO_TRACK).expect("AAC");
                    assert!(
                        samples * 100_000
                            >= 85 * u64::from(rate) * m.part_target().as_millis() as u64,
                        "{rate} Hz, {samples} real samples, target {:?}",
                        m.part_target()
                    );
                }
                crate::playlist::RuleCheck::default()
                    .check(&crate::playlist::media(&m, "p"))
                    .expect("valid jittered parts");
            }
        }
    }

    #[test]
    fn concert_timing_admits_low_rate_aac_and_common_picture_cadences() {
        let now = SystemTime::UNIX_EPOCH;
        for (rate, index) in [(48_000, 3), (44_100, 4), (24_000, 6), (16_000, 8)] {
            let config = AacConfig {
                sample_rate: rate,
                sample_rate_index: index,
                ..aac()
            };
            let mut m = Muxer::audio_only(MuxerConfig::default(), config).expect("AAC");
            m.enable_concert_audio();
            let t = m.check_audio_part_timing(config).expect("AAC can return");
            for frame in [6000, 3754, 3750, 3600, 3003, 3000, 1800, 1500] {
                let end = ((t.cut + frame - 1) / frame) * frame;
                assert!(end <= t.target, "{rate} Hz, {frame} ticks");
            }
            let mut m = Muxer::new(MuxerConfig::default(), video(), Some(config));
            m.enable_concert_audio();
            let mut rules = crate::playlist::RuleCheck::default();
            let mut unit = 0;
            let mut last = 0;
            let mut longest = 0;
            for i in 0..=150 {
                let at = i * 3000;
                if i == 61 {
                    m.hold_next_gap();
                }
                while unit * AAC_FRAME * 90_000 / i64::from(rate) < at {
                    let dts = unit * AAC_FRAME * 90_000 / i64::from(rate);
                    m.push_audio(dts, Bytes::from_static(b"aac")).expect("AAC");
                    unit += 1;
                    if m.advance_concert_audio().expect("advance").part {
                        longest = longest.max(dts - last);
                        last = dts;
                    }
                }
                if !(61..120).contains(&i) {
                    m.push_video(at, at, i % 30 == 0, Bytes::from_static(b"v"), now)
                        .expect("video");
                }
                if i == 0 {
                    m.prepare_startup_audio(now);
                }
                if i == 60 {
                    last = at;
                }
                if m.has_content() {
                    rules
                        .check(&crate::playlist::media(&m, "p"))
                        .expect("legal media");
                }
            }
            m.interrupt(now);
            assert!(
                longest > 0
                    && longest
                        <= m.timing.expect("timing").target
                            + 3 * AAC_FRAME * 90_000 / i64::from(rate)
            );
            assert!(m.check_audio_part_timing(config).is_ok());
            assert_eq!(m.audio_units(), (unit as u64, 0), "rate {rate}");
        }
    }

    #[test]
    fn concert_hold_near_deadline_requests_fallback_before_first_paused_part() {
        let mut m = Muxer::new(MuxerConfig::default(), video(), Some(aac()));
        m.enable_concert_audio();
        let mut next = 0;
        for i in 0..=159 {
            let at = i * 3000;
            while next < at {
                m.push_audio(next, Bytes::from_static(b"aac")).expect("AAC");
                next += 1920;
            }
            m.push_video(
                at,
                at,
                i == 0 || i == 30,
                Bytes::from_static(b"v"),
                SystemTime::UNIX_EPOCH,
            )
            .expect("video");
        }
        m.hold_next_gap();
        while m.concert_fallback(next).is_none() {
            m.push_audio(next, Bytes::from_static(b"aac")).expect("AAC");
            m.advance_concert_audio().expect("hold");
            next += 1920;
            assert!(next < 495_000);
        }
        assert_eq!(next, 493_440);
        let (sealed, open) = m.audio_units();
        m.reconfigure_tracks(None, Some(aac()), SystemTime::UNIX_EPOCH)
            .expect("AAC-only");
        assert_eq!(m.audio_units(), (sealed + open as u64, 0));
        crate::playlist::RuleCheck::default()
            .check(&crate::playlist::media(&m, "p"))
            .expect("deadline playlist");
    }

    #[test]
    fn concert_clock_and_retention_survive_bounded_holds() {
        let pool = Arc::new(FragmentQuota::new(RETENTION_POOL_BYTES));
        let mut m =
            Muxer::new(MuxerConfig::default(), video(), Some(aac())).with_retention_pool(pool);
        m.enable_concert_audio();
        let now = SystemTime::UNIX_EPOCH;
        let mut rules = crate::playlist::RuleCheck::default();
        let mut retention = crate::playlist::RetentionCheck::default();
        let mut next = 0;
        for index in 0..1800 {
            let at = index * 3000;
            let hold = (418..510).contains(&index) || (985..1050).contains(&index);
            if hold {
                m.hold_next_gap();
            }
            while next <= at {
                m.push_audio(next, Bytes::from_static(b"aac")).expect("AAC");
                m.advance_concert_audio().expect("hold");
                next += 1920;
            }
            if !hold {
                m.push_video(at, at, index % 30 == 0, Bytes::from_static(b"v"), now)
                    .expect("video");
            }
            if m.has_content() {
                rules
                    .check(&crate::playlist::media(&m, "p"))
                    .expect("valid playlist");
                retention
                    .check(&m)
                    .expect("every listed part and availability window");
            }
        }
        assert_eq!(
            (
                m.breaks(),
                m.parts_released_early(),
                m.segments_released_early()
            ),
            (0, 0, 0)
        );
    }

    #[test]
    fn concert_preserves_aac_before_a_missing_frame_pes_or_segment_deadline() {
        let now = SystemTime::UNIX_EPOCH;
        for (rate, rate_index, skip) in [
            (48_000, 3, 1),
            (48_000, 3, 8),
            (48_000, 3, 0),
            (16_000, 8, 1),
        ] {
            let config = AacConfig {
                sample_rate: rate,
                sample_rate_index: rate_index,
                ..aac()
            };
            let mut m = Muxer::new(MuxerConfig::default(), video(), Some(config));
            m.enable_concert_audio();
            let mut rules = crate::playlist::RuleCheck::default();
            let mut next = 0;
            let step = 90_000 * AAC_FRAME / i64::from(rate);
            for i in 0..=70 {
                let at = i * 3000;
                while next < at {
                    m.push_audio(next, Bytes::from_static(b"aac"))
                        .expect("audio");
                    next += step;
                }
                m.push_video(at, at, i % 30 == 0, Bytes::from_static(b"v"), now)
                    .expect("video");
            }
            m.hold_next_gap();
            let mut skipped = false;
            while next < 720_000 {
                if !skipped && next >= 270_000 {
                    next += skip * step;
                    skipped = true;
                }
                if m.concert_fallback(next).is_some() {
                    let (sealed, open) = m.audio_units();
                    let prior = sealed + open as u64;
                    m.reconfigure_tracks(None, Some(config), now)
                        .expect("fallback");
                    assert_eq!(m.audio_units(), (prior, 0), "rate {rate}, skip {skip}");
                    break;
                }
                m.push_audio(next, Bytes::from_static(b"aac"))
                    .expect("audio");
                m.advance_concert_audio().expect("hold");
                rules
                    .check(&crate::playlist::media(&m, "p"))
                    .expect("valid intermediate cuts");
                next += step;
            }
            if rate == 48_000 {
                assert_eq!(m.tracks(), TrackSet::AudioOnly);
            } else {
                m.interrupt(now);
            }
            rules
                .check(&crate::playlist::media(&m, "p"))
                .expect("valid terminal cut");
        }
    }

    #[test]
    fn first_idr_one_tick_before_target_retains_its_actual_duration() {
        let mut m = Muxer::new(MuxerConfig::default(), video(), Some(aac()));
        let now = SystemTime::UNIX_EPOCH;
        let timing = PartTiming::new(m.cfg.part_min, &[3000]);
        let lead = timing.target - 1;
        let mut audio: VecDeque<_> = (0..lead)
            .step_by(1920)
            .map(|at| (at, Bytes::from_static(b"aac")))
            .collect();
        m.push_video(0, 0, true, Bytes::from_static(b"v"), now)
            .expect("IDR");
        m.prepend_after_loss(lead, &mut audio, now).expect("lead");
        let mut next = 1920 * ((lead + 1919) / 1920) - lead;
        for index in 1..=30 {
            let at = index * 3000;
            while next <= at {
                m.push_audio(next, Bytes::from_static(b"aac")).expect("AAC");
                next += 1920;
            }
            m.push_video(at, at, index == 30, Bytes::from_static(b"v"), now)
                .expect("video");
        }
        let (_, _, starts) = all_parts(&m)
            .iter()
            .find_map(|(_, part)| track_run(part, 1))
            .expect("IDR");
        assert_eq!(starts[0], lead as u64);
        assert_eq!(starts[1] - starts[0], 3000);
        crate::playlist::RuleCheck::default()
            .check(&crate::playlist::media(&m, "p"))
            .expect("legal parts");
    }

    fn feed_loss_gap_with_mode(damaged: i64, resume: i64, hold: bool, concert: bool) -> Muxer {
        let cfg = MuxerConfig {
            segment_count: 1000,
            ..MuxerConfig::default()
        };
        let mut m = Muxer::new(cfg, video(), Some(aac()));
        if concert {
            m.enable_concert_audio();
        }
        let mut rules = crate::playlist::RuleCheck::default();
        let mut next_audio = 0;
        for i in 0..900 {
            let dts = i * 3000;
            if concert && i == damaged && hold {
                m.hold_next_gap();
            }
            while next_audio <= dts {
                m.push_audio(next_audio, Bytes::from_static(b"aac"))
                    .expect("bounded test AAC");
                if concert && m.advance_concert_audio().expect("concert hold").part {
                    let pl = crate::playlist::media(&m, "p");
                    rules.check(&pl).expect("valid held part");
                }
                next_audio += 1920;
            }
            if i >= damaged && i < resume {
                continue;
            }
            if i == resume && hold {
                m.hold_next_gap();
            }
            m.push_video(
                dts,
                dts,
                i % 60 == 0,
                Bytes::from(vec![0u8; 100]),
                SystemTime::UNIX_EPOCH,
            )
            .expect("push");
            if m.has_content() {
                let pl = crate::playlist::media(&m, "p");
                if let Err(e) = rules.check(&pl) {
                    panic!("at frame {i}: {e}\n{pl}");
                }
            }
        }
        m
    }

    fn audio_frames(m: &Muxer) -> usize {
        all_parts(m)
            .iter()
            .filter_map(|(_, p)| track_run(p, AUDIO_TRACK))
            .map(|(_, _, starts)| starts.len())
            .sum()
    }

    #[test]
    fn opt_in_transport_hold_keeps_aac_in_target_sized_parts_without_a_codec_change() {
        let clean = feed_loss_gap(0, 0, false);
        let held = feed_loss_gap_with_mode(305, 420, true, true);
        assert_eq!(held.breaks(), 0);
        assert_eq!(held.target_duration(), 4);
        assert_eq!(held.part_target(), clean.part_target());
        assert_eq!(audio_frames(&held), audio_frames(&clean));
        let mut expected = None;
        let mut audio_only = 0;
        for (discontinuity, part) in all_parts(&held) {
            assert!(!discontinuity && part.recording_cut.is_none());
            let (base, duration, _) = track_run(&part, AUDIO_TRACK).expect("AAC");
            assert_eq!(expected.unwrap_or(base), base, "AAC decode clock");
            expected = Some(base + duration);
            if track_run(&part, VIDEO_TRACK).is_none() {
                audio_only += 1;
                assert_eq!(held.part_tracks(part.id), Some(TrackSet::AudioOnly));
                assert!(part.independent);
                assert!(ticks_of(part.duration) <= ticks_of(held.part_target()));
                assert!(duration * 90_000 / 48_000 <= ticks_of(held.part_target()));
            }
        }
        assert!(audio_only > 12);
    }

    /// Damage at frame 305 withholds video to the keyframe at 360, 1.83 s
    /// later. Held, the last good frame covers the gap, nothing breaks and
    /// every AAC frame is kept; broken, as before, the gap's audio is lost.
    #[test]
    fn a_loss_gap_holds_the_last_frame_and_keeps_its_audio() {
        let clean = feed_loss_gap(0, 0, false);
        let held = feed_loss_gap(305, 360, true);
        assert_eq!(held.breaks(), 0);
        assert!(
            all_parts(&held)
                .iter()
                .all(|(_, part)| part.recording_cut.is_none())
        );
        assert_eq!(assert_clean_timeline(&held), 0);
        assert_eq!(audio_frames(&held), audio_frames(&clean));

        let broken = feed_loss_gap(305, 360, false);
        assert_eq!(broken.breaks(), 1);
        assert_eq!(assert_clean_timeline(&broken), 1);
        let lost = audio_frames(&clean) - audio_frames(&broken);
        // 1.83 s of 48 kHz AAC is 86 frames.
        assert!((80..=90).contains(&lost), "{lost} AAC frames lost");
    }

    /// The keyframe at 360 was damaged too: resuming at 420 would run the
    /// segment from 300 past its limit, so the hold gives way to a break.
    #[test]
    fn a_loss_gap_past_the_segment_limit_still_breaks() {
        let m = feed_loss_gap(305, 420, true);
        assert_eq!(m.breaks(), 1);
        assert_eq!(check_timeline(&m, true), 1);
        let without_hold = feed_loss_gap(305, 420, false);
        assert!(audio_frames(&m) > audio_frames(&without_hold) + 145);
        let cuts: Vec<_> = all_parts(&m)
            .iter()
            .filter_map(|(discontinuity, part)| part.recording_cut.map(|cut| (*discontinuity, cut)))
            .collect();
        assert_eq!(cuts.len(), 1);
        assert!(cuts[0].0, "first sealed part of the resumed segment");
        let cut = cuts[0].1;
        let resume_input_pts = 420 * 3000;
        assert_eq!(
            cut.skipped,
            Some(ticks_to_duration(
                resume_input_pts - cut.pts_90khz as i64,
                VIDEO_TIMESCALE
            )),
        );
    }

    #[test]
    fn aac_tail_timing_keeps_a_picture_group_one_millisecond_short() {
        let now = SystemTime::UNIX_EPOCH;
        for (fps, rate, index, min, expected_ms) in [
            (30, 48_000, 3, 200, 234),
            (30, 44_100, 4, 200, 234),
            (30, 24_000, 6, 200, 234),
            (30, 22_050, 7, 200, 312),
            (30, 16_000, 8, 200, 430),
            (60, 48_000, 3, 100, 116),
            // Five 44.1 kHz frames exceed 116 ms. Just adding a
            // millisecond cuts a 99 ms picture group one frame late.
            (50, 44_100, 4, 100, 163),
            (60, 44_100, 4, 100, 155),
            // Here whole AAC frames exactly fill the old target, with
            // no rounding tick left for an audio-only epoch.
            (60, 32_000, 5, 50, 214),
            (60, 64_000, 2, 85, 116),
        ] {
            let cfg = MuxerConfig {
                part_min: Duration::from_millis(min),
                ..MuxerConfig::default()
            };
            let audio = AacConfig {
                sample_rate: rate,
                sample_rate_index: index,
                ..aac()
            };
            let mut m = Muxer::new(cfg, video(), Some(audio));
            let frame = 90_000 / fps;
            for i in 0..=fps {
                let dts = i * frame;
                m.push_video(dts, dts, i % fps == 0, Bytes::from_static(b"v"), now)
                    .expect("learn picture timing");
            }
            let timing = m.timing.expect("first segment");
            assert_eq!(timing.target_duration(), Duration::from_millis(expected_ms));
            assert_eq!(m.check_audio_part_timing(audio).expect("AAC fits"), timing);
            let count = (timing.cut + frame - 1) / frame;
            let span = count * frame - 90;
            assert!(span >= timing.cut && span + 90 <= timing.target);
            for i in 1..=count {
                let dts = 90_000 + i * frame - if i == count { 90 } else { 0 };
                let up = m
                    .push_video(dts, dts, false, Bytes::from_static(b"v"), now)
                    .expect("jittered picture");
                assert_eq!(up.part, i == count, "{fps} fps, {rate} Hz");
            }
            let p = &m.open_parts()[0];
            assert_eq!(ticks_of(p.duration), span as u64);
            assert_eq!(ticks_of(p.span), span as u64);
            assert_eq!(track_run(p, VIDEO_TRACK).expect("picture").1, span as u64);
        }
    }

    #[test]
    fn concert_finishes_a_late_first_audio_part_on_the_same_clock_as_live() {
        let now = SystemTime::UNIX_EPOCH;
        for lead in [1920, 2100] {
            for count in 10..=12 {
                for event in ["interrupt", "fallback", "late IDR"] {
                    let mut m = Muxer::new(MuxerConfig::default(), video(), Some(aac()));
                    m.enable_concert_audio();
                    for i in 0..=30 {
                        m.push_video(
                            i * 3000,
                            i * 3000,
                            i % 30 == 0,
                            Bytes::from_static(b"v"),
                            now,
                        )
                        .expect("picture");
                    }
                    m.hold_next_gap();
                    let first = 90_000 + ticks_of(m.part_target()) as i64 + lead;
                    for i in 0..count {
                        let dts = first + i * 1920;
                        assert_eq!(m.concert_fallback(dts), None);
                        m.push_audio(dts, Bytes::from_static(b"a")).expect("AAC");
                        m.advance_concert_audio().expect("real pause");
                    }
                    assert!(m.concert_pause);
                    let end = first + count * 1920;
                    let up = match event {
                        "interrupt" => m.interrupt(now),
                        "fallback" => {
                            assert_eq!(
                                m.concert_fallback(end + 1920),
                                Some(ConcertFallback::AudioGap)
                            );
                            m.reconfigure_tracks(None, Some(aac()), now)
                                .expect("AAC fallback")
                        }
                        _ => {
                            let at = end + BREAK_GAP + 1920;
                            assert!(!m.wait_for_concert_audio(at));
                            m.push_video(at, at, true, Bytes::from_static(b"idr"), now)
                                .expect("late IDR")
                        }
                    };
                    let seg = m.segment(LEADING_GAPS + 1).expect("sealed segment");
                    assert_eq!(m.audio_units(), (count as u64, 0), "{event}, lead {lead}");
                    assert_eq!(up.media_loss, event == "late IDR");
                    assert_eq!(ticks_of(seg.duration) + 90_000, end as u64);
                    let mut sample = (first * 48_000 / 90_000) as u64;
                    for (i, p) in seg.parts.iter().enumerate().skip(1) {
                        let (base, length, _) = track_run(p, AUDIO_TRACK).expect("audio");
                        assert_eq!(base, sample);
                        assert_eq!(ticks_of(p.duration), length * 90_000 / 48_000);
                        if i + 1 < seg.parts.len() {
                            assert!(length * 100_000 >= 85 * 48_000 * 234);
                        }
                        sample += length;
                    }
                    assert_eq!(sample, (end * 48_000 / 90_000) as u64);
                    crate::playlist::RuleCheck::default()
                        .check(&crate::playlist::media(&m, "p"))
                        .expect("valid late audio");
                }
            }
        }
    }

    #[test]
    fn a_refused_first_audio_only_part_reconnects_on_the_admitted_sample() {
        let now = SystemTime::UNIX_EPOCH;
        for (audio, samples, payload) in [
            (
                AudioConfig::Aac(AacConfig {
                    sample_rate: 44_100,
                    sample_rate_index: 4,
                    ..aac()
                }),
                1024,
                Bytes::from_static(b"a"),
            ),
            (
                AudioConfig::Opus(OpusConfig { channels: 2 }),
                960,
                Bytes::from(super::opus_tests::packet(960, true)),
            ),
        ] {
            let quota = Arc::new(FragmentQuota::new(64 * 1024));
            let mut m = Muxer::with_audio_config(
                MuxerConfig::default(),
                None,
                Some(audio),
                Some(quota.clone()),
            )
            .expect("init");
            let stamp = |k: i64| k * samples * 90_000 / i64::from(audio.sample_rate());
            let n = (1..=128)
                .find(|&k| {
                    m.push_audio_at(stamp(k - 1), payload.clone(), now)
                        .expect("sound")
                        .segment
                })
                .expect("first audio segment");
            let blocker = quota
                .try_acquire(64 * 1024 - quota.used())
                .expect("competing fragment");
            assert!((n..n + 32).any(|k| matches!(
                m.push_audio_at(stamp(k), payload.clone(), now),
                Err(MuxError::FragmentLimit)
            )));
            assert!(m.interrupt(now).media_loss);
            drop(blocker);
            m.resume_fragment_admission();
            m.push_audio_at(0, payload, now).expect("reconnect");
            assert!(!m.interrupt(now).media_loss);
            let seg = m.segment(LEADING_GAPS + 1).expect("resumed segment");
            let p = &seg.parts[0];
            let (base, length, _) = track_run(p, AUDIO_TRACK).expect("audio");
            assert_eq!(base, (n * samples) as u64);
            assert_eq!(length, samples as u64);
            assert_eq!(p.recording_cut.expect("cut").pts_90khz, stamp(n) as u64);
            drop((seg, m));
            assert_eq!(quota.used(), 0);
        }
    }

    #[test]
    fn a_refused_first_part_or_clock_break_keeps_the_previous_segments_sound() {
        let now = SystemTime::UNIX_EPOCH;
        for (audio, step, payload) in [
            (AudioConfig::Aac(aac()), 1920, Bytes::from_static(b"a")),
            (
                AudioConfig::Opus(OpusConfig { channels: 2 }),
                5400,
                Bytes::from(super::opus_tests::packet(2880, true)),
            ),
        ] {
            for event in ["part", "init", "clock"] {
                let quota = Arc::new(FragmentQuota::new(64 * 1024));
                let mut m = Muxer::with_audio_config(
                    MuxerConfig::default(),
                    Some(video()),
                    Some(audio),
                    Some(quota.clone()),
                )
                .expect("init");
                let mut next = 0;
                for i in 0..30 {
                    let at = i * 3000;
                    m.push_video(at, at, i == 0, Bytes::from_static(b"v"), now)
                        .expect("picture");
                    if i == 0 {
                        m.prepare_startup_audio(now);
                    }
                    // Audio arrives one unit ahead of the keyframe, so
                    // the accepted final unit crosses the segment cut.
                    while next <= at + 3000 + step {
                        m.push_audio(next, payload.clone()).expect("audio");
                        next += step;
                    }
                }
                m.push_video(90_000, 90_000, true, Bytes::from_static(b"idr"), now)
                    .expect("rotate");
                let segment = m.segment(LEADING_GAPS).expect("first GOP");
                let (start, len, _) =
                    track_run(segment.parts.last().expect("picture"), AUDIO_TRACK)
                        .expect("sound at cut");
                let end = start + len;
                assert!(end > 48_000);
                let resume = if event == "clock" {
                    m.push_video(270_000, 270_000, true, Bytes::from_static(b"idr"), now)
                        .expect("break");
                    270_000
                } else {
                    let blocker = quota
                        .try_acquire(64 * 1024 - quota.used())
                        .expect("competing fragment");
                    if event == "init" {
                        assert!(matches!(
                            m.reconfigure_tracks(Some(video()), None, now),
                            Err(MuxError::FragmentLimit)
                        ));
                    } else {
                        for i in 31..36 {
                            m.push_video(i * 3000, i * 3000, false, Bytes::from_static(b"v"), now)
                                .expect("picture");
                        }
                        assert!(matches!(
                            m.push_video(108_000, 108_000, false, Bytes::from_static(b"v"), now),
                            Err(MuxError::FragmentLimit)
                        ));
                    }
                    assert!(m.interrupt(now).media_loss);
                    drop(blocker);
                    m.resume_fragment_admission();
                    m.push_video(0, 0, true, Bytes::from_static(b"idr"), now)
                        .expect("reconnect");
                    0
                };
                for i in 0..2 {
                    m.push_audio(resume + i * step, payload.clone())
                        .expect("new audio");
                }
                assert!(!m.interrupt(now).media_loss);
                let seg = m.segment(LEADING_GAPS + 1).expect("second GOP");
                let p = &seg.parts[0];
                let (base, _, samples) = track_run(p, AUDIO_TRACK).expect("next audio");
                assert_eq!(base, end, "{event}, {audio:?}");
                assert_eq!(samples.len(), 2);
                assert_eq!(
                    p.recording_cut.expect("cut").pts_90khz,
                    end * 90_000 / 48_000
                );
                drop((segment, seg, m));
                assert_eq!(quota.used(), 0);
            }
        }
    }

    #[test]
    fn a_refused_first_aac_tail_cannot_rewind_the_recorded_straddler() {
        let now = SystemTime::UNIX_EPOCH;
        // Also cover an already published short target inherited after a
        // change of audio rate. It cannot be enlarged on reconnect.
        for (fps, rate, index, pictures, target_ms, split, missing) in [
            (30, 24_000, 6, 36, 234, 29, None),
            (30, 48_000, 3, 36, 234, 58, Some(57)),
            (60, 48_000, 3, 132, 116, 104, None),
            (60, 44_100, 4, 102, 117, 74, None),
        ] {
            let audio = AacConfig {
                sample_rate: rate,
                sample_rate_index: index,
                ..aac()
            };
            let stamp = |k: u64| (k * 1024 * 90_000).div_ceil(u64::from(rate));
            let target = target_ms * 90;
            for reconnect in [true, false] {
                let quota = Arc::new(FragmentQuota::new(64 * 1024));
                let mut m = Muxer::with_fragment_quota(
                    MuxerConfig::default(),
                    Some(video()),
                    Some(audio),
                    quota.clone(),
                )
                .expect("init");
                m.timing = Some(PartTiming {
                    target,
                    cut: (target * 85 + 99) / 100,
                });
                let mut i = 0;
                for k in 0..split + 16 {
                    while i < pictures && i * 90_000 / fps <= stamp(k) as i64 {
                        let at = i * 90_000 / fps;
                        m.push_video(at, at, i % fps == 0, Bytes::from_static(b"v"), now)
                            .expect("video frame");
                        if i == 0 {
                            m.prepare_startup_audio(now);
                        }
                        i += 1;
                    }
                    if missing == Some(k) {
                        continue;
                    }
                    let data = if k == split {
                        Bytes::from(vec![0; 64 * 1024])
                    } else {
                        Bytes::from_static(b"a")
                    };
                    m.push_audio(stamp(k) as i64, data).expect("AAC");
                }
                m.hold_next_gap();
                if !reconnect {
                    assert!(matches!(
                        m.push_video(450_000, 450_000, true, Bytes::from_static(b"idr"), now),
                        Err(MuxError::FragmentLimit)
                    ));
                }
                let lost = m.interrupt(now);
                assert!(lost.segment && lost.media_loss && m.fragment_refused);
                assert_eq!(m.audio_units(), (split - u64::from(missing.is_some()), 0));
                let gop = ((pictures - 1) / fps) as u64;
                let segment = m.segment(LEADING_GAPS + gop).expect("held segment");
                let picture = segment.parts.last().expect("last sealed part");
                let (start, samples, _) = track_run(picture, AUDIO_TRACK).expect("AAC");
                assert_eq!(start + samples, split * 1024);
                let end = stamp(split);
                assert!(end > ticks_of(segment.duration) + gop * 90_000);
                m.resume_fragment_admission();
                m.push_video(0, 0, true, Bytes::from_static(b"idr"), now)
                    .expect("reconnect");
                m.push_audio(0, Bytes::from_static(b"resumed"))
                    .expect("AAC");
                assert!(!m.interrupt(now).media_loss);
                let resumed = m.segment(LEADING_GAPS + gop + 1).expect("resumed segment");
                let part = &resumed.parts[0];
                let (base, _, _) = track_run(part, AUDIO_TRACK).expect("resumed AAC");
                assert_eq!(base, start + samples, "{fps} fps, {rate} Hz");
                assert_eq!(part.recording_cut.expect("cut").pts_90khz, end);
                crate::playlist::RuleCheck::default()
                    .check(&crate::playlist::media(&m, "p"))
                    .expect("legal after refusal");
                drop((segment, resumed, m));
                assert_eq!(quota.used(), 0);
            }
        }
    }

    #[test]
    fn a_transport_straddler_needs_a_sealable_successor_before_resume() {
        let now = SystemTime::UNIX_EPOCH;
        let audio = AacConfig {
            sample_rate: 24_000,
            sample_rate_index: 6,
            ..aac()
        };
        // No successor, excessive lead, and an interrupted first tail unit.
        for extra in [&[][..], &[30], &[29, 31]] {
            let mut m = Muxer::new(MuxerConfig::default(), video(), Some(audio));
            for i in 0..36 {
                let dts = i * 3000;
                m.push_video(dts, dts, i % 30 == 0, Bytes::from_static(b"v"), now)
                    .expect("video frame");
            }
            for k in [27, 28].iter().chain(extra) {
                m.push_audio(k * 3840, Bytes::from_static(b"aac"))
                    .expect("AAC unit");
            }
            m.hold_next_gap();
            assert!(m.interrupt(now).media_loss);
            assert_eq!(m.audio_units(), (1, 0));
            let segment = m.segment(LEADING_GAPS + 1).expect("final picture");
            let (start, samples, _) = track_run(
                segment.parts.last().expect("last picture part"),
                AUDIO_TRACK,
            )
            .expect("retained AAC");
            assert_eq!(start + samples, 28 * 1024);
            assert_eq!(m.rebase_to.expect("next connection").end, 111_060);
        }
    }

    #[test]
    fn terminal_transport_cut_never_leaves_a_short_picture_part_inside_a_segment() {
        let now = SystemTime::UNIX_EPOCH;
        for (at, keep) in [(312_990, 1), (313_005, 0)] {
            let mut m = Muxer::new(MuxerConfig::default(), video(), Some(aac()));
            for i in 0..=103 {
                m.push_video(
                    i * 3000,
                    i * 3000,
                    i == 0 || i == 30,
                    Bytes::from_static(b"v"),
                    now,
                )
                .expect("video");
            }
            assert_eq!(m.part.as_ref().expect("open").start_dts, 306_000);
            // At the segment deadline the first AU either fits exactly
            // or exceeds the available space. The next one never fits.
            for pts in [at, at + 1920] {
                m.push_audio(pts, Bytes::from_static(b"aac")).expect("AAC");
            }
            m.hold_next_gap();
            let update = m.interrupt(now);
            assert!(update.segment && update.media_loss);
            assert_eq!(m.audio_units(), (keep, 0));
            crate::playlist::RuleCheck::default()
                .check(&crate::playlist::media(&m, "p"))
                .expect("no short interior picture part");
            let segment = m.segment(LEADING_GAPS + 1).expect("held segment");
            assert_eq!(ticks_of(segment.duration), 224_910);
            let last = segment.parts.last().expect("held part");
            assert!(track_run(last, VIDEO_TRACK).is_some());
        }
    }

    #[test]
    fn a_single_tick_of_audio_beyond_the_part_limit_has_a_recordable_tail() {
        let now = SystemTime::UNIX_EPOCH;
        let config = AacConfig {
            sample_rate: 44_100,
            sample_rate_index: 4,
            ..aac()
        };
        let cfg = MuxerConfig {
            part_min: Duration::from_millis(196),
            ..MuxerConfig::default()
        };
        let mut m = Muxer::new(cfg, video(), Some(config));
        // Learn a 229 ms target and switch to 30 fps at the second IDR.
        for i in 0..54 {
            let dts = if i < 30 { i * 2940 } else { i * 3000 };
            m.push_video(dts, dts, i == 0 || i == 30, Bytes::from_static(b"v"), now)
                .expect("video");
        }
        let limit = m.part.as_ref().expect("open").start_dts + m.timing.expect("timing").target;
        assert_eq!(limit, 164_610);
        let pts = m.audio_ticks_up(79_635).expect("AAC timestamp");
        m.push_audio(pts, Bytes::from_static(b"aac")).expect("AAC");
        let update = m.finish_with_aac(now);
        assert!(update.segment && !update.media_loss);
        let segment = m.segment(LEADING_GAPS + 1).expect("sealed segment");
        assert_eq!(ticks_of(segment.duration) + 90_000, 164_611);
        let tail = segment.parts.last().expect("real AAC tail");
        assert!(tail.independent);
        assert_eq!(m.part_tracks(tail.id), Some(TrackSet::AudioOnly));
        let (base, length, _) = track_run(tail, AUDIO_TRACK).expect("AAC");
        assert_eq!((base, length), (79_635, 1024));
        fmp4::rebase_part_for_file_timed(&tail.data, Some(44_100), &mut None)
            .expect("recordable tail");
    }

    #[test]
    fn a_damaged_44100_tail_resumes_after_the_last_complete_sample() {
        let now = SystemTime::UNIX_EPOCH;
        let config = AacConfig {
            sample_rate: 44_100,
            sample_rate_index: 4,
            ..aac()
        };
        let mut m = Muxer::new(MuxerConfig::default(), video(), Some(config));
        for i in 0..54 {
            m.push_video(
                i * 3000,
                i * 3000,
                i == 0 || i == 30,
                Bytes::from_static(b"v"),
                now,
            )
            .expect("video");
        }
        // The ninth complete unit ends at 181728.57 ticks. The next
        // timestamp is known, but the following unit is not continuous.
        for sample in (79_831..=89_047).step_by(1024).chain([91_095]) {
            let pts = m.audio_ticks_up(sample).expect("AAC timestamp");
            m.push_audio(pts, Bytes::from_static(b"aac")).expect("AAC");
        }
        m.hold_next_gap();
        let update = m.interrupt(now);
        assert!(update.segment && update.media_loss);
        assert_eq!(m.audio_units(), (9, 0));
        let segment = m.segment(LEADING_GAPS + 1).expect("held segment");
        let tail = segment.parts.last().expect("AAC tail");
        let (base, length, _) = track_run(tail, AUDIO_TRACK).expect("audio");
        assert_eq!(base + length, 89_047);
        assert!(tail.independent);
        assert_eq!(ticks_of(segment.duration) + 90_000, 181_729);
        m.push_video(0, 0, true, Bytes::from_static(b"v"), now)
            .expect("resume");
        m.push_audio(0, Bytes::from_static(b"aac"))
            .expect("resumed AAC");
        assert!(!m.interrupt(now).media_loss);
        let segment = m.segment(LEADING_GAPS + 2).expect("resumed segment");
        assert_eq!(
            track_run(&segment.parts[0], AUDIO_TRACK).expect("AAC").0,
            89_047
        );
    }

    #[test]
    fn terminal_transport_loss_seals_consecutive_aac_within_the_segment_limit() {
        for (count, expected, lost) in [(48, 48, false), (300, 155, true)] {
            let mut m = Muxer::new(MuxerConfig::default(), video(), Some(aac()));
            feed(&mut m, 0..66, 60);
            let start = 102 * 1920;
            for i in 0..count {
                m.push_audio(start + i * 1920, Bytes::from_static(b"aac"))
                    .expect("AAC");
            }
            let (sealed, staged) = m.audio_units();
            let before = sealed + staged as u64 - count as u64;
            m.hold_next_gap();
            let update = m.interrupt(SystemTime::UNIX_EPOCH);
            assert_eq!(update.media_loss, lost);
            assert!(update.segment);
            assert_eq!(m.audio_units(), (before + expected, 0));
            let playlist = crate::playlist::media(&m, "p");
            crate::playlist::RuleCheck::default()
                .check(&playlist)
                .expect("legal playlist");
        }
    }

    /// The hold covers only the next frame: a later jump still breaks, and
    /// a hold never freezes time across a jump back.
    #[test]
    fn a_loss_gap_hold_is_spent_on_the_next_frame() {
        let mut m = Muxer::new(MuxerConfig::default(), video(), Some(aac()));
        feed(&mut m, 0..300, 60);
        m.hold_next_gap();
        feed(&mut m, 300..301, 60);
        m.push_video(
            360 * 3000,
            360 * 3000,
            true,
            Bytes::from(vec![0u8; 100]),
            SystemTime::UNIX_EPOCH,
        )
        .expect("push");
        assert_eq!(m.breaks(), 1);

        let mut m = Muxer::new(MuxerConfig::default(), video(), Some(aac()));
        feed(&mut m, 0..300, 60);
        m.hold_next_gap();
        m.push_video(
            0,
            0,
            true,
            Bytes::from(vec![0u8; 100]),
            SystemTime::UNIX_EPOCH,
        )
        .expect("push");
        assert_eq!(m.breaks(), 1);
    }
}

#[cfg(test)]
#[path = "audio_resource_tests.rs"]
mod audio_resource_tests;

#[cfg(test)]
#[path = "opus_tests.rs"]
pub(crate) mod opus_tests;

#[cfg(test)]
#[path = "video_resource_tests.rs"]
mod video_resource_tests;
