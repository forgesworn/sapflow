//! Millisecond-quantised, interleaved RTMP as seen with a 30 fps publisher.
//! Opaque packet markers check the actual fragments, not codec decoding.
use super::*;
use crate::fmp4::{AUDIO_TRACK, VIDEO_TRACK};
use crate::muxer::LEADING_GAPS;
use mp4_atom::Decode;

const NOW: SystemTime = SystemTime::UNIX_EPOCH;

fn setup(ing: &mut FlvIngest, asc: &[u8]) {
    let video = crate::muxer::tests::video();
    ing.es.parameter_sets(Some(video.sps), Some(video.pps));
    let mut tag = vec![0xaf, 0];
    tag.extend(asc);
    ing.audio_at(0, &tag, NOW).expect("AAC config");
}

fn send(ing: &mut FlvIngest, frames: u32, audio: u32, lead: u32) {
    let mut tags = Vec::new();
    for i in 0..frames {
        let nal = if i % 30 == 0 { 0x65 } else { 0x41 };
        tags.push((
            lead + (i * 1000 + 15) / 30,
            true,
            vec![0x17, 1, 0, 0, 0, 0, 0, 0, 2, nal, i as u8],
        ));
    }
    let rate = ing.audio_config().expect("configured audio").sample_rate;
    for i in 0..audio {
        tags.push((i * 1_024_000 / rate, false, vec![0xaf, 1, i as u8]));
    }
    tags.sort_by_key(|tag| tag.0);
    let mut rules = crate::playlist::RuleCheck::default();
    for (ms, video, tag) in tags {
        let update = if video {
            ing.video(ms, &tag, NOW)
        } else {
            ing.audio_at(ms, &tag, NOW)
        }
        .expect("supported packet");
        if update.any()
            && let Some(m) = ing.muxer()
            && m.has_content()
        {
            rules
                .check(&crate::playlist::media(m, "mixed"))
                .expect("valid live playlist");
        }
    }
}

fn packets(ing: &FlvIngest, track: u32) -> Vec<(u64, u32, u8)> {
    let m = ing.muxer().expect("mixed muxer");
    crate::playlist::RuleCheck::default()
        .check(&crate::playlist::media(m, "mixed"))
        .expect("valid closed playlist");
    let mut packets = Vec::new();
    for id in 0..m.next_part_id() {
        let crate::PartLookup::Found(part) = m.part(id) else {
            panic!("missing part")
        };
        let wire = part.data.to_bytes();
        let moof = mp4_atom::Moof::decode(&mut wire.as_ref()).expect("actual fragment");
        for traf in moof.traf.iter().filter(|t| t.tfhd.track_id == track) {
            let mut at = traf
                .tfdt
                .as_ref()
                .expect("track base")
                .base_media_decode_time;
            for run in &traf.trun {
                let mut offset = run.data_offset.expect("sample offset") as usize;
                for entry in &run.entries {
                    offset += entry.size.expect("sample size") as usize;
                    let duration = entry.duration.expect("sample duration");
                    packets.push((at, duration, wire[offset - 1]));
                    at += u64::from(duration);
                }
            }
        }
    }
    packets
}

#[test]
fn mixed_rtmp_keeps_the_aac_lead_and_frames_before_the_second_picture() {
    let mut ing = FlvIngest::new(MuxerConfig::default());
    setup(&mut ing, &[0x11, 0x88, 0x56, 0xe5, 0]);
    send(&mut ing, 60, 95, 21);
    let audio = packets(&ing, AUDIO_TRACK);
    assert_eq!(
        &audio[..3],
        &[(0, 1008, 0), (1008, 1008, 1), (2016, 1056, 2)]
    );
    assert_eq!(packets(&ing, VIDEO_TRACK)[0].0, 21 * 90);
    assert_eq!(
        ing.muxer()
            .expect("mixed muxer")
            .segment(LEADING_GAPS)
            .expect("first segment")
            .duration
            .as_millis(),
        1021
    );
}

#[test]
fn mixed_rtmp_retains_the_complete_aac_tail_once() {
    let mut ing = FlvIngest::new(MuxerConfig::default());
    setup(&mut ing, &[0x11, 0x88]);
    send(&mut ing, 60, 95, 21);
    assert!(ing.finish(NOW).segment);
    let audio = packets(&ing, AUDIO_TRACK);
    assert_eq!(audio.last().expect("last packet").2, 94);
    assert_eq!(audio.last().expect("last packet").1, 1024);
    assert_eq!(audio.len(), 95);
    assert!(
        audio
            .windows(2)
            .all(|p| p[0].0 + u64::from(p[0].1) == p[1].0)
    );
    let video = packets(&ing, VIDEO_TRACK);
    assert_eq!(video.len(), 60);
    assert_eq!(
        video.last().expect("last packet").0 + u64::from(video.last().expect("last packet").1),
        (audio.last().expect("last packet").0 + 1024) * 90 / 48
    );
}

#[test]
fn rtmp_reconnect_keeps_the_first_sample_at_a_fractional_audio_boundary() {
    let mut first = FlvIngest::new(MuxerConfig::default());
    let asc = [0x12, 0x10]; // 44.1 kHz stereo
    setup(&mut first, &asc);
    send(&mut first, 60, 88, 23);
    assert!(first.finish(NOW).segment);
    assert_eq!(first.finish(NOW), Update::default());
    let before = packets(&first, AUDIO_TRACK);
    assert_eq!(before.len(), 88);
    let mut next = FlvIngest::resume(
        MuxerConfig::default(),
        first.take_muxer().expect("retained muxer"),
    );
    setup(&mut next, &asc);
    send(&mut next, 60, 88, 23);
    assert!(next.finish(NOW).segment);
    let after = packets(&next, AUDIO_TRACK);
    assert_eq!(&after[..before.len()], before);
    let last = before.last().expect("last packet");
    let resumed = after[before.len()];
    assert_eq!(
        resumed.2, 1,
        "drop pre-resume AAC, keep the IDR-aligned packet"
    );
    assert_eq!(resumed.0, last.0 + u64::from(last.1));
    assert_eq!(after.len(), before.len() + 87);
}

#[test]
fn stale_or_oversized_audio_does_not_shift_the_video_clock() {
    for (ms, bytes) in [(23, MAX_LEAD_BYTES), (21, MAX_LEAD_BYTES + 1)] {
        let mut ing = FlvIngest::new(MuxerConfig::default());
        setup(&mut ing, &[0x11, 0x88]);
        let mut tag = vec![0xaf, 1];
        tag.resize(bytes + 2, 7);
        ing.audio_at(0, &tag, NOW).expect("accepted media");
        assert_eq!(ing.lead.is_some(), bytes == MAX_LEAD_BYTES);
        send(&mut ing, 60, 0, ms);
        assert!(ing.lead.is_none());
        assert_eq!(packets(&ing, VIDEO_TRACK)[0].0, 0);
        assert!(packets(&ing, AUDIO_TRACK).is_empty());
    }
}

#[test]
fn no_timed_picture_hold_for_unsupported_headers_reordering_or_distant_audio() {
    for (asc, reorder, distant) in [
        (&[0x11, 0x8c][..], false, false), // 960-sample flag
        (&[0x11, 0x88, 0x56, 0xe5, 0x80], false, false),
        (&[0x11, 0x88], true, false),
        (&[0x11, 0x88], false, true),
    ] {
        let mut ing = FlvIngest::new(MuxerConfig::default());
        setup(&mut ing, asc);
        send(&mut ing, 60, 95, 21);
        if reorder {
            ing.video(2010, &[0x27, 1, 0xff, 0xff, 0xff, 0, 0, 0, 1, 0x41], NOW)
                .expect("accepted media");
        }
        if distant {
            ing.audio_at(30_000, &[0xaf, 1, 99], NOW)
                .expect("accepted media");
        }
        assert!(ing.finish(NOW).segment);
        assert_eq!(
            packets(&ing, VIDEO_TRACK).len(),
            if reorder { 60 } else { 59 }
        );
        assert_ne!(
            packets(&ing, AUDIO_TRACK).last().expect("last packet").2,
            99
        );
    }
}

#[test]
fn mixed_audio_that_stopped_first_keeps_its_last_packet_without_stretching_video() {
    let mut ing = FlvIngest::new(MuxerConfig::default());
    setup(&mut ing, &[0x11, 0x88]);
    send(&mut ing, 60, 92, 21);
    assert!(ing.finish(NOW).segment);
    let audio = packets(&ing, AUDIO_TRACK);
    assert_eq!(audio.len(), 92);
    assert_eq!(audio.last().expect("last packet").1, 1024);
    assert_eq!(packets(&ing, VIDEO_TRACK).len(), 59);
}
