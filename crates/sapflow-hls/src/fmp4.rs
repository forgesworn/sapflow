//! Fragmented MP4: the init segment and one `moof` + `mdat` per part.
//!
//! Track 1 is optional H.264 video at 90 kHz. Track 2 is optional AAC
//! at its sample rate or Opus at 48 kHz.

use crate::codec::{AacConfig, AudioConfig, H264Config, VideoConfig};
use crate::fmp4_kit as kit;
use crate::muxer::SegmentData;
use crate::recording_programme::ProgrammeRecordingPresentation;
use crate::recording_timing::{MOVIE_TIMESCALE, RecordingPresentation, TimingError};
use bytes::Bytes;

/// `track_ID` of the video track.
pub const VIDEO_TRACK: u32 = kit::Track::Video as u32;
/// `track_ID` of the audio track.
pub const AUDIO_TRACK: u32 = kit::Track::Audio as u32;
/// Ticks per second on the video track: 90 kHz, the MPEG-TS clock.
pub const VIDEO_TIMESCALE: u32 = 90_000;
/// Largest generated fragment accepted by [`rebase_part_for_file`]. Recording
/// admission can apply this same limit before retaining a fragment for writing.
pub const MAX_FILE_FRAGMENT_BYTES: usize = 64 * 1024 * 1024;

/// One encoded frame, ready to place in a part.
#[derive(Debug, Clone)]
pub struct Sample {
    /// Duration in the track's timescale.
    pub duration: u32,
    /// Composition offset (PTS - DTS) in the track's timescale.
    pub cts: i32,
    /// Whether this is a sync sample (a keyframe).
    pub sync: bool,
    /// The coded sample: length-prefixed NAL units for video, one raw AAC frame
    /// or one Opus packet for audio.
    pub data: Bytes,
}

/// A track's samples within one part.
#[derive(Debug, Clone)]
pub struct TrackRun<'a> {
    /// The `track_ID` the samples belong to ([`VIDEO_TRACK`] or
    /// [`AUDIO_TRACK`]).
    pub track_id: u32,
    /// Decode time of the first sample, in the track's timescale.
    pub base_time: u64,
    /// The samples, in decode order.
    pub samples: &'a [Sample],
}

/// Builds `ftyp` + `moov` for the given tracks.
pub fn init_segment(video: &H264Config, audio: Option<&AacConfig>) -> Bytes {
    init(Some(video), aac(audio).as_ref(), None)
}

fn aac(audio: Option<&AacConfig>) -> Option<AudioConfig> {
    audio.copied().map(AudioConfig::Aac)
}

/// The init segment for a recording file, carrying its total duration
/// (`mvhd` and `mehd`) so a browser shows the right length. The encoding is
/// the same size whatever the duration, so a recorder can write it with
/// zero first and overwrite it in place when the show ends.
pub fn init_segment_for_file(
    video: &H264Config,
    audio: Option<&AacConfig>,
    duration: std::time::Duration,
) -> Bytes {
    init(
        Some(video),
        aac(audio).as_ref(),
        Some(duration.as_millis() as u64),
    )
}

/// Recording init for video, audio or both. An empty track set is refused.
/// Initial and final duration headers have equal size and can be rewritten in place.
pub fn init_segment_for_tracks(
    video: Option<&H264Config>,
    audio: Option<&AacConfig>,
    duration: std::time::Duration,
) -> Option<Bytes> {
    init_segment_for_audio_tracks(video, aac(audio).as_ref(), duration)
}

/// [`init_segment_for_tracks`] for either audio codec: AAC, or Opus with an
/// `Opus` sample entry and `dOps` box at a 48 kHz timescale. An empty track
/// set, or an Opus configuration that is not mono or stereo, is refused.
pub fn init_segment_for_audio_tracks(
    video: Option<&H264Config>,
    audio: Option<&AudioConfig>,
    duration: std::time::Duration,
) -> Option<Bytes> {
    let video = video.cloned().map(VideoConfig::H264);
    init_segment_for_configs(video.as_ref(), audio, duration)
}

/// [`init_segment_for_tracks`] for AVC, HEVC (`hvc1`) or AV1 (`av01`) video
/// paired with AAC or Opus audio.
pub fn init_segment_for_configs(
    video: Option<&VideoConfig>,
    audio: Option<&AudioConfig>,
    duration: std::time::Duration,
) -> Option<Bytes> {
    if (video.is_none() && audio.is_none())
        || audio
            .and_then(AudioConfig::opus)
            .is_some_and(|o| !o.is_supported())
    {
        return None;
    }
    let duration_ms = u64::try_from(duration.as_millis()).ok()?;
    let bytes = Bytes::from(init_buffer_configs(video, audio, Some(duration_ms)));
    (!bytes.is_empty()).then_some(bytes)
}

/// Explicit native-AAC recording header. Streaming and legacy defaults are unchanged.
/// The layout has fixed-width duration/edit sections from its first output.
pub fn init_segment_for_native_recording(
    video: Option<&H264Config>,
    audio: &AacConfig,
    presentation: &RecordingPresentation,
) -> Result<Bytes, TimingError> {
    presentation.validate()?;
    if audio.audio_specific_config() != [0x11, 0x88]
        || video.is_some() != presentation.video_start.is_some()
    {
        return Err(TimingError::Unsupported);
    }
    let video_edit = presentation
        .video_start
        .zip(presentation.video_end)
        .map(|(start, end)| -> Result<_, TimingError> {
            Ok(kit::Edit {
                delay: movie_ticks(start, VIDEO_TIMESCALE)?,
                media_time: start,
                duration: movie_ticks(
                    end.checked_sub(start).ok_or(TimingError::Inconsistent)?,
                    VIDEO_TIMESCALE,
                )?,
            })
        })
        .transpose()?;
    write_init(
        video,
        Some(&AudioConfig::Aac(*audio)),
        kit::Presentation::Edited {
            audio: kit::Edit {
                delay: movie_ticks(presentation.audio_start, 48_000)?,
                media_time: presentation
                    .audio_start
                    .checked_add(u64::from(presentation.leading_frames))
                    .ok_or(TimingError::Overflow)?,
                duration: movie_ticks(presentation.valid_audio_frames(), 48_000)?,
            },
            video: video_edit,
        },
    )
    .map(Bytes::from)
}

/// Audio-only programme header with independent original media and movie origins.
/// Checked scalar window geometry is not native EOF, file or source authority.
/// Original fragment timestamps/payloads are never rewritten by this function.
/// Legacy native-recording headers retain their existing public semantics.
pub fn init_segment_for_programme_recording(
    audio: &AacConfig,
    presentation: &ProgrammeRecordingPresentation,
) -> Result<Bytes, TimingError> {
    if audio.audio_specific_config() != [0x11, 0x88] {
        return Err(TimingError::Unsupported);
    }
    presentation.movie_extent()?;
    write_init(
        None,
        Some(&AudioConfig::Aac(*audio)),
        kit::Presentation::Edited {
            audio: kit::Edit {
                delay: presentation.movie_delay_ticks(),
                media_time: presentation.media_time(),
                duration: movie_ticks(presentation.presented_frames(), 48_000)?,
            },
            video: None,
        },
    )
    .map(Bytes::from)
}

const _: () = assert!(MOVIE_TIMESCALE == kit::EDIT_TIMESCALE);

// The two native clocks divide the movie clock exactly.
fn movie_ticks(ticks: u64, rate: u32) -> Result<u64, TimingError> {
    ticks
        .checked_mul(u64::from(MOVIE_TIMESCALE / rate))
        .ok_or(TimingError::Overflow)
}

fn init(
    video: Option<&H264Config>,
    audio: Option<&AudioConfig>,
    duration_ms: Option<u64>,
) -> Bytes {
    Bytes::from(init_buffer(video, audio, duration_ms))
}

#[cfg(test)]
fn init_buffer(
    video: Option<&H264Config>,
    audio: Option<&AudioConfig>,
    duration_ms: Option<u64>,
) -> Vec<u8> {
    let video = video.cloned().map(VideoConfig::H264);
    init_buffer_configs(video.as_ref(), audio, duration_ms)
}

#[cfg(not(test))]
fn init_buffer(
    video: Option<&H264Config>,
    audio: Option<&AudioConfig>,
    duration_ms: Option<u64>,
) -> Vec<u8> {
    let video = video.cloned().map(VideoConfig::H264);
    init_buffer_configs(video.as_ref(), audio, duration_ms)
}

#[cfg(test)]
pub(crate) fn init_with_quota(
    video: Option<&H264Config>,
    audio: Option<&AudioConfig>,
    duration_ms: Option<u64>,
    quota: Option<&std::sync::Arc<sapflow_core::fragment::FragmentQuota>>,
) -> Result<Bytes, sapflow_core::fragment::FragmentLimit> {
    let video = video.cloned().map(VideoConfig::H264);
    crate::fragment::retain(
        init_buffer_configs(video.as_ref(), audio, duration_ms),
        quota,
    )
}

/// Builds an init segment for AVC, HEVC or AV1 video paired with AAC or Opus,
/// charging the returned buffer against `quota`.
pub(crate) fn init_charged_configs(
    video: Option<&VideoConfig>,
    audio: Option<&AudioConfig>,
    duration_ms: Option<u64>,
    quota: Option<&std::sync::Arc<sapflow_core::fragment::FragmentQuota>>,
) -> Result<
    (Bytes, Option<std::sync::Arc<crate::fragment::Charge>>),
    sapflow_core::fragment::FragmentLimit,
> {
    crate::fragment::retain_charged(init_buffer_configs(video, audio, duration_ms), quota)
}

fn init_buffer_configs(
    video: Option<&VideoConfig>,
    audio: Option<&AudioConfig>,
    duration_ms: Option<u64>,
) -> Vec<u8> {
    let presentation = match duration_ms {
        Some(duration_ms) => kit::Presentation::Recording { duration_ms },
        None => kit::Presentation::Live,
    };
    write_init_configs(video, audio, presentation).unwrap_or_default()
}

fn write_init(
    video: Option<&H264Config>,
    audio: Option<&AudioConfig>,
    presentation: kit::Presentation,
) -> Result<Vec<u8>, TimingError> {
    let video = video.cloned().map(VideoConfig::H264);
    write_init_configs(video.as_ref(), audio, presentation)
}

fn write_init_configs(
    video: Option<&VideoConfig>,
    audio: Option<&AudioConfig>,
    presentation: kit::Presentation,
) -> Result<Vec<u8>, TimingError> {
    let video = video.map(|v| match v {
        VideoConfig::H264(h) => kit::VideoConfig::Avc(kit::Avc {
            width: h.width,
            height: h.height,
            sps: &h.sps,
            pps: &h.pps,
        }),
        VideoConfig::Hevc(h) => kit::VideoConfig::Hevc(kit::Hevc {
            sample_entry: kit::HevcSampleEntry::Hvc1,
            width: h.width,
            height: h.height,
            hvcc: &h.hvcc,
        }),
        VideoConfig::Av1(a) => kit::VideoConfig::Av1(kit::Av1 {
            width: a.width,
            height: a.height,
            av1c: &a.av1c,
        }),
    });
    let audio = match audio {
        Some(AudioConfig::Opus(o)) => Some(kit::AudioConfig::Opus {
            channels: o.channels,
        }),
        Some(AudioConfig::Aac(a)) => {
            let config = kit::Aac::from_indexed(a.object_type, a.sample_rate_index, a.channels)
                .map_err(|_| TimingError::Unsupported)?;
            if config.sample_rate() != a.sample_rate {
                return Err(TimingError::Unsupported);
            }
            Some(kit::AudioConfig::Aac(config))
        }
        None => None,
    };
    kit::Init::with_tracks(video, audio, presentation)
        .and_then(|init| init.to_vec())
        .map_err(|error| match error {
            kit::Error::Overflow => TimingError::Overflow,
            kit::Error::Timing => TimingError::Inconsistent,
            _ => TimingError::Unsupported,
        })
}

/// Builds one `moof` + `mdat` holding every run, in order.
/// Accepts at most one non-empty run per declared track. An empty part
/// retains its sequence header. Unknown or repeated active tracks and
/// unrepresentable layouts return empty bytes. Each payload is copied once.
pub fn encode_part(sequence_number: u32, runs: &[TrackRun<'_>]) -> Bytes {
    encode_part_inner(sequence_number, runs, false, None)
}

/// Same original media runs, adding only recording roll-group references.
/// The native and independent decoder proof for this grouping is a separate gate.
pub fn encode_native_recording_part(sequence_number: u32, runs: &[TrackRun<'_>]) -> Bytes {
    encode_part_inner(sequence_number, runs, true, None)
}

/// Native COMPLETE EOF only: shorten the final container entry, never the shared sample.
/// Unknown EOF and every interior generation retain their original 1024-frame cadence.
pub fn encode_native_recording_part_with_final_audio_duration(
    sequence_number: u32,
    runs: &[TrackRun<'_>],
    final_audio_duration: u32,
) -> Bytes {
    let mut audio = runs.iter().filter(|r| r.track_id == AUDIO_TRACK);
    let Some(track) = audio.next() else {
        return Bytes::new();
    };
    if !(1..=1024).contains(&final_audio_duration)
        || audio.next().is_some()
        || track.samples.last().is_none_or(|s| s.duration != 1024)
    {
        return Bytes::new();
    }
    encode_part_inner(sequence_number, runs, true, Some(final_audio_duration))
}

fn encode_part_inner(
    sequence_number: u32,
    runs: &[TrackRun<'_>],
    native_recording: bool,
    final_audio_duration: Option<u32>,
) -> Bytes {
    Bytes::from(encode_part_buffer(
        sequence_number,
        runs,
        native_recording,
        final_audio_duration,
    ))
}

#[cfg(test)]
pub(crate) fn encode_part_with_quota(
    sequence_number: u32,
    runs: &[TrackRun<'_>],
    quota: Option<&std::sync::Arc<sapflow_core::fragment::FragmentQuota>>,
) -> Result<Bytes, sapflow_core::fragment::FragmentLimit> {
    encode_part_charged(sequence_number, runs, quota).map(|(bytes, _)| bytes)
}

/// Encodes a part, as `encode_part_with_quota` does, with its allocation's charge.
pub(crate) fn encode_part_charged(
    sequence_number: u32,
    runs: &[TrackRun<'_>],
    quota: Option<&std::sync::Arc<sapflow_core::fragment::FragmentQuota>>,
) -> Result<
    (Bytes, Option<std::sync::Arc<crate::fragment::Charge>>),
    sapflow_core::fragment::FragmentLimit,
> {
    crate::fragment::retain_charged(
        encode_part_buffer(sequence_number, runs, false, None),
        quota,
    )
}

fn encode_part_buffer(
    sequence_number: u32,
    runs: &[TrackRun<'_>],
    native_recording: bool,
    final_audio_duration: Option<u32>,
) -> Vec<u8> {
    let mode = if native_recording {
        kit::AudioMode::Roll {
            final_duration: final_audio_duration,
        }
    } else {
        kit::AudioMode::Standard
    };
    write_contiguous(sequence_number, runs, mode).unwrap_or_default()
}

/// Maximum buffers per live part, including the MP4 header. A transport
/// can reserve this many scatter/gather slots plus its own framing.
pub const MAX_LIVE_PART_CHUNKS: usize = 23;

/// Seal a live part, taking ownership of both tracks in decode order.
/// Large mixed parts keep their original buffers until the last viewer or
/// recording releases them. Supply compact payloads, since a small slice can
/// otherwise retain a much larger allocation. Tiny or highly fragmented parts
/// use one contiguous allocation. Invalid layouts yield an empty body.
pub fn encode_live_part(
    sequence: u32,
    video_base: u64,
    video: Vec<Sample>,
    audio_base: u64,
    audio: Vec<Sample>,
) -> SegmentData {
    let v = video.as_slice();
    let a = audio.as_slice();
    const MIN_BYTES: usize = 16 * 1024;
    let count = v.len() + a.len();
    if v.is_empty() || a.is_empty() || count >= MAX_LIVE_PART_CHUNKS {
        let runs = [
            TrackRun {
                track_id: VIDEO_TRACK,
                base_time: video_base,
                samples: v,
            },
            TrackRun {
                track_id: AUDIO_TRACK,
                base_time: audio_base,
                samples: a,
            },
        ];
        return encode_part(sequence, &runs).into();
    }
    let Ok((mut bytes, len)) =
        kit::mixed_header(sequence, video_base, v, audio_base, a, sample_view)
    else {
        return Bytes::new().into();
    };
    let samples = video.into_iter().chain(audio).map(|s| s.data);
    if len < MIN_BYTES {
        if bytes.try_reserve_exact(len - bytes.len()).is_err() {
            return Bytes::new().into();
        }
        for payload in samples {
            bytes.extend_from_slice(&payload);
        }
        return Bytes::from(bytes).into();
    }
    SegmentData::from_fragment(len, std::iter::once(Bytes::from(bytes)).chain(samples))
}

fn write_contiguous(sequence: u32, runs: &[TrackRun<'_>], mode: kit::AudioMode) -> Option<Vec<u8>> {
    let mut active = runs.iter().filter(|run| !run.samples.is_empty());
    let Some(first) = active.next() else {
        return kit::Fragment::empty(sequence).to_vec().ok();
    };
    let second = active.next();
    if active.next().is_some() || second.is_some_and(|r| r.track_id == first.track_id) {
        return None;
    }
    // A typical 200 ms part contains six video frames and ten AAC units.
    // Borrow the Bytes in place. Only larger parts need heap space for descriptors.
    let count = first
        .samples
        .len()
        .checked_add(second.map_or(0, |r| r.samples.len()))?;
    const BLANK: kit::Sample<'static> = kit::Sample {
        duration: 0,
        cts: 0,
        sync: false,
        data: &[],
    };
    let mut inline = [BLANK; 32];
    let mut spill = Vec::new();
    let samples = if count <= inline.len() {
        &mut inline[..count]
    } else {
        spill.try_reserve_exact(count).ok()?;
        spill.resize(count, BLANK);
        spill.as_mut_slice()
    };
    let (left, right) = samples.split_at_mut(first.samples.len());
    let a = borrow_run(first, left)?;
    let mut tracks = [a; 2];
    let tracks = if let Some(run) = second {
        tracks[1] = borrow_run(run, right)?;
        &tracks[..]
    } else {
        &tracks[..1]
    };
    kit::Fragment::new(sequence, tracks, mode)
        .ok()?
        .to_vec()
        .ok()
}

fn sample_view(s: &Sample) -> kit::Sample<'_> {
    kit::Sample {
        duration: s.duration,
        cts: s.cts,
        sync: s.sync,
        data: &s.data,
    }
}

fn borrow_run<'a>(
    run: &TrackRun<'a>,
    output: &'a mut [kit::Sample<'a>],
) -> Option<kit::TrackRun<'a>> {
    let track = match run.track_id {
        VIDEO_TRACK => kit::Track::Video,
        AUDIO_TRACK => kit::Track::Audio,
        _ => return None,
    };
    for (s, slot) in run.samples.iter().zip(output.iter_mut()) {
        *slot = sample_view(s);
    }
    Some(kit::TrackRun {
        track,
        base_time: run.base_time,
        samples: output,
    })
}

/// Shared rational origin for a standalone recording. Each track subtracts
/// this same time, rounded down in its own timescale; A/V offsets survive.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct FileTimeBase {
    ticks: u64,
    timescale: u32,
}

impl FileTimeBase {
    /// Maps a muxer presentation timestamp onto the standalone MP4 clock.
    pub fn recording_offset_90khz(self, timestamp: u64) -> Option<std::time::Duration> {
        let origin = u64::try_from(
            u128::from(self.ticks) * u128::from(VIDEO_TIMESCALE) / u128::from(self.timescale),
        )
        .ok()?;
        media_end(timestamp.checked_sub(origin)?, 0, VIDEO_TIMESCALE).ok()
    }
}

/// [`rebase_part_for_file`] refused its input: it is not one of our own `moof`
/// + `mdat` fragments, or it is too large.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct InvalidFileFragment;

/// Rebase only our generated moof+mdat on the recording worker. One bounded
/// output copy; the immutable HLS bytes remain untouched. Supports tfdt v0/v1.
/// This deliberately accepts our fixed box structure, not arbitrary MP4 files.
pub fn rebase_part_for_file(
    data: &Bytes,
    audio_rate: Option<u32>,
    origin: &mut Option<FileTimeBase>,
) -> Result<Bytes, InvalidFileFragment> {
    rebase_part_for_file_timed(data, audio_rate, origin).map(|(output, _)| output)
}

/// [`rebase_part_for_file`], also returning where the part's media ends in
/// the file: its video's decode time plus its samples' durations, or its
/// audio's if it has no video. A recording lasts until the latest of these,
/// which, unlike the parts' spans, holds no hole a run did not keep.
pub fn rebase_part_for_file_timed(
    data: &Bytes,
    audio_rate: Option<u32>,
    origin: &mut Option<FileTimeBase>,
) -> Result<(Bytes, std::time::Duration), InvalidFileFragment> {
    if data.len() > MAX_FILE_FRAGMENT_BYTES {
        return Err(InvalidFileFragment);
    }
    let (moof_end, kind) = box_at(data, 0, data.len())?;
    if kind != b"moof" || moof_end > MAX_MOOF_BYTES {
        return Err(InvalidFileFragment);
    }
    let (end, kind) = box_at(data, moof_end, data.len())?;
    if kind != b"mdat" || end != data.len() {
        return Err(InvalidFileFragment);
    }
    let fields = moof_tracks(data, moof_end, audio_rate)?;
    let base = match *origin {
        Some(base) => base,
        None => {
            let first = fields
                .iter()
                .min_by(|a, b| {
                    (u128::from(a.ticks) * u128::from(b.rate))
                        .cmp(&(u128::from(b.ticks) * u128::from(a.rate)))
                })
                .ok_or(InvalidFileFragment)?;
            FileTimeBase {
                ticks: first.ticks,
                timescale: first.rate,
            }
        }
    };
    let mut output = data.to_vec();
    let lead = lead_track(&fields);
    let mut end = std::time::Duration::ZERO;
    for TrackFragment {
        offset,
        wide,
        ticks,
        rate,
        track,
        length,
        ..
    } in fields
    {
        let shift =
            u64::try_from(u128::from(base.ticks) * u128::from(rate) / u128::from(base.timescale))
                .map_err(|_| InvalidFileFragment)?;
        let value = ticks.checked_sub(shift).ok_or(InvalidFileFragment)?;
        if track == lead {
            end = media_end(value, length, rate)?;
        }
        if wide {
            output[offset..offset + 8].copy_from_slice(&value.to_be_bytes());
        } else {
            output[offset..offset + 4].copy_from_slice(
                &u32::try_from(value)
                    .map_err(|_| InvalidFileFragment)?
                    .to_be_bytes(),
            );
        }
    }
    *origin = Some(base);
    Ok((Bytes::from(output), end))
}

/// Largest `moof` box accepted in a fragment.
const MAX_MOOF_BYTES: usize = 1024 * 1024;

pub(crate) fn u32_at(data: &[u8], at: usize) -> Result<u32, InvalidFileFragment> {
    Ok(u32::from_be_bytes(
        data.get(at..at.checked_add(4).ok_or(InvalidFileFragment)?)
            .ok_or(InvalidFileFragment)?
            .try_into()
            .map_err(|_| InvalidFileFragment)?,
    ))
}

/// The box at `at`: where it ends, and its type. It must end by `limit`.
pub(crate) fn box_at(
    data: &[u8],
    at: usize,
    limit: usize,
) -> Result<(usize, &[u8]), InvalidFileFragment> {
    let size = u32_at(data, at)? as usize;
    let end = at.checked_add(size).ok_or(InvalidFileFragment)?;
    if size < 8 || end > limit {
        return Err(InvalidFileFragment);
    }
    Ok((end, data.get(at + 4..at + 8).ok_or(InvalidFileFragment)?))
}

/// One `traf` of our own `moof`.
pub(crate) struct TrackFragment {
    /// Where the `tfdt` value starts.
    offset: usize,
    /// Whether that value is 64-bit (`tfdt` version 1).
    wide: bool,
    /// The decode time of the first sample.
    pub(crate) ticks: u64,
    /// The track's timescale.
    pub(crate) rate: u32,
    pub(crate) track: u32,
    /// The samples' total duration.
    length: u64,
    /// Where its `trun`, the list of its samples, lies. Empty without one.
    pub(crate) run: std::ops::Range<usize>,
}

/// The track fragments of the `moof` at the start of `data`, which ends at
/// `moof_end`. Only our fixed structure: `mfhd`, then a `traf` per track of
/// `tfhd`, `tfdt` and `trun`.
pub(crate) fn moof_tracks(
    data: &[u8],
    moof_end: usize,
    audio_rate: Option<u32>,
) -> Result<Vec<TrackFragment>, InvalidFileFragment> {
    let mut fields = Vec::with_capacity(2);
    let mut at = 8;
    let mut seen = 0u8;
    let mut boxes = 0;
    while at < moof_end {
        boxes += 1;
        if boxes > 4 {
            return Err(InvalidFileFragment);
        }
        let (end, kind) = box_at(data, at, moof_end)?;
        if kind == b"traf" {
            let mut child = at + 8;
            let mut track = None;
            let mut field = None;
            let mut length = 0u64;
            let mut run = 0..0;
            let mut children = 0;
            while child < end {
                children += 1;
                if children > 4 {
                    return Err(InvalidFileFragment);
                }
                let (next, kind) = box_at(data, child, end)?;
                match kind {
                    b"tfhd" => {
                        if track.is_some()
                            || next - child != 16
                            || u32_at(data, child + 8)? != 0x020000
                        {
                            return Err(InvalidFileFragment);
                        }
                        track = Some(u32_at(data, child + 12)?);
                    }
                    b"tfdt" => {
                        if field.is_some() {
                            return Err(InvalidFileFragment);
                        }
                        let version = u32_at(data, child + 8)?;
                        let ticks = match (version, next - child) {
                            (0, 16) => u64::from(u32_at(data, child + 12)?),
                            (0x01000000, 20) => u64::from_be_bytes(
                                data[child + 12..next]
                                    .try_into()
                                    .map_err(|_| InvalidFileFragment)?,
                            ),
                            _ => return Err(InvalidFileFragment),
                        };
                        field = Some((child + 12, version != 0, ticks));
                    }
                    b"trun" => {
                        if !run.is_empty() {
                            return Err(InvalidFileFragment);
                        }
                        run = child..next;
                        // Per sample: duration, size, flags, composition
                        // offset, each if its flag is set; duration first.
                        let flags = u32_at(data, child + 8)? & 0x00ff_ffff;
                        let count = u32_at(data, child + 12)? as usize;
                        let mut first = child + 16;
                        if flags & 0x1 != 0 {
                            first += 4;
                        }
                        if flags & 0x4 != 0 {
                            first += 4;
                        }
                        let per = [0x100, 0x200, 0x400, 0x800]
                            .iter()
                            .filter(|&&f| flags & f != 0)
                            .count()
                            * 4;
                        let table = count.checked_mul(per).ok_or(InvalidFileFragment)?;
                        if first.checked_add(table).is_none_or(|end| end > next) {
                            return Err(InvalidFileFragment);
                        }
                        if flags & 0x100 != 0 {
                            for i in 0..count {
                                length += u64::from(u32_at(data, first + i * per)?);
                            }
                        }
                    }
                    _ => return Err(InvalidFileFragment),
                }
                child = next;
            }
            let track = track.ok_or(InvalidFileFragment)?;
            let rate = match track {
                VIDEO_TRACK => VIDEO_TIMESCALE,
                AUDIO_TRACK => audio_rate
                    .filter(|rate| *rate > 0)
                    .ok_or(InvalidFileFragment)?,
                _ => return Err(InvalidFileFragment),
            };
            let bit = 1u8 << track;
            if seen & bit != 0 {
                return Err(InvalidFileFragment);
            }
            seen |= bit;
            let (offset, wide, ticks) = field.ok_or(InvalidFileFragment)?;
            fields.push(TrackFragment {
                offset,
                wide,
                ticks,
                rate,
                track,
                length,
                run,
            });
        } else if kind != b"mfhd" {
            return Err(InvalidFileFragment);
        }
        at = end;
    }
    if fields.is_empty() {
        return Err(InvalidFileFragment);
    }
    Ok(fields)
}

/// The track whose end is the fragment's end: video if it has any, else audio.
fn lead_track(fields: &[TrackFragment]) -> u32 {
    if fields.iter().any(|f| f.track == VIDEO_TRACK) {
        VIDEO_TRACK
    } else {
        AUDIO_TRACK
    }
}

fn media_end(
    ticks: u64,
    length: u64,
    rate: u32,
) -> Result<std::time::Duration, InvalidFileFragment> {
    let ticks = ticks.checked_add(length).ok_or(InvalidFileFragment)?;
    let nanos = u128::from(ticks) * 1_000_000_000 / u128::from(rate);
    Ok(std::time::Duration::from_nanos(
        u64::try_from(nanos).map_err(|_| InvalidFileFragment)?,
    ))
}

/// What of a recording file sapflow wrote can be decoded: its init segment,
/// then each `moof` + `mdat` fragment that is whole on disk.
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq)]
pub struct RecordedPrefix {
    /// Whole fragments after the init segment.
    pub fragments: u64,
    /// Bytes from the file's start to the end of the last whole fragment.
    pub bytes: u64,
    /// Where the whole fragments' media ends: the latest of their video's
    /// decode time plus its samples' durations, or their audio's if a
    /// fragment has no video, as the recording writer measures a file.
    pub media_end: std::time::Duration,
}

/// Largest init segment ([`init_segment_for_audio_tracks`]) accepted.
const MAX_INIT_BOX_BYTES: u64 = 1024 * 1024;

/// Reads the first `len` bytes of a recording file (an init segment, then
/// fragments [`rebase_part_for_file`] made) and returns its decodable prefix. A file whose writer was
/// killed may end in part of a fragment, or in zeros where the disk had
/// not written its data: everything from the first box that is not one of
/// ours, or does not fit in `len`, is left out, and so is a fragment whose
/// `mdat` does not end inside the file. Only `moof` boxes and box headers
/// are read; media is skipped. Our fixed structure only, not arbitrary MP4.
///
/// Errors only for I/O; a file that is not ours, or holds no whole
/// fragment, has zero [`RecordedPrefix::fragments`].
pub fn recorded_prefix<R: std::io::Read + std::io::Seek>(
    file: &mut R,
    len: u64,
    audio_rate: Option<u32>,
) -> std::io::Result<RecordedPrefix> {
    /// The 8-byte box header at `at`, or None past the end or on a short read.
    fn header<R: std::io::Read + std::io::Seek>(
        file: &mut R,
        at: u64,
        len: u64,
    ) -> std::io::Result<Option<(u64, [u8; 4])>> {
        if at.checked_add(8).is_none_or(|end| end > len) {
            return Ok(None);
        }
        file.seek(std::io::SeekFrom::Start(at))?;
        let mut bytes = [0u8; 8];
        match file.read_exact(&mut bytes) {
            Ok(()) => {}
            Err(error) if error.kind() == std::io::ErrorKind::UnexpectedEof => return Ok(None),
            Err(error) => return Err(error),
        }
        let size = u64::from(u32::from_be_bytes([bytes[0], bytes[1], bytes[2], bytes[3]]));
        // Size 0 (to the end) and 1 (64-bit) are never written by us; a
        // zero-filled tail reads as size 0.
        if size < 8 || at.checked_add(size).is_none_or(|end| end > len) {
            return Ok(None);
        }
        Ok(Some((size, [bytes[4], bytes[5], bytes[6], bytes[7]])))
    }
    let mut prefix = RecordedPrefix::default();
    let Some((ftyp, kind)) = header(file, 0, len)? else {
        return Ok(prefix);
    };
    if &kind != b"ftyp" || ftyp > 4096 {
        return Ok(prefix);
    }
    let Some((moov, kind)) = header(file, ftyp, len)? else {
        return Ok(prefix);
    };
    if &kind != b"moov" || moov > MAX_INIT_BOX_BYTES {
        return Ok(prefix);
    }
    let mut at = ftyp + moov;
    let mut moof = Vec::new();
    loop {
        let Some((moof_len, kind)) = header(file, at, len)? else {
            break;
        };
        if &kind != b"moof" || moof_len > MAX_MOOF_BYTES as u64 {
            break;
        }
        let Some((mdat_len, kind)) = header(file, at + moof_len, len)? else {
            break;
        };
        if &kind != b"mdat" || moof_len + mdat_len > MAX_FILE_FRAGMENT_BYTES as u64 {
            break;
        }
        moof.resize(moof_len as usize, 0);
        file.seek(std::io::SeekFrom::Start(at))?;
        match file.read_exact(&mut moof) {
            Ok(()) => {}
            Err(error) if error.kind() == std::io::ErrorKind::UnexpectedEof => break,
            Err(error) => return Err(error),
        }
        let Ok(fields) = moof_tracks(&moof, moof.len(), audio_rate) else {
            break;
        };
        let lead = lead_track(&fields);
        let Some(end) = fields
            .iter()
            .filter(|f| f.track == lead)
            .map(|f| media_end(f.ticks, f.length, f.rate))
            .next()
            .and_then(Result::ok)
        else {
            break;
        };
        at += moof_len + mdat_len;
        prefix = RecordedPrefix {
            fragments: prefix.fragments + 1,
            bytes: at,
            media_end: prefix.media_end.max(end),
        };
    }
    Ok(prefix)
}

#[cfg(test)]
mod tests {
    use super::*;
    use mp4_atom::{Decode, Ftyp, Moof as M, Moov};

    fn video() -> H264Config {
        H264Config::new(
            &[
                0x67, 0x4d, 0x40, 0x0d, 0xec, 0xa0, 0xa0, 0xcf, 0xcf, 0x80, 0x88, 0x00, 0x00, 0x03,
                0x00, 0x08, 0x00, 0x00, 0x03, 0x01, 0xe0, 0x78, 0xa1, 0x4c, 0xb0,
            ],
            &[0x68, 0xef, 0xbc, 0x80],
        )
        .expect("valid sps")
    }

    #[test]
    fn bounded_encodings_charge_actual_vec_capacity_including_headers() {
        use sapflow_core::fragment::FragmentQuota;
        use std::sync::Arc;
        let config = video();
        let init_buffer = super::init_buffer(Some(&config), None, None);
        let capacity = init_buffer.capacity();
        let quota = Arc::new(FragmentQuota::new(capacity));
        let init = super::init_with_quota(Some(&config), None, None, Some(&quota))
            .expect("exact encoded init capacity");
        assert_eq!(init.as_ref(), init_buffer.as_slice());
        assert_eq!(quota.used(), capacity);
        assert!(capacity >= init.len());
        drop(init);
        assert_eq!(quota.used(), 0);

        let samples = [Sample {
            duration: 3000,
            cts: 0,
            sync: true,
            data: Bytes::from_static(b"generated sample"),
        }];
        let runs = [TrackRun {
            track_id: VIDEO_TRACK,
            base_time: 0,
            samples: &samples,
        }];
        let buffer = super::encode_part_buffer(1, &runs, false, None);
        let capacity = buffer.capacity();
        assert!(capacity >= buffer.len() && buffer.len() > samples[0].data.len());
        let quota = Arc::new(FragmentQuota::new(capacity));
        let fragment = super::encode_part_with_quota(1, &runs, Some(&quota))
            .expect("exact full encoded capacity");
        assert_eq!(fragment.as_ref(), buffer.as_slice());
        assert_eq!(
            quota.used(),
            capacity,
            "moof/mdat headers and all spare capacity are charged"
        );
        assert!(quota.try_acquire(1).is_err());
        let suffix = fragment.slice(8..);
        drop(fragment);
        assert_eq!(quota.used(), capacity);
        drop(suffix);
        assert_eq!(quota.used(), 0);
    }

    #[test]
    fn init_segment_round_trips() {
        let aac = AacConfig {
            object_type: 2,
            sample_rate_index: 3,
            sample_rate: 48000,
            channels: 2,
        };
        let init = init_segment(&video(), Some(&aac));
        let mut cur = std::io::Cursor::new(&init[..]);
        let ftyp = Ftyp::decode(&mut cur).expect("ftyp");
        assert_eq!(ftyp.major_brand, b"iso5".into());
        let moov = Moov::decode(&mut cur).expect("moov");
        assert_eq!(moov.trak.len(), 2);
        assert_eq!(moov.trak[0].mdia.mdhd.timescale, 90_000);
        assert_eq!(moov.trak[1].mdia.mdhd.timescale, 48_000);
        assert_eq!(moov.mvex.expect("mvex").trex.len(), 2);
    }

    #[test]
    fn file_init_is_the_same_size_whatever_the_duration() {
        use std::time::Duration;
        let a = init_segment_for_file(&video(), None, Duration::ZERO);
        let b = init_segment_for_file(&video(), None, Duration::from_secs(3 * 3600));
        assert_eq!(a.len(), b.len());
        let mut cur = std::io::Cursor::new(&b[..]);
        Ftyp::decode(&mut cur).expect("ftyp");
        let moov = Moov::decode(&mut cur).expect("moov");
        assert_eq!(moov.mvhd.duration, 3 * 3600 * 1000);
        assert_eq!(
            moov.mvex.and_then(|m| m.mehd).map(|m| m.fragment_duration),
            Some(3 * 3600 * 1000)
        );
    }

    #[test]
    fn part_offsets_point_at_each_tracks_data() {
        let v = [
            Sample {
                duration: 3000,
                cts: 0,
                sync: true,
                data: Bytes::from_static(b"VVVV"),
            },
            Sample {
                duration: 3000,
                cts: 3000,
                sync: false,
                data: Bytes::from_static(b"vv"),
            },
        ];
        let a = [Sample {
            duration: 1024,
            cts: 0,
            sync: true,
            data: Bytes::from_static(b"AAA"),
        }];
        let part = encode_part(
            7,
            &[
                TrackRun {
                    track_id: VIDEO_TRACK,
                    base_time: 900_000,
                    samples: &v,
                },
                TrackRun {
                    track_id: AUDIO_TRACK,
                    base_time: 480_000,
                    samples: &a,
                },
            ],
        );
        let mut cur = std::io::Cursor::new(&part[..]);
        let moof = M::decode(&mut cur).expect("moof");
        assert_eq!(moof.mfhd.sequence_number, 7);
        let vo = moof.traf[0].trun[0].data_offset.expect("offset") as usize;
        let ao = moof.traf[1].trun[0].data_offset.expect("offset") as usize;
        assert_eq!(&part[vo..vo + 6], b"VVVVvv");
        assert_eq!(&part[ao..ao + 3], b"AAA");
        assert_eq!(
            moof.traf[0].tfdt.as_ref().map(|t| t.base_media_decode_time),
            Some(900_000)
        );
    }
    #[test]
    fn audio_only_file_init_declares_only_audio_and_keeps_rewrite_size() {
        use std::time::Duration;
        let aac = AacConfig {
            object_type: 2,
            sample_rate_index: 3,
            sample_rate: 48_000,
            channels: 1,
        };
        let initial =
            init_segment_for_tracks(None, Some(&aac), Duration::ZERO).expect("audio init");
        let final_init = init_segment_for_tracks(None, Some(&aac), Duration::from_millis(12_345))
            .expect("audio final init");
        assert_eq!(initial.len(), final_init.len());
        let mut cur = std::io::Cursor::new(&final_init[..]);
        Ftyp::decode(&mut cur).expect("ftyp");
        let moov = Moov::decode(&mut cur).expect("moov");
        assert_eq!(moov.trak.len(), 1);
        assert_eq!(moov.trak[0].tkhd.track_id, AUDIO_TRACK);
        assert_eq!(moov.trak[0].mdia.mdhd.timescale, 48_000);
        assert_eq!(moov.mvhd.duration, 12_345);
        assert_eq!(moov.mvhd.next_track_id, 3);
        assert_eq!(moov.mvex.expect("mvex").trex[0].track_id, AUDIO_TRACK);
        assert!(init_segment_for_tracks(None, None, Duration::ZERO).is_none());
    }
}

#[cfg(test)]
#[path = "../examples/support/fmp4_reference.rs"]
mod fmp4_reference;

#[cfg(test)]
mod direct_mdat_tests {
    use super::*;
    use mp4_atom::{Decode, Mdat, Moof};

    use super::fmp4_reference::before_direct_mdat;

    fn assert_layout(
        bytes: &Bytes,
        runs: &[TrackRun<'_>],
        native_recording: bool,
        final_audio_duration: Option<u32>,
    ) {
        let mut input = bytes.as_ref();
        let moof = Moof::decode(&mut input).expect("moof");
        let moof_len = bytes.len() - input.len();
        let mdat = Mdat::decode(&mut input).expect("mdat");
        assert!(input.is_empty(), "exactly one moof and mdat");
        let nonempty: Vec<_> = runs.iter().filter(|r| !r.samples.is_empty()).collect();
        assert_eq!(moof.traf.len(), nonempty.len());
        let mut offset = moof_len + 8;
        let mut expected_payload = Vec::new();
        for (traf, run) in moof.traf.iter().zip(nonempty) {
            assert_eq!(traf.tfhd.track_id, run.track_id);
            assert_eq!(
                traf.tfdt
                    .as_ref()
                    .expect("decode time")
                    .base_media_decode_time,
                run.base_time
            );
            assert_eq!(traf.trun.len(), 1);
            assert_eq!(traf.trun[0].data_offset, Some(offset as i32));
            assert_eq!(traf.trun[0].samples.len(), run.samples.len());
            for (index, (entry, sample)) in traf.trun[0].samples.iter().zip(run.samples).enumerate()
            {
                let duration = if run.track_id == AUDIO_TRACK && index + 1 == run.samples.len() {
                    final_audio_duration.unwrap_or(sample.duration)
                } else {
                    sample.duration
                };
                assert_eq!(entry.duration, Some(duration));
                assert_eq!(entry.cts, Some(i64::from(sample.cts)));
                assert_eq!(entry.size, Some(sample.data.len() as u32));
                assert_eq!(&bytes[offset..offset + sample.data.len()], sample.data);
                expected_payload.extend_from_slice(&sample.data);
                offset += sample.data.len();
            }
            assert_eq!(
                traf.sbgp.len(),
                usize::from(native_recording && run.track_id == AUDIO_TRACK)
            );
        }
        assert_eq!(offset, bytes.len());
        assert_eq!(mdat.data, expected_payload);
    }

    #[test]
    fn fragment_layout_checks_the_final_run_start_before_allocating() {
        // Only the start of the second run must fit i32. Exercise the exact
        // boundary with shared slices instead of allocating two GiB.
        let shared = vec![0; 1 << 20];
        let sample = kit::Sample {
            data: &shared,
            duration: 1,
            cts: 0,
            sync: true,
        };
        let mut frames = vec![sample; 2048];
        let check = |frames: &[kit::Sample<'_>]| {
            let tracks = [
                kit::TrackRun {
                    track: kit::Track::Video,
                    samples: frames,
                    base_time: 0,
                },
                kit::TrackRun {
                    track: kit::Track::Audio,
                    samples: &[sample],
                    base_time: 0,
                },
            ];
            kit::Fragment::new(1, &tracks, kit::AudioMode::Standard).map(|p| p.header_len())
        };
        frames[2047].data = &[];
        let header = check(&frames).expect("valid layout");
        frames[2047].data = &shared[header + 1..];
        assert_eq!(check(&frames), Ok(header));
        frames[2047].data = &shared[header..];
        assert_eq!(check(&frames), Err(kit::Error::Overflow));
    }

    #[test]
    fn mixed_output_keeps_payloads_and_falls_back_at_the_chunk_limit() {
        for (size, count, shared) in [
            (1, 10, false),
            (4096, 10, true),
            (4096, 16, true),
            (4096, 17, false),
        ] {
            let frame = Sample {
                duration: 3000,
                cts: -2,
                sync: true,
                data: Bytes::from(vec![1; size]),
            };
            let video = vec![frame.clone(); 6];
            let audio = vec![
                Sample {
                    duration: 1024,
                    cts: 0,
                    data: Bytes::from_static(b"aac"),
                    ..frame
                };
                count
            ];
            let expected = encode_part(
                9,
                &[
                    TrackRun {
                        track_id: VIDEO_TRACK,
                        base_time: 33,
                        samples: &video,
                    },
                    TrackRun {
                        track_id: AUDIO_TRACK,
                        base_time: 21,
                        samples: &audio,
                    },
                ],
            );
            let ptr = video[0].data.as_ptr();
            let part = encode_live_part(9, 33, video, 21, audio);
            assert_eq!(part.len(), expected.len());
            assert_eq!(part.chunks().concat(), expected);
            if shared {
                assert_eq!(part.chunks().len(), 7 + count);
                assert_eq!(part.chunks()[1].as_ptr(), ptr);
            } else {
                assert_eq!(part.chunks().len(), 1);
            }
        }
    }

    #[test]
    fn unrepresentable_fragments_are_refused_without_allocating_their_payload() {
        // One actual MiB shared by every sample describes a 4 GiB payload.
        // Any attempted fragment allocation would make this test impractical.
        let sample = Sample {
            duration: 3000,
            cts: 0,
            sync: true,
            data: Bytes::from(vec![0x67; 1024 * 1024]),
        };
        let samples = vec![sample.clone(); 4096];
        let oversized_mdat = [TrackRun {
            track_id: VIDEO_TRACK,
            base_time: 0,
            samples: &samples,
        }];
        assert!(encode_part(1, &oversized_mdat).is_empty());
        assert!(encode_native_recording_part(1, &oversized_mdat).is_empty());
        let audio = [Sample {
            duration: 1024,
            ..sample
        }];
        let oversized_offset = [
            TrackRun {
                samples: &samples[..2048],
                ..oversized_mdat[0]
            },
            TrackRun {
                track_id: AUDIO_TRACK,
                base_time: 0,
                samples: &audio,
            },
        ];
        assert!(encode_part(1, &oversized_offset).is_empty());
        assert!(encode_native_recording_part(1, &oversized_offset).is_empty());
        assert!(
            encode_native_recording_part_with_final_audio_duration(1, &oversized_offset, 576)
                .is_empty()
        );
    }

    #[test]
    fn single_pass_header_preserves_offsets_when_track_tables_grow_and_shrink() {
        let samples: Vec<_> = (0..97)
            .map(|i| Sample {
                duration: 1024 + i,
                cts: i as i32 - 32,
                sync: i % 3 == 0,
                data: Bytes::from(vec![i as u8; (i % 11) as usize]),
            })
            .collect();
        let run = |track_id, count| TrackRun {
            track_id,
            base_time: u64::MAX,
            samples: &samples[..count],
        };
        for runs in [
            vec![run(AUDIO_TRACK, 1), run(VIDEO_TRACK, 97)],
            vec![
                run(VIDEO_TRACK, 97),
                run(AUDIO_TRACK, 0),
                run(AUDIO_TRACK, 1),
            ],
            vec![run(VIDEO_TRACK, 3), run(AUDIO_TRACK, 97)],
        ] {
            for (native, duration) in [(false, None), (true, Some(576))] {
                let duration = duration.filter(|_| {
                    runs.iter().any(|r| {
                        r.track_id == AUDIO_TRACK
                            && r.samples.last().is_some_and(|s| s.duration == 1024)
                    })
                });
                let encoded = encode_part_buffer(1, &runs, native, duration);
                let expected = before_direct_mdat(1, &runs, native, duration);
                assert_eq!(encoded, expected);
                assert_eq!(encoded.capacity(), encoded.len());
                assert_layout(&Bytes::from(encoded), &runs, native, duration);
            }
        }
    }

    #[test]
    fn undeclared_and_duplicate_tracks_are_refused() {
        let samples = [Sample {
            duration: 1024,
            cts: 0,
            sync: true,
            data: Bytes::from_static(b"a"),
        }];
        let run = |track_id| TrackRun {
            track_id,
            base_time: 0,
            samples: &samples,
        };
        for runs in [
            vec![run(3)],
            vec![run(1), run(1)],
            vec![run(1), run(2), run(3)],
        ] {
            assert!(encode_part(1, &runs).is_empty());
            assert!(encode_native_recording_part(1, &runs).is_empty());
        }
    }

    #[test]
    fn direct_mdat_matches_frozen_writer_for_streaming_and_native_layouts() {
        let video: Vec<_> = [0, 1, 17, 4096, 131_071, 13]
            .into_iter()
            .enumerate()
            .map(|(i, len)| Sample {
                duration: 3000 + i as u32,
                cts: [0, 3000, -3000][i % 3],
                sync: i % 2 == 0,
                data: Bytes::from(vec![i as u8 + 1; len]),
            })
            .collect();
        let audio: Vec<_> = [0, 1, 193, 4097]
            .into_iter()
            .enumerate()
            .map(|(i, len)| Sample {
                duration: 1024,
                cts: 0,
                sync: true,
                data: Bytes::from(vec![i as u8 + 17; len]),
            })
            .collect();
        let v = TrackRun {
            track_id: VIDEO_TRACK,
            base_time: u64::from(u32::MAX) + 90_000,
            samples: &video,
        };
        let a = TrackRun {
            track_id: AUDIO_TRACK,
            base_time: 480_000,
            samples: &audio,
        };
        let empty_v = TrackRun { samples: &[], ..v };
        let empty_a = TrackRun { samples: &[], ..a };
        let layouts = [
            vec![],
            vec![empty_v.clone(), empty_a.clone()],
            vec![v.clone()],
            vec![a.clone()],
            vec![v.clone(), a.clone()],
            vec![a.clone(), v.clone()],
            vec![empty_a.clone(), v.clone(), empty_v.clone()],
            vec![empty_v, a.clone(), empty_a],
            vec![
                TrackRun {
                    samples: &video[..1],
                    ..v
                },
                TrackRun {
                    samples: &audio[..1],
                    ..a
                },
            ],
        ];
        for runs in &layouts {
            for sequence in [0, 7, u32::MAX] {
                for native in [false, true] {
                    let actual = if native {
                        encode_native_recording_part(sequence, runs)
                    } else {
                        encode_part(sequence, runs)
                    };
                    let before = before_direct_mdat(sequence, runs, native, None);
                    assert_eq!(actual, before, "sequence {sequence}, native {native}");
                    assert_layout(&actual, runs, native, None);
                    if !native {
                        let mut old_origin = None;
                        let mut new_origin = None;
                        assert_eq!(
                            rebase_part_for_file(&actual, Some(48_000), &mut new_origin)
                                .map_err(|_| ()),
                            rebase_part_for_file(&before, Some(48_000), &mut old_origin)
                                .map_err(|_| ()),
                            "standalone recording rebase"
                        );
                        assert_eq!(new_origin, old_origin);
                    }
                }
                if runs.iter().filter(|r| r.track_id == AUDIO_TRACK).count() == 1
                    && runs
                        .iter()
                        .find(|r| r.track_id == AUDIO_TRACK)
                        .is_some_and(|r| !r.samples.is_empty())
                {
                    for duration in [1, 576, 1024] {
                        let actual = encode_native_recording_part_with_final_audio_duration(
                            sequence, runs, duration,
                        );
                        assert_eq!(
                            actual,
                            before_direct_mdat(sequence, runs, true, Some(duration)),
                            "final native duration {duration}"
                        );
                        assert_layout(&actual, runs, true, Some(duration));
                    }
                }
            }
        }
    }
}

#[cfg(test)]
mod file_time_tests {
    use super::*;
    use mp4_atom::{Decode, Moof};

    fn fragment(video: u64, audio: u64) -> Bytes {
        let samples = [Sample {
            duration: 3000,
            cts: 0,
            sync: true,
            data: Bytes::from_static(b"fixture"),
        }];
        encode_part(
            1,
            &[
                TrackRun {
                    track_id: VIDEO_TRACK,
                    base_time: video,
                    samples: &samples,
                },
                TrackRun {
                    track_id: AUDIO_TRACK,
                    base_time: audio,
                    samples: &samples,
                },
            ],
        )
    }
    fn times(bytes: &Bytes) -> Vec<u64> {
        let mut input = bytes.as_ref();
        Moof::decode(&mut input)
            .expect("valid epoch regression fixture")
            .traf
            .iter()
            .map(|t| {
                t.tfdt
                    .as_ref()
                    .expect("valid epoch regression fixture")
                    .base_media_decode_time
            })
            .collect()
    }
    #[test]
    fn file_origin_is_shared_and_audio_may_precede_first_video() {
        let bytes = fragment(900_000, 479_520); // audio 10ms before video
        let original = bytes.clone();
        let mut base = None;
        let output = rebase_part_for_file(&bytes, Some(48_000), &mut base)
            .expect("valid epoch regression fixture");
        assert_eq!(times(&output), [900, 0]);
        assert_eq!(bytes, original);
        assert_eq!(
            times(
                &rebase_part_for_file(&fragment(918_000, 489_120), Some(48_000), &mut base)
                    .expect("valid epoch regression fixture")
            ),
            [18_900, 9600]
        );
        let saved = base;
        assert!(rebase_part_for_file(&fragment(0, 0), Some(48_000), &mut base).is_err());
        assert_eq!(base, saved);
    }
    #[test]
    fn own_box_walk_accepts_v0_and_rejects_versions_sizes_tracks_and_overflow() {
        let bytes = fragment(90_000, 48_000);
        // Compact every v1 tfdt to v0 and adjust its traf and moof sizes.
        let mut small = bytes.to_vec();
        let mut moof = u32::from_be_bytes(
            small[..4]
                .try_into()
                .expect("valid epoch regression fixture"),
        );
        let mut at = 8;
        while at < moof as usize {
            let size = u32::from_be_bytes(
                small[at..at + 4]
                    .try_into()
                    .expect("valid epoch regression fixture"),
            ) as usize;
            if &small[at + 4..at + 8] == b"traf" {
                let mut child = at + 8;
                while child < at + size {
                    let n = u32::from_be_bytes(
                        small[child..child + 4]
                            .try_into()
                            .expect("valid epoch regression fixture"),
                    ) as usize;
                    if &small[child + 4..child + 8] == b"tfdt" {
                        small[child..child + 4].copy_from_slice(&16u32.to_be_bytes());
                        small[child + 8] = 0;
                        small.drain(child + 12..child + 16);
                        small[at..at + 4].copy_from_slice(&((size - 4) as u32).to_be_bytes());
                        moof -= 4;
                        break;
                    }
                    child += n;
                }
                at += size - 4;
            } else {
                at += size;
            }
        }
        small[..4].copy_from_slice(&moof.to_be_bytes());
        // The compacted moof is eight bytes shorter; keep payload offsets valid.
        let mut at = 0;
        while let Some(index) = small[at..moof as usize]
            .windows(4)
            .position(|box_type| box_type == b"trun")
        {
            let offset = at + index + 12;
            let value = i32::from_be_bytes(
                small[offset..offset + 4]
                    .try_into()
                    .expect("valid epoch regression fixture"),
            ) - 8;
            small[offset..offset + 4].copy_from_slice(&value.to_be_bytes());
            at = offset + 4;
        }
        let rebased = rebase_part_for_file(&Bytes::from(small), Some(48_000), &mut None)
            .expect("valid epoch regression fixture");
        assert_eq!(times(&rebased), [0, 0]);
        for bad in [
            Bytes::new(),
            Bytes::from_static(b"invalid!"),
            bytes.slice(..bytes.len() - 1),
            {
                let mut b = bytes.to_vec();
                let at = b
                    .windows(4)
                    .position(|x| x == b"tfdt")
                    .expect("valid epoch regression fixture");
                b[at + 4] = 2;
                Bytes::from(b)
            },
            {
                let mut b = bytes.to_vec();
                let at = b
                    .windows(4)
                    .position(|x| x == b"tfhd")
                    .expect("valid epoch regression fixture");
                b[at + 8..at + 12].copy_from_slice(&3u32.to_be_bytes());
                Bytes::from(b)
            },
        ] {
            assert!(rebase_part_for_file(&bad, Some(48_000), &mut None).is_err());
        }
        let mut enormous = Some(FileTimeBase {
            ticks: u64::MAX,
            timescale: 1,
        });
        assert!(rebase_part_for_file(&bytes, Some(48_000), &mut enormous).is_err());
    }
}
