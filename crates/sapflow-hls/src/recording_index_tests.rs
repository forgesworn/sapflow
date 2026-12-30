//! [`RecordingIndex`] against files built as the recorder builds them. An
//! independent parser must find in the finished MP4 exactly the samples it
//! finds in the fragments: same bytes, same times.

use std::time::Duration;

use bytes::Bytes;
use mp4_atom::{Decode, Moof, Moov, StszSamples, Trak};

use crate::codec::{
    AacConfig, AudioConfig, Av1Config, H264Config, HevcConfig, OpusConfig, VideoConfig,
};
use crate::fmp4::{
    AUDIO_TRACK, Sample, TrackRun, VIDEO_TIMESCALE, VIDEO_TRACK, encode_part,
    init_segment_for_configs,
};
use crate::recorded_prefix_tests::recording_of;
use crate::recording_index::{IndexRefusal, RecordingIndex, RecordingTail, note};

/// One sample as a player sees it, in its track's timescale.
#[derive(Debug, Clone, PartialEq, Eq)]
struct Seen {
    decode: i64,
    shown: i64,
    duration: i64,
    sync: bool,
    data: Vec<u8>,
}

/// The samples of the video and the audio track.
type Tracks = [Vec<Seen>; 2];

/// Each top-level box: its kind, where it starts and where it ends.
fn boxes(file: &[u8]) -> Vec<([u8; 4], usize, usize)> {
    let (mut at, mut found) = (0, Vec::new());
    while at < file.len() {
        let word = |at: usize| file[at..at + 4].try_into().expect("four bytes");
        let size = match u32::from_be_bytes(word(at)) {
            1 => u64::from_be_bytes(file[at + 8..at + 16].try_into().expect("a long size")),
            size => u64::from(size),
        };
        let end = at + usize::try_from(size).expect("a size that fits");
        assert!(size >= 8 && end <= file.len(), "a whole box at {at}");
        found.push((word(at + 4), at, end));
        at = end;
    }
    found
}

/// What the fragments of `file` hold.
fn in_fragments(file: &[u8]) -> Tracks {
    let mut tracks = Tracks::default();
    for (kind, start, end) in boxes(file) {
        if &kind != b"moof" {
            continue;
        }
        let moof = Moof::decode(&mut &file[start..end]).expect("moof");
        for track in &moof.traf {
            let seen = &mut tracks[track.tfhd.track_id as usize - 1];
            let start_time = track.tfdt.as_ref().expect("tfdt").base_media_decode_time;
            let mut decode = i64::try_from(start_time).expect("a decode time");
            for run in &track.trun {
                let mut at = start + run.data_offset.expect("offset") as usize;
                for sample in run.samples.iter() {
                    let size = sample.size.expect("size") as usize;
                    let duration = i64::from(sample.duration.expect("duration"));
                    seen.push(Seen {
                        decode,
                        shown: decode + sample.cts.expect("offset"),
                        duration,
                        sync: sample.flags.expect("flags") & 0x0001_0000 == 0,
                        data: file[at..at + size].to_vec(),
                    });
                    at += size;
                    decode += duration;
                }
            }
        }
    }
    tracks
}

/// What the tables of an ordinary MP4 say it holds.
fn in_tables(file: &[u8], track: &Trak, timescale: u32) -> Vec<Seen> {
    let tables = &track.mdia.minf.stbl;
    let start = match track.edts.as_ref().and_then(|edts| edts.elst.as_ref()) {
        None => 0,
        Some(edits) => {
            let [empty, media] = &edits.entries[..] else {
                panic!("an empty edit and one of media");
            };
            assert_eq!(empty.media_time, None);
            let ticks = empty.segment_duration * u64::from(track.mdia.mdhd.timescale);
            assert_eq!(ticks % u64::from(timescale), 0, "no time is rounded");
            let skipped = media.media_time.expect("media time");
            i64::try_from(ticks / u64::from(timescale)).expect("ticks")
                - i64::try_from(skipped).expect("ticks")
        }
    };
    let StszSamples::Different { sizes } = &tables.stsz.samples else {
        panic!("a size for each sample");
    };
    let mut durations = tables.stts.entries.iter().flat_map(|run| {
        std::iter::repeat_n(i64::from(run.sample_delta), run.sample_count as usize)
    });
    let mut offsets = tables.ctts.iter().flat_map(|table| {
        table
            .entries
            .iter()
            .flat_map(|run| std::iter::repeat_n(run.sample_offset, run.sample_count as usize))
    });
    let chunks = &tables.co64.as_ref().expect("64-bit offsets").entries;
    let (mut decode, mut number, mut seen) = (start, 0, Vec::new());
    for (chunk, offset) in (1u32..).zip(chunks) {
        let run = tables
            .stsc
            .entries
            .iter()
            .rfind(|run| run.first_chunk <= chunk)
            .expect("a chunk's samples");
        assert_eq!(run.sample_description_index, 1);
        let mut at = usize::try_from(*offset).expect("an offset");
        for _ in 0..run.samples_per_chunk {
            let size = sizes[number] as usize;
            let duration = durations.next().expect("a duration");
            let offset = match &tables.ctts {
                Some(_) => offsets.next().expect("a composition offset"),
                None => 0,
            };
            number += 1;
            seen.push(Seen {
                decode,
                shown: decode + offset,
                duration,
                sync: tables
                    .stss
                    .as_ref()
                    .is_none_or(|table| table.entries.contains(&(number as u32))),
                data: file[at..at + size].to_vec(),
            });
            at += size;
            decode += duration;
        }
    }
    assert_eq!(number, sizes.len(), "every size used");
    assert_eq!((durations.next(), offsets.next()), (None, None));
    seen
}

fn tail(
    header: &[u8],
    fragments: &[&[u8]],
    audio_rate: Option<u32>,
) -> Result<RecordingTail, IndexRefusal> {
    let mut index = RecordingIndex::new(header.len(), audio_rate, usize::MAX);
    for fragment in fragments {
        index.add(fragment);
    }
    index.finish(header)
}

/// Finishes a recording and compares what an independent parser finds in it
/// with what the same parser found in its fragments. Returns the new `moov`.
fn finished(header: &[u8], fragments: &[&[u8]], audio_rate: Option<u32>) -> Moov {
    let mut file = header.to_vec();
    for fragment in fragments {
        file.extend_from_slice(fragment);
    }
    let mut expected = in_fragments(&file);
    let tail = tail(header, fragments, audio_rate).expect("an index");
    assert_eq!(tail.end, file.len() as u64);

    // Between the two writes it is still the file it was, and a box to skip.
    file.extend_from_slice(&tail.append);
    assert_eq!(in_fragments(&file), expected);
    assert_eq!(&boxes(&file).last().expect("a box").0, b"free");

    let switch_at = usize::try_from(tail.switch_at).expect("an offset");
    file[switch_at..switch_at + 16].copy_from_slice(&tail.switch);
    let layout = boxes(&file);
    let kinds: Vec<_> = layout.iter().map(|(kind, ..)| kind).collect();
    assert_eq!(kinds, [b"ftyp", b"mdat", b"moov"]);
    let (_, start, end) = layout[2];
    assert_eq!(end, file.len());
    let moov = Moov::decode(&mut &file[start..end]).expect("moov");
    assert!(moov.mvex.is_none(), "no fragments are promised");

    let mut longest = 0;
    let mut expected_tracks = 0;
    for (id, expected) in (1..).zip(&mut expected) {
        let track = moov.trak.iter().find(|track| track.tkhd.track_id == id);
        assert_eq!(track.is_some(), !expected.is_empty());
        let Some(track) = track else { continue };
        expected_tracks += 1;
        // How long the track lasts, by the samples' own durations.
        let until = expected
            .iter()
            .map(|sample| {
                sample.duration
                    + sample.shown.max(if expected[0].decode == 0 {
                        sample.decode
                    } else {
                        0
                    })
            })
            .max()
            .expect("samples") as u64;
        let rate = u64::from(track.mdia.mdhd.timescale);
        let timescale = u64::from(moov.mvhd.timescale);
        assert_eq!(track.tkhd.duration * rate, until * timescale);
        assert!(track.tkhd.enabled);
        longest = longest.max(track.tkhd.duration);
        // In the tables a sample lasts until the next one.
        for next in 1..expected.len() {
            expected[next - 1].duration = expected[next].decode - expected[next - 1].decode;
        }
        assert_eq!(&in_tables(&file, track, moov.mvhd.timescale), expected);
    }
    assert_eq!(moov.trak.len(), expected_tracks);
    assert_eq!(moov.mvhd.duration, longest);
    moov
}

fn h264() -> VideoConfig {
    let sps = [
        0x67, 0x4d, 0x40, 0x0d, 0xec, 0xa0, 0xa0, 0xcf, 0xcf, 0x80, 0x88, 0x00, 0x00, 0x03, 0x00,
        0x08, 0x00, 0x00, 0x03, 0x01, 0xe0, 0x78, 0xa1, 0x4c, 0xb0,
    ];
    VideoConfig::H264(H264Config::new(&sps, &[0x68, 0xef, 0xbc, 0x80]).expect("H.264"))
}

fn hevc() -> VideoConfig {
    let vps = [
        0x40, 0x01, 0x0c, 0x01, 0xff, 0xff, 0x01, 0x60, 0x00, 0x00, 0x03, 0x00, 0x90, 0x00, 0x00,
        0x03, 0x00, 0x00, 0x03, 0x00, 0x1e, 0x95, 0x98, 0x09,
    ];
    let sps = [
        0x42, 0x01, 0x01, 0x01, 0x60, 0x00, 0x00, 0x03, 0x00, 0x90, 0x00, 0x00, 0x03, 0x00, 0x00,
        0x03, 0x00, 0x1e, 0xa0, 0x14, 0x20, 0x79, 0x65, 0x95, 0x9a, 0x49, 0x32, 0xbc, 0x05, 0xa0,
        0x20, 0x00, 0x00, 0x03, 0x00, 0x20, 0x00, 0x00, 0x03, 0x03, 0x21,
    ];
    let pps = [0x44, 0x01, 0xc1, 0x72, 0xb4, 0x62, 0x40];
    VideoConfig::Hevc(HevcConfig::from_parameter_sets(&vps, &sps, &pps).expect("HEVC"))
}

fn av1() -> VideoConfig {
    let sequence = [
        0x0a, 0x0a, 0x00, 0x00, 0x00, 0x03, 0xb4, 0xff, 0x70, 0x0b, 0xe0, 0x01,
    ];
    VideoConfig::Av1(Av1Config::from_sequence_header_obu(&sequence).expect("AV1"))
}

/// AAC-LC in stereo, at 48 or 44.1 kHz.
fn aac(rate: u32) -> AudioConfig {
    let config = if rate == 48_000 {
        [0x11, 0x90]
    } else {
        [0x12, 0x10]
    };
    let config = AacConfig::from_audio_specific_config(&config).expect("AAC");
    assert_eq!(config.sample_rate, rate);
    AudioConfig::Aac(config)
}

fn header(video: Option<&VideoConfig>, audio: Option<&AudioConfig>) -> Bytes {
    init_segment_for_configs(video, audio, Duration::from_secs(3)).expect("a header")
}

/// Samples of `duration` with the given composition offsets, the first a sync
/// sample, their bytes all different.
fn samples(duration: u32, offsets: &[i32]) -> Vec<Sample> {
    (0u8..)
        .zip(offsets)
        .map(|(number, cts)| Sample {
            duration,
            cts: *cts,
            sync: number == 0,
            data: Bytes::from(vec![number.wrapping_mul(37); 5 + usize::from(number % 7)]),
        })
        .collect()
}

fn sync(mut samples: Vec<Sample>) -> Vec<Sample> {
    for sample in &mut samples {
        sample.sync = true;
    }
    samples
}

/// A fragment with a run for each track: its number, when it starts, and its
/// samples.
fn fragment(sequence: u32, runs: &[(u32, u64, &[Sample])]) -> Bytes {
    let runs: Vec<_> = runs
        .iter()
        .map(|(track_id, base_time, samples)| TrackRun {
            track_id: *track_id,
            base_time: *base_time,
            samples,
        })
        .collect();
    encode_part(sequence, &runs)
}

#[test]
fn a_recorded_show_keeps_every_sample_and_time() {
    for show in [
        &include_bytes!("../tests/fixtures/testsrc-3s.ts")[..],
        include_bytes!("../tests/fixtures/audio-44k1-stereo.ts"),
        include_bytes!("../tests/fixtures/audio-48k-mono.ts"),
        include_bytes!("../tests/fixtures/transport-loss-6s.ts"),
    ] {
        let show = recording_of(show);
        let mut at = boxes(&show.bytes)[1].2;
        let (header, mut fragments) = (&show.bytes[..at], Vec::new());
        for (end, _) in &show.ends {
            let end = usize::try_from(*end).expect("an offset");
            fragments.push(&show.bytes[at..end]);
            at = end;
        }
        finished(header, &fragments, show.audio_rate);
    }
}

#[test]
fn late_video_with_b_frames_keeps_its_place_against_the_sound() {
    let (video, audio) = (h264(), aac(48_000));
    let header = header(Some(&video), Some(&audio));
    // Decoded from 4,500 but first shown at 10,500: two frames of reordering.
    let first = samples(3_000, &[6_000, 12_000, 3_000, 0, 6_000, 9_000]);
    let second = samples(3_000, &[6_000, 9_000, 3_000]);
    let sound = sync(samples(1_024, &[0; 9]));
    let fragments = [
        fragment(1, &[(VIDEO_TRACK, 4_500, &first), (AUDIO_TRACK, 0, &sound)]),
        fragment(
            2,
            &[(VIDEO_TRACK, 22_500, &second), (AUDIO_TRACK, 9_216, &sound)],
        ),
    ];
    let moov = finished(&header, &[&fragments[0], &fragments[1]], Some(48_000));
    assert_eq!(moov.mvhd.timescale, 720_000, "a multiple of both clocks");
    let [video, audio] = &moov.trak[..] else {
        panic!("two tracks");
    };
    let edits = &video
        .edts
        .as_ref()
        .expect("edts")
        .elst
        .as_ref()
        .expect("elst")
        .entries;
    assert_eq!(edits[0].segment_duration, 10_500 * 8);
    assert_eq!(edits[1].media_time, Some(6_000));
    assert!(audio.edts.is_none(), "it starts with the file");
    assert_eq!(
        video.mdia.minf.stbl.stss.as_ref().expect("stss").entries,
        [1, 7]
    );
}

#[test]
fn reordered_video_from_the_start_and_late_sound() {
    let (video, audio) = (h264(), aac(44_100));
    let header = header(Some(&video), Some(&audio));
    let pictures = samples(3_003, &[6_006, 12_012, 3_003, 0]);
    let sound = sync(samples(1_024, &[0; 5]));
    let fragments = [
        fragment(1, &[(VIDEO_TRACK, 0, &pictures)]),
        fragment(
            2,
            &[
                (VIDEO_TRACK, 12_012, &pictures),
                (AUDIO_TRACK, 5_887, &sound),
            ],
        ),
        fragment(3, &[(AUDIO_TRACK, 11_007, &sound)]),
    ];
    let fragments: Vec<_> = fragments.iter().map(|fragment| &fragment[..]).collect();
    let moov = finished(&header, &fragments, Some(44_100));
    assert_eq!(moov.mvhd.timescale, 4_410_000);
    assert!(moov.trak[0].edts.is_none(), "its own clock is the file's");
    assert!(moov.trak[1].edts.is_some());
}

#[test]
fn a_gap_holds_the_last_sample_and_an_overlap_shortens_it() {
    let (video, audio) = (h264(), aac(48_000));
    let header = header(Some(&video), Some(&audio));
    let pictures = samples(3_000, &[0; 5]);
    let sound = sync(samples(1_024, &[0; 8]));
    let fragments = [
        fragment(1, &[(VIDEO_TRACK, 0, &pictures), (AUDIO_TRACK, 0, &sound)]),
        // Fifteen seconds without either.
        fragment(
            2,
            &[
                (VIDEO_TRACK, 1_365_000, &pictures),
                (AUDIO_TRACK, 728_192, &sound),
            ],
        ),
        // The last picture before this lasted a third as long as it claimed.
        fragment(
            3,
            &[
                (VIDEO_TRACK, 1_378_000, &pictures),
                (AUDIO_TRACK, 736_384, &sound),
            ],
        ),
    ];
    let fragments: Vec<_> = fragments.iter().map(|fragment| &fragment[..]).collect();
    let moov = finished(&header, &fragments, Some(48_000));
    let deltas: Vec<_> = moov.trak[0]
        .mdia
        .minf
        .stbl
        .stts
        .entries
        .iter()
        .map(|run| (run.sample_count, run.sample_delta))
        .collect();
    assert_eq!(
        deltas,
        [
            (4, 3_000),
            (1, 1_353_000),
            (4, 3_000),
            (1, 1_000),
            (5, 3_000)
        ]
    );
}

#[test]
fn every_codec_and_a_track_on_its_own() {
    for video in [h264(), hevc(), av1()] {
        let header = header(Some(&video), None);
        let pictures = samples(1_500, &[0; 6]);
        let part = fragment(1, &[(VIDEO_TRACK, 0, &pictures)]);
        let moov = finished(&header, &[&part], None);
        assert_eq!(moov.mvhd.timescale, VIDEO_TIMESCALE);
        assert!(
            moov.trak[0].mdia.minf.stbl.ctts.is_none(),
            "nothing reordered"
        );
    }
    for audio in [
        aac(44_100),
        aac(48_000),
        AudioConfig::Opus(OpusConfig::STEREO),
    ] {
        let header = header(None, Some(&audio));
        let sound = sync(samples(960, &[0; 7]));
        let one = &sound[..1];
        let parts = [
            fragment(1, &[(AUDIO_TRACK, 0, &sound)]),
            // The fragment writer's other form, for a sample alone.
            fragment(2, &[(AUDIO_TRACK, 6_720, one)]),
        ];
        let moov = finished(&header, &[&parts[0], &parts[1]], Some(audio.sample_rate()));
        assert_eq!(moov.mvhd.timescale, audio.sample_rate());
        assert!(
            moov.trak[0].mdia.minf.stbl.stss.is_none(),
            "all are sync samples"
        );
    }
}

#[test]
fn a_picture_shown_before_it_is_decoded_keeps_its_time() {
    let video = h264();
    let header = header(Some(&video), None);
    let pictures = samples(3_000, &[3_000, 3_000, -1_500, 0]);
    let part = fragment(1, &[(VIDEO_TRACK, 0, &pictures)]);
    let moov = finished(&header, &[&part], None);
    let offsets = moov.trak[0].mdia.minf.stbl.ctts.as_ref().expect("ctts");
    assert_eq!(offsets.entries[1].sample_offset, -1_500);

    // Before the first sample's decode time there is nothing to start from.
    let early = samples(3_000, &[-1, 3_000]);
    let part = fragment(1, &[(VIDEO_TRACK, 9_000, &early)]);
    assert_eq!(
        tail(&header, &[&part], None),
        Err(IndexRefusal::Unsupported)
    );
}

#[test]
fn a_recording_it_cannot_describe_keeps_its_fragments() {
    let (video, audio) = (h264(), aac(48_000));
    let both = header(Some(&video), Some(&audio));
    let pictures = samples(3_000, &[0; 5]);
    let sound = sync(samples(1_024, &[0; 8]));
    let picture = |sequence, at| fragment(sequence, &[(VIDEO_TRACK, at, &pictures)]);
    let first = fragment(1, &[(VIDEO_TRACK, 0, &pictures), (AUDIO_TRACK, 0, &sound)]);

    // Sound was promised and never came, or the other way about.
    assert_eq!(
        tail(&both, &[&picture(1, 0)], Some(48_000)),
        Err(IndexRefusal::EmptyTrack)
    );
    assert_eq!(
        tail(&both, &[], Some(48_000)),
        Err(IndexRefusal::EmptyTrack)
    );
    assert_eq!(
        tail(&header(Some(&video), None), &[&first], Some(48_000)),
        Err(IndexRefusal::Unsupported)
    );
    // The clock in the header is not the clock of the samples.
    assert_eq!(
        tail(&both, &[&first], Some(44_100)),
        Err(IndexRefusal::Unsupported)
    );
    // Back to the last sample's own time, or before it.
    for at in [12_000, 11_999, 0] {
        assert_eq!(
            tail(&both, &[&first, &picture(2, at)], Some(48_000)),
            Err(IndexRefusal::DecodeOrder)
        );
    }
    // A sample that takes no time cannot be told from the next.
    let still = samples(0, &[0; 2]);
    let still = fragment(2, &[(VIDEO_TRACK, 15_000, &still)]);
    assert_eq!(
        tail(&both, &[&first, &still], Some(48_000)),
        Err(IndexRefusal::DecodeOrder)
    );
    // A gap longer than a table entry holds.
    assert_eq!(
        tail(&both, &[&first, &picture(2, 1 << 33)], Some(48_000)),
        Err(IndexRefusal::Unsupported)
    );
}

#[test]
fn a_fragment_that_is_not_ours_is_refused() {
    let video = h264();
    let header = header(Some(&video), None);
    let pictures = samples(3_000, &[0; 5]);
    let whole = fragment(1, &[(VIDEO_TRACK, 0, &pictures)]);
    assert!(tail(&header, &[&whole], None).is_ok());
    for cut in 0..whole.len() {
        assert_eq!(
            tail(&header, &[&whole[..cut]], None),
            Err(IndexRefusal::Unsupported),
            "cut at {cut}"
        );
    }
    let longer = [&whole[..], b"\0\0\0\x08free"].concat();
    assert_eq!(
        tail(&header, &[&longer], None),
        Err(IndexRefusal::Unsupported)
    );
    // Once refused, later fragments do not bring it back.
    assert_eq!(
        tail(&header, &[&longer, &whole], None),
        Err(IndexRefusal::Unsupported)
    );
    // Sizes that run past the media, one sample at a time.
    let sizes: Vec<_> = (0..whole.len() - 4)
        .filter(|at| whole[*at..].starts_with(&[0, 0, 0x0b, 0xb8, 0, 0, 0]))
        .map(|at| at + 4)
        .collect();
    assert_eq!(sizes.len(), pictures.len());
    for at in sizes {
        let mut wrong = whole.to_vec();
        wrong[at] = 0xff;
        assert_eq!(
            tail(&header, &[&wrong], None),
            Err(IndexRefusal::Unsupported)
        );
    }
}

#[test]
fn only_the_header_it_was_written_with_is_rewritten() {
    let video = h264();
    let header = header(Some(&video), None);
    let pictures = samples(3_000, &[0; 5]);
    let part = fragment(1, &[(VIDEO_TRACK, 0, &pictures)]);
    let refused = |changed: &[u8]| {
        let mut index = RecordingIndex::new(header.len(), None, usize::MAX);
        index.add(&part);
        assert_eq!(index.finish(changed), Err(IndexRefusal::Unsupported));
    };
    for cut in 0..header.len() {
        refused(&header[..cut]);
    }
    refused(&[&header[..], b"\0\0\0\x08free"].concat());
    // Every box this reads must be there under its own name.
    let kinds = [
        "ftyp", "moov", "mvhd", "trak", "tkhd", "mdia", "mdhd", "hdlr", "minf", "vmhd", "dinf",
        "stbl", "stsd", "stts", "stsc", "stsz", "stco",
    ];
    for kind in kinds {
        let mut changed = header.to_vec();
        let at = changed
            .windows(4)
            .position(|name| name == kind.as_bytes())
            .expect("the box");
        changed[at] ^= 0x20;
        refused(&changed);
    }
}

#[test]
fn a_growing_table_takes_little_more_than_its_length() {
    let mut table = Vec::new();
    let mut moves = 0;
    for number in 0..500_000u32 {
        let before = table.capacity();
        note(&mut table, &number.to_be_bytes());
        moves += usize::from(table.capacity() != before);
        assert!(table.capacity() <= table.len() + table.len() / 8 + 256);
    }
    assert_eq!(table[table.len() - 4..], 499_999u32.to_be_bytes());
    assert!(moves < 100, "{moves}");
}

#[test]
fn tables_past_the_limit_are_dropped() {
    let video = h264();
    let header = header(Some(&video), None);
    let pictures = samples(3_000, &[0; 50]);
    let parts: Vec<_> = (0..20)
        .map(|part| fragment(part, &[(VIDEO_TRACK, u64::from(part) * 150_000, &pictures)]))
        .collect();
    let mut index = RecordingIndex::new(header.len(), None, usize::MAX);
    for part in &parts {
        index.add(part);
    }
    // A size for each sample, then an offset and a sync sample for each part.
    let held = index.bytes();
    assert_eq!(held, 20 * (50 * 4 + 8 + 4) + 12);
    for (limit, fits) in [(held, true), (held - 1, false)] {
        let mut index = RecordingIndex::new(header.len(), None, limit);
        for part in &parts {
            index.add(part);
        }
        assert_eq!(index.bytes(), if fits { held } else { 0 });
        let finished = index.finish(&header);
        assert_eq!(finished.is_ok(), fits);
        assert_eq!(finished.err(), (!fits).then_some(IndexRefusal::TooLarge));
    }
    // The first reason stands.
    let mut index = RecordingIndex::new(header.len(), None, 0);
    index.add(&parts[0]);
    index.refuse(IndexRefusal::DecodeOrder);
    assert_eq!(index.finish(&header), Err(IndexRefusal::TooLarge));
    assert_eq!(IndexRefusal::TooLarge.as_str(), "too-large");
}
