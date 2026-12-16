//! Fragmented MP4: the init segment and one `moof` + `mdat` per part.
//!
//! Sapflow owns stream configuration and recording timing. The kit writes
//! H.264 on track 1 at 90 kHz and AAC on track 2 at the configured rate.

use bytes::Bytes;
use fmp4_kit as kit;

use crate::codec::{AacConfig, H264Config};
use crate::muxer::SegmentData;
use crate::recording_programme::ProgrammeRecordingPresentation;
use crate::recording_timing::{MOVIE_TIMESCALE, RecordingPresentation, TimingError};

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
    /// for audio.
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
    init(Some(video), audio, None)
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
    init(Some(video), audio, Some(duration.as_millis() as u64))
}

/// Recording init for video, audio or both. An empty track set is refused.
/// Initial and final duration headers have equal size and can be rewritten in place.
pub fn init_segment_for_tracks(
    video: Option<&H264Config>,
    audio: Option<&AacConfig>,
    duration: std::time::Duration,
) -> Option<Bytes> {
    if video.is_none() && audio.is_none() {
        return None;
    }
    let duration_ms = u64::try_from(duration.as_millis()).ok()?;
    let bytes = init(video, audio, Some(duration_ms));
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
        Some(audio),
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
        Some(audio),
        kit::Presentation::Edited {
            audio: kit::Edit {
                delay: presentation.movie_delay_ticks(),
                media_time: presentation.media_time(),
                duration: movie_ticks(presentation.presented_frames(), 48_000)?,
            },
            video: None,
        },
    )
}

const _: () = assert!(MOVIE_TIMESCALE == kit::EDIT_TIMESCALE);

// The two native clocks divide the movie clock exactly.
fn movie_ticks(ticks: u64, rate: u32) -> Result<u64, TimingError> {
    ticks
        .checked_mul(u64::from(MOVIE_TIMESCALE / rate))
        .ok_or(TimingError::Overflow)
}

fn init(video: Option<&H264Config>, audio: Option<&AacConfig>, duration_ms: Option<u64>) -> Bytes {
    let presentation = match duration_ms {
        Some(duration_ms) => kit::Presentation::Recording { duration_ms },
        None => kit::Presentation::Live,
    };
    write_init(video, audio, presentation).unwrap_or_default()
}

fn write_init(
    video: Option<&H264Config>,
    audio: Option<&AacConfig>,
    presentation: kit::Presentation,
) -> Result<Bytes, TimingError> {
    let video = video.map(|v| kit::Avc {
        width: v.width,
        height: v.height,
        sps: &v.sps,
        pps: &v.pps,
    });
    let audio = audio
        .map(|a| {
            let config = kit::Aac::from_indexed(a.object_type, a.sample_rate_index, a.channels)
                .map_err(|_| TimingError::Unsupported)?;
            if config.sample_rate() != a.sample_rate {
                return Err(TimingError::Unsupported);
            }
            Ok(config)
        })
        .transpose()?;
    kit::Init::new(video, audio, presentation)
        .and_then(|init| init.to_vec())
        .map(Bytes::from)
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
    let mode = if native_recording {
        kit::AudioMode::Roll {
            final_duration: final_audio_duration,
        }
    } else {
        kit::AudioMode::Standard
    };
    write_contiguous(sequence_number, runs, mode)
        .map(Bytes::from)
        .unwrap_or_default()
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
    encode_live_runs(sequence, video_base, video, audio_base, audio)
}

/// Accept either owned vectors or drains over just the samples being sealed.
/// Dropping the drains consumes that prefix even on a refused layout.
pub(crate) fn encode_live_runs(
    sequence: u32,
    video_base: u64,
    video: impl AsRef<[Sample]> + IntoIterator<Item = Sample>,
    audio_base: u64,
    audio: impl AsRef<[Sample]> + IntoIterator<Item = Sample>,
) -> SegmentData {
    let v = video.as_ref();
    let a = audio.as_ref();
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
    rebase_file(data, data.len(), || data.to_vec(), audio_rate, origin)
}

/// Rebase a fragment from [`encode_live_part`]. The first chunk must
/// contain the complete moof and the mdat header. Check these before copying.
/// Join the live chunks once on the recording worker and patch that same
/// buffer. Viewer buffers and their original timestamps remain untouched.
pub fn rebase_live_part_for_file(
    data: &SegmentData,
    audio_rate: Option<u32>,
    origin: &mut Option<FileTimeBase>,
) -> Result<Bytes, InvalidFileFragment> {
    let first = data.chunks().first().ok_or(InvalidFileFragment)?;
    rebase_file(first, data.len(), || data.to_vec(), audio_rate, origin)
}

fn rebase_file(
    data: &[u8],
    len: usize,
    copy: impl FnOnce() -> Vec<u8>,
    audio_rate: Option<u32>,
    origin: &mut Option<FileTimeBase>,
) -> Result<Bytes, InvalidFileFragment> {
    if len > MAX_FILE_FRAGMENT_BYTES {
        return Err(InvalidFileFragment);
    }
    fn u32_at(data: &[u8], at: usize) -> Result<u32, InvalidFileFragment> {
        Ok(u32::from_be_bytes(
            data.get(at..at + 4)
                .ok_or(InvalidFileFragment)?
                .try_into()
                .map_err(|_| InvalidFileFragment)?,
        ))
    }
    fn box_at(data: &[u8], at: usize, limit: usize) -> Result<(usize, &[u8]), InvalidFileFragment> {
        let size = u32_at(data, at)? as usize;
        let end = at.checked_add(size).ok_or(InvalidFileFragment)?;
        if size < 8 || end > limit {
            return Err(InvalidFileFragment);
        }
        Ok((end, data.get(at + 4..at + 8).ok_or(InvalidFileFragment)?))
    }
    let (moof_end, kind) = box_at(data, 0, data.len())?;
    if kind != b"moof" || moof_end > 1024 * 1024 {
        return Err(InvalidFileFragment);
    }
    let (end, kind) = box_at(data, moof_end, len)?;
    if kind != b"mdat" || end != len {
        return Err(InvalidFileFragment);
    }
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
                    b"trun" => {}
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
            fields.push((offset, wide, ticks, rate));
        } else if kind != b"mfhd" {
            return Err(InvalidFileFragment);
        }
        at = end;
    }
    if fields.is_empty() {
        return Err(InvalidFileFragment);
    }
    let base = match *origin {
        Some(base) => base,
        None => {
            let (_, _, ticks, rate) = fields
                .iter()
                .min_by(|a, b| {
                    (u128::from(a.2) * u128::from(b.3)).cmp(&(u128::from(b.2) * u128::from(a.3)))
                })
                .ok_or(InvalidFileFragment)?;
            FileTimeBase {
                ticks: *ticks,
                timescale: *rate,
            }
        }
    };
    let mut output = copy();
    for (offset, wide, ticks, rate) in fields {
        let shift =
            u64::try_from(u128::from(base.ticks) * u128::from(rate) / u128::from(base.timescale))
                .map_err(|_| InvalidFileFragment)?;
        let value = ticks.checked_sub(shift).ok_or(InvalidFileFragment)?;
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
    Ok(Bytes::from(output))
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

    use super::fmp4_reference::{before_direct_mdat, before_kit};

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
            assert_eq!(traf.trun[0].entries.len(), run.samples.len());
            for (index, (entry, sample)) in traf.trun[0].entries.iter().zip(run.samples).enumerate()
            {
                let duration = if run.track_id == AUDIO_TRACK && index + 1 == run.samples.len() {
                    final_audio_duration.unwrap_or(sample.duration)
                } else {
                    sample.duration
                };
                assert_eq!(entry.duration, Some(duration));
                assert_eq!(entry.cts, Some(sample.cts));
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
    fn fragment_layout_checks_box_offset_and_machine_integer_boundaries() {
        // Share a single MiB across descriptors. Exercise the real writer's
        // preflight at the exact limits without allocating a multi-GiB result.
        let mib = 1 << 20;
        let data = vec![0; mib];
        let sample = kit::Sample {
            duration: 3000,
            cts: 0,
            sync: true,
            data: &data,
        };
        let mut frames = vec![sample; 4096];
        let audio = kit::TrackRun {
            track: kit::Track::Audio,
            base_time: 0,
            samples: &[sample],
        };
        let fits = |samples: &[kit::Sample<'_>], mixed| {
            let video = kit::TrackRun {
                track: kit::Track::Video,
                base_time: 0,
                samples,
            };
            let runs = [video, audio];
            kit::Fragment::new(
                1,
                &runs[..if mixed { 2 } else { 1 }],
                kit::AudioMode::Standard,
            )
            .is_ok()
        };
        let header = 32 + 2 * 64 + 16 * 2049;
        frames[2047].data = &data[..mib - header - 1];
        assert!(fits(&frames[..2048], true), "second track at i32::MAX");
        frames[2047].data = &data[..mib - header];
        assert!(!fits(&frames[..2048], true));
        frames[2047] = sample;
        frames[4095].data = &data[..mib - 9];
        assert_eq!(fits(&frames, false), usize::BITS > 32, "mdat at u32::MAX");
        frames[4095].data = &data[..mib - 8];
        assert!(!fits(&frames, false));
    }

    #[test]
    fn mixed_live_parts_retain_the_original_payloads_and_record_identically() {
        for (count, large, shared) in [
            (16, false, false),
            (16, true, true),
            (22, true, true),
            (23, true, false),
            (33, true, false),
        ] {
            let make = |i: usize| Sample {
                duration: if i < 6 { 3000 } else { 1024 },
                cts: if i == 1 { -3000 } else { 0 },
                sync: i == 0 || i >= 6,
                data: Bytes::from(vec![i as u8; if large && i == 0 { 32_000 } else { i * 3 }]),
            };
            let video: Vec<_> = (0..6).map(make).collect();
            let audio: Vec<_> = (6..count).map(make).collect();
            let vt = u64::from(u32::MAX) + 90_000;
            let runs = [
                TrackRun {
                    track_id: VIDEO_TRACK,
                    base_time: vt,
                    samples: &video,
                },
                TrackRun {
                    track_id: AUDIO_TRACK,
                    base_time: 480_000,
                    samples: &audio,
                },
            ];
            let expected = before_kit(7, &runs);
            let pointers: Vec<_> = video
                .iter()
                .chain(&audio)
                .map(|s| s.data.as_ptr())
                .collect();
            let live = encode_live_part(7, vt, video, 480_000, audio);
            assert_eq!(live.chunks().len(), if shared { count + 1 } else { 1 });
            if shared {
                assert_eq!(live.chunks()[0].len(), 160 + 16 * count);
                assert!(
                    live.chunks()[1..]
                        .iter()
                        .map(|bytes| bytes.as_ptr())
                        .eq(pointers)
                );
                assert_eq!(live.chunks().as_ptr(), live.clone().chunks().as_ptr());
            }
            assert_eq!(live.len(), expected.len());
            let mut file_origin = None;
            let mut live_origin = None;
            let file =
                rebase_part_for_file(&expected, Some(48_000), &mut file_origin).expect("file");
            let recorded =
                rebase_live_part_for_file(&live, Some(48_000), &mut live_origin).expect("live");
            assert_eq!(live_origin, file_origin);
            assert_eq!(file, recorded);
            assert_eq!(live.to_bytes(), expected, "live timestamps must not change");
            if shared {
                let truncated =
                    SegmentData::from_chunks(live.chunks()[..count].to_vec()).expect("bounded");
                let mut origin = None;
                assert_eq!(
                    rebase_live_part_for_file(&truncated, Some(48_000), &mut origin),
                    Err(InvalidFileFragment)
                );
                assert!(origin.is_none());
            }
        }
    }

    #[test]
    fn mixed_single_sample_runs_switch_storage_at_the_exact_wire_length() {
        let header = 160 + 2 * 16;
        for len in [16 * 1024 - 1, 16 * 1024, 16 * 1024 + 1] {
            let video = vec![Sample {
                duration: 3000,
                sync: false,
                cts: -90,
                data: Bytes::from(vec![0x44; len - header - 3]),
            }];
            let audio = vec![Sample {
                duration: 1024,
                sync: true,
                cts: 0,
                data: Bytes::from_static(b"AAC"),
            }];
            let runs = [
                TrackRun {
                    track_id: VIDEO_TRACK,
                    base_time: 90000,
                    samples: &video,
                },
                TrackRun {
                    track_id: AUDIO_TRACK,
                    base_time: 48000,
                    samples: &audio,
                },
            ];
            let expected = before_kit(3, &runs);
            let part = encode_live_part(3, 90000, video, 48000, audio);
            assert_eq!(part.len(), len);
            assert_eq!(part.chunks().len(), if len < 16 * 1024 { 1 } else { 3 });
            assert_eq!(part.to_bytes(), expected);
        }
    }

    #[test]
    fn mixed_parts_match_at_inline_and_spill_boundaries() {
        let samples = vec![
            Sample {
                duration: 1024,
                cts: -12,
                sync: true,
                data: Bytes::from_static(b"frame")
            };
            96
        ];
        let video = TrackRun {
            track_id: VIDEO_TRACK,
            base_time: 1,
            samples: &samples[..6],
        };
        for count in [25, 26, 27, 96] {
            let audio = TrackRun {
                track_id: AUDIO_TRACK,
                base_time: 7,
                samples: &samples[..count],
            };
            for runs in [[video.clone(), audio.clone()], [audio, video.clone()]] {
                assert_eq!(
                    encode_part(2, &runs),
                    before_direct_mdat(2, &runs, false, None)
                );
                assert_eq!(
                    encode_native_recording_part_with_final_audio_duration(2, &runs, 17),
                    before_direct_mdat(2, &runs, true, Some(17))
                );
            }
        }
        assert!(encode_part(1, &[video.clone(), video.clone()]).is_empty());
        assert!(
            encode_part(
                1,
                &[TrackRun {
                    track_id: 3,
                    ..video
                }]
            )
            .is_empty()
        );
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
                        assert_eq!(actual, before_kit(sequence, runs));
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
