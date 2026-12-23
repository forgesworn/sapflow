//! A connection carries one picture and one sound. A second video track is
//! refused; the first audio track plays and any other is ignored.
//!
//! The streams are the recorded fixture with its PMT rewritten and its own
//! packets copied to other PIDs, so no external tool is needed.

use std::time::SystemTime;

use crate::mpegts_kit::{
    ContinuityCounter, PacketHeader, Pid, PmtStream, StreamType, TS_PACKET_SIZE, write_pmt,
};
use crate::{FlvIngest, IngestError, MuxerConfig, PartLookup, TsIngest};

const FIXTURE: &[u8] = include_bytes!("../tests/fixtures/testsrc-3s.ts");
const NOW: SystemTime = SystemTime::UNIX_EPOCH;

const PMT: u16 = 0x1000;
const VIDEO: u16 = 0x100;
const AUDIO: u16 = 0x101;
const SPARE: u16 = 0x102;
/// PMTs in the fixture.
const PMTS: usize = 30;

const H264: (StreamType, u16) = (StreamType::H264, VIDEO);
const AAC: (StreamType, u16) = (StreamType::AdtsAac, AUDIO);
const SPARE_AAC: (StreamType, u16) = (StreamType::AdtsAac, SPARE);

fn pid_of(packet: &[u8]) -> u16 {
    (u16::from(packet[1] & 0x1f) << 8) | u16::from(packet[2])
}

fn moved(packet: &[u8], pid: u16) -> Vec<u8> {
    let mut packet = packet.to_vec();
    packet[1] = (packet[1] & 0xe0) | (pid >> 8) as u8;
    packet[2] = pid as u8;
    packet
}

/// A copy of `packet` on `pid` whose sound differs from the original: its
/// last byte changes, unless that belongs to a 7-byte ADTS header.
fn altered(packet: &[u8], pid: u16) -> Vec<u8> {
    let mut packet = moved(packet, pid);
    let end = &packet[TS_PACKET_SIZE - 7..];
    if !end.windows(2).any(|w| w == [0xff, 0xf1]) && end[6] != 0xff {
        packet[TS_PACKET_SIZE - 1] ^= 0x55;
    }
    packet
}

fn descriptor(stream_type: StreamType) -> &'static [u8] {
    match stream_type {
        StreamType::Av1 => &[0x05, 4, b'A', b'V', b'0', b'1'],
        StreamType::Opus => &[0x05, 4, b'O', b'p', b'u', b's', 0x7f, 2, 0x80, 2],
        _ => &[],
    }
}

fn pmt(original: &[u8], tracks: &[(StreamType, u16)]) -> Vec<u8> {
    let mut packet = [0xffu8; TS_PACKET_SIZE];
    let mut header = PacketHeader::new(Pid::new(PMT).expect("PID"));
    header.payload_unit_start_indicator = true;
    header.continuity_counter = ContinuityCounter::from_u8(original[3] & 0x0f).expect("counter");
    let streams: Vec<_> = tracks
        .iter()
        .map(|&(stream_type, pid)| {
            PmtStream::new(
                stream_type,
                Pid::new(pid).expect("PID"),
                descriptor(stream_type),
            )
        })
        .collect();
    let pcr = Pid::new(VIDEO).expect("PID");
    write_pmt(&mut packet, header, 1, 0, Some(pcr), &streams).expect("PMT");
    packet.to_vec()
}

/// The fixture with its PMTs replaced by `tables`, each for an equal share of
/// the stream, and each other packet by what `edit(PMTs so far, packet)` gives.
fn stream(
    tables: &[&[(StreamType, u16)]],
    mut edit: impl FnMut(usize, &[u8]) -> Vec<Vec<u8>>,
) -> Vec<u8> {
    let mut out = Vec::new();
    let mut pmts = 0;
    for packet in FIXTURE.chunks_exact(TS_PACKET_SIZE) {
        if pid_of(packet) == PMT {
            out.extend(pmt(packet, tables[pmts * tables.len() / PMTS]));
            pmts += 1;
        } else {
            for packet in edit(pmts, packet) {
                out.extend(packet);
            }
        }
    }
    assert_eq!(pmts, PMTS);
    out
}

/// Each audio packet is preceded by an altered copy on [`SPARE`], so the
/// spare track always arrives first.
fn with_spare(tables: &[&[(StreamType, u16)]]) -> Vec<u8> {
    stream(tables, |_, packet| match pid_of(packet) {
        AUDIO => vec![altered(packet, SPARE), packet.to_vec()],
        _ => vec![packet.to_vec()],
    })
}

fn ingest(mut ingest: TsIngest, ts: &[u8]) -> Result<Vec<u8>, IngestError> {
    let mut loss = false;
    for chunk in ts.chunks(7 * TS_PACKET_SIZE) {
        loss |= ingest.push(chunk, NOW)?.media_loss;
    }
    loss |= ingest.finish_after_clean_close(NOW)?.media_loss;
    assert!(!loss, "an ignored track is not lost media");
    let muxer = ingest.muxer().expect("the stream started");
    let mut out = muxer.init().to_vec();
    for id in 0..muxer.next_part_id() {
        let PartLookup::Found(part) = muxer.part(id) else {
            panic!("part {id} was evicted");
        };
        out.extend_from_slice(&part.data);
    }
    Ok(out)
}

fn played(ts: &[u8]) -> Result<Vec<u8>, IngestError> {
    ingest(TsIngest::new(MuxerConfig::default()), ts)
}

/// What the fixture's own two tracks give, alone.
fn control() -> Vec<u8> {
    played(&stream(&[&[H264, AAC]], |_, p| vec![p.to_vec()])).expect("the fixture plays")
}

#[test]
fn a_second_video_track_is_refused() {
    for second in [StreamType::H264, StreamType::Hevc, StreamType::Av1] {
        let table = [H264, (second, SPARE), AAC];
        let ts = stream(&[&table], |_, packet| match pid_of(packet) {
            VIDEO => vec![packet.to_vec(), moved(packet, SPARE)],
            _ => vec![packet.to_vec()],
        });
        assert_eq!(
            played(&ts),
            Err(IngestError::SeveralVideoTracks),
            "{second:?}"
        );
    }
}

#[test]
fn a_second_video_track_that_is_never_h264_keeps_its_own_error() {
    let table = [H264, (StreamType::Mpeg2Video, SPARE), AAC];
    let ts = stream(&[&table], |_, packet| vec![packet.to_vec()]);
    assert_eq!(played(&ts), Err(IngestError::UnsupportedVideo));

    let table = [H264, (StreamType::Hevc, SPARE), AAC];
    let ts = stream(&[&table], |_, packet| vec![packet.to_vec()]);
    let only = TsIngest::new(MuxerConfig::default()).with_h264_aac_only(true);
    assert_eq!(ingest(only, &ts), Err(IngestError::UnsupportedVideo));
}

#[test]
fn a_track_listed_twice_is_one_track() {
    let ts = stream(&[&[H264, H264, AAC, AAC]], |_, p| vec![p.to_vec()]);
    assert_eq!(played(&ts), Ok(control()));
}

#[test]
fn the_first_audio_track_listed_plays_and_the_other_is_ignored() {
    let control = control();
    assert_eq!(
        played(&with_spare(&[&[H264, AAC, SPARE_AAC]])),
        Ok(control.clone())
    );

    // Listed the other way round, the other track plays, and alone.
    let other = played(&stream(&[&[H264, SPARE_AAC]], |_, p| match pid_of(p) {
        AUDIO => vec![altered(p, SPARE)],
        _ => vec![p.to_vec()],
    }));
    assert_ne!(other, Ok(control), "the two tracks differ");
    assert_eq!(played(&with_spare(&[&[H264, SPARE_AAC, AAC]])), other);
}

#[test]
fn a_spare_audio_track_of_another_codec_is_ignored() {
    for spare in [
        StreamType::Opus,
        StreamType::LatmAac,
        StreamType::Other(0x03),
    ] {
        let ts = with_spare(&[&[H264, AAC, (spare, SPARE)]]);
        assert_eq!(played(&ts), Ok(control()), "{spare:?} second");
    }
    // Codecs that cannot be played never take the place of one that can.
    for spare in [StreamType::LatmAac, StreamType::Other(0x03)] {
        let ts = with_spare(&[&[H264, (spare, SPARE), AAC]]);
        assert_eq!(played(&ts), Ok(control()), "{spare:?} first");
    }
    let ts = with_spare(&[&[H264, (StreamType::Opus, SPARE), AAC]]);
    let only = TsIngest::new(MuxerConfig::default()).with_h264_aac_only(true);
    assert_eq!(ingest(only, &ts), Ok(control()), "Opus first, switched off");
}

#[test]
fn reordering_the_tracks_keeps_the_one_already_playing() {
    let first: &[_] = &[H264, AAC, SPARE_AAC];
    let then: &[_] = &[H264, SPARE_AAC, AAC];
    assert_eq!(played(&with_spare(&[first, then])), Ok(control()));
}

#[test]
fn the_only_audio_track_is_followed_to_another_pid() {
    let before: &[_] = &[H264, AAC];
    let after: &[_] = &[H264, SPARE_AAC];
    let mut frames = [0usize; 2];
    let ts = stream(&[before, after], |pmts, packet| {
        if pid_of(packet) != AUDIO {
            return vec![packet.to_vec()];
        }
        let late = pmts > PMTS / 2;
        frames[usize::from(late)] += usize::from(packet[1] & 0x40 != 0);
        vec![moved(packet, if late { SPARE } else { AUDIO })]
    });
    assert!(frames.iter().all(|&n| n > 2), "{frames:?}");
    let mut ingest = TsIngest::new(MuxerConfig::default());
    for chunk in ts.chunks(7 * TS_PACKET_SIZE) {
        ingest
            .push(chunk, NOW)
            .expect("the moved track is accepted");
    }
    ingest.finish_after_clean_close(NOW).expect("clean end");
    let audio_end = |ingest: &TsIngest| ingest.muxer().expect("started").next_part_id();
    let mut whole = TsIngest::new(MuxerConfig::default());
    for chunk in FIXTURE.chunks(7 * TS_PACKET_SIZE) {
        whole.push(chunk, NOW).expect("fixture");
    }
    whole.finish_after_clean_close(NOW).expect("clean end");
    assert_eq!(audio_end(&ingest), audio_end(&whole));
}

#[test]
fn tracks_that_cannot_be_played_are_still_refused_alone() {
    let ts = stream(&[&[(StreamType::Mpeg2Video, VIDEO), AAC]], |_, p| {
        vec![p.to_vec()]
    });
    assert_eq!(played(&ts), Err(IngestError::UnsupportedVideo));
    let ts = stream(
        &[&[(StreamType::Other(0x03), AUDIO)]],
        |_, packet| match pid_of(packet) {
            VIDEO => vec![],
            _ => vec![packet.to_vec()],
        },
    );
    assert_eq!(played(&ts), Err(IngestError::InvalidTracks));
}

/// Enhanced RTMP sends the first track as ordinary tags and each further one
/// as multitrack tags: type, then track type and packet type, then the
/// FourCC and the track number.
#[test]
fn rtmp_refuses_a_second_video_track_and_ignores_a_second_audio_track() {
    let mut flv = FlvIngest::new(MuxerConfig::default());
    let update = flv
        .audio_at(0, &[0x95, 0x00, b'm', b'p', b'4', b'a', 1, 0x12, 0x10], NOW)
        .expect("a second audio track is ignored");
    assert_eq!(update, crate::Update::default());
    assert_eq!(
        flv.video(0, &[0x96, 0x00, b'a', b'v', b'c', b'1', 1, 1, 2, 3], NOW),
        Err(IngestError::SeveralVideoTracks)
    );
}
