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
    send_from(ing, frames, 0..audio, lead);
}

fn send_from(ing: &mut FlvIngest, frames: u32, audio: std::ops::Range<u32>, lead: u32) {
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
    for i in audio {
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
    let mut origin = None;
    for id in 0..m.next_part_id() {
        let crate::PartLookup::Found(part) = m.part(id) else {
            panic!("missing part")
        };
        let wire = &part.data;
        crate::fmp4::rebase_part_for_file_timed(
            wire,
            m.audio().map(|audio| audio.sample_rate),
            &mut origin,
        )
        .expect("every published part must be recordable");
        let moof = mp4_atom::Moof::decode(&mut wire.as_ref()).expect("actual fragment");
        assert!(!moof.traf.is_empty(), "empty fragment in part {id}");
        if m.part_tracks(id) == Some(TrackSet::AudioOnly) {
            assert!(part.independent, "dependent audio tail in part {id}");
        }
        for traf in moof.traf.iter().filter(|t| t.tfhd.track_id == track) {
            let mut at = traf
                .tfdt
                .as_ref()
                .expect("track base")
                .base_media_decode_time;
            for run in &traf.trun {
                let mut offset = run.data_offset.expect("sample offset") as usize;
                for entry in run.samples.iter() {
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
    assert!(ing.muxer_mut().expect("mixed muxer").interrupt(NOW).segment);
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
fn mixed_rtmp_reconnect_does_not_repeat_a_skipped_picture_interval_on_the_aac_clock() {
    // 48 kHz studio clock, 1088 samples of codec lead, 30 fps video.
    // Each reconnect starts wire time at the next queued AAC unit. The
    // IDR uses a composition offset to preserve its real presentation.
    let audio = |k: u32| (k * 1024 + 24) / 48;
    let video = |n: u32| (n * 1000 + 15) / 30 + 23;
    let cfg = MuxerConfig::default();
    for skip in [true, false] {
        let mut ing = FlvIngest::new(cfg);
        for (first, last, start, end) in [(1, 60, 2, 96), (62, 181, 97, 283), (183, 240, 284, 376)]
        {
            if first != 1 {
                ing = FlvIngest::resume(cfg, ing.take_muxer().expect("held muxer"));
            }
            setup(&mut ing, &[0x11, 0x90]);
            let mut tags = Vec::new();
            for n in first..=last {
                if skip && n == 180 {
                    continue;
                }
                let ms = video(n) - audio(start);
                let nal = if (n - first) % 30 == 0 { 0x65 } else { 0x41 };
                let mut tag = vec![0x17, 1, 0, 0, 0, 0, 0, 0, 2, nal, n as u8];
                // Studio sends the first two pictures before the AAC.
                if n == first {
                    tag[2..5].copy_from_slice(&ms.to_be_bytes()[1..]);
                    ing.video(0, &tag, NOW).expect("IDR");
                } else if n == first + 1 {
                    ing.video(ms, &tag, NOW).expect("second picture");
                } else {
                    tags.push((ms, true, tag));
                }
            }
            for k in start..=end {
                tags.push((audio(k) - audio(start), false, vec![0xaf, 1, k as u8]));
            }
            tags.sort_by_key(|tag| tag.0);
            for (ms, picture, tag) in tags {
                if picture {
                    ing.video(ms, &tag, NOW)
                } else {
                    ing.audio_at(ms, &tag, NOW)
                }
                .expect("interleaved tag");
            }
            let update = ing.finish(NOW);
            assert!(update.segment && !update.media_loss);
            assert_eq!(ing.take_aac_receipts(), Some(u64::from(end - start + 1)));
        }
        let sound = packets(&ing, AUDIO_TRACK);
        assert_eq!(sound.len(), 375);
        for (index, &(_, _, marker)) in sound.iter().enumerate() {
            assert_eq!(marker, (index + 2) as u8);
        }
        let step = sound
            .windows(2)
            .map(|pair| pair[1].0.abs_diff(pair[0].0 + 1024))
            .max();
        let offset = sound
            .iter()
            .enumerate()
            .map(|(n, packet)| packet.0.abs_diff(sound[0].0 + n as u64 * 1024))
            .max();
        // Each absolute millisecond clock rounds 1024 samples to 1008
        // or 1056. The two independently rounded origins each end 16
        // samples early. Preserve their actual tags and join exactly.
        assert_eq!((step, offset), (Some(32), Some(48)), "skip {skip}");
        for n in [95, 282] {
            assert_eq!(sound[n].0, sound[n - 1].0 + 1024);
        }
        let pictures = packets(&ing, VIDEO_TRACK);
        let cut = pictures
            .iter()
            .position(|v| v.2 == 181)
            .expect("last picture");
        let (at, duration, _) = pictures[cut];
        assert_eq!(at - pictures[cut - 1].0, if skip { 5940 } else { 2970 });
        assert_eq!(at + u64::from(duration), pictures[cut + 1].0);
        assert_eq!(pictures[cut + 1].0, sound[282].0 * 90 / 48);
    }
}

#[test]
fn terminal_rtmp_audio_only_sets_an_unknown_picture_duration_when_it_reaches_that_picture() {
    // The 94th unit starts at 1984 ms and ends at 2005 1/3 ms. The
    // picture before the final IDR was at 1967 ms. Decode the very short
    // last part too and enforce the playlist rules for each run.
    for (audio, last_ms, cts, flags, expected) in [
        (94, 2000, 0, 0x90, 480),
        (94, 2006, 0, 0x90, 1),        // the next AAC stamp rounds to 2006 ms
        (93, 2000, 0, 0x90, 33 * 90),  // actual audio gap
        (94, 2000, 12, 0x90, 33 * 90), // composition delay
        (94, 2000, 0, 0x94, 33 * 90),  // unrecognised frame length
    ] {
        let mut ing = FlvIngest::new(MuxerConfig::default());
        setup(&mut ing, &[0x11, flags]);
        send(&mut ing, 60, audio, 0);
        ing.video(last_ms, &[0x17, 1, 0, 0, cts, 0, 0, 0, 2, 0x65, 60], NOW)
            .expect("last picture");
        assert!(!ing.finish(NOW).media_loss);
        assert_eq!(ing.take_aac_receipts(), Some(u64::from(audio)));
        assert_eq!(packets(&ing, AUDIO_TRACK).len(), audio as usize);
        let video = packets(&ing, VIDEO_TRACK);
        assert_eq!(video.len(), 61);
        assert_eq!(video[60], (u64::from(last_ms) * 90, expected, 60));
    }
}

#[test]
fn a_wire_gap_inside_the_last_part_cannot_drive_the_video_cut() {
    for late in [1984, 2000, 2020] {
        let mut ing = FlvIngest::new(MuxerConfig::default());
        setup(&mut ing, &[0x11, 0x90]);
        send(&mut ing, 60, 90, 0);
        // The late packet is present but its wire stamp is ahead of the
        // part clock. It must neither stretch the video nor create a tail.
        ing.audio_at(late, &[0xaf, 1, 90], NOW).expect("late AAC");
        ing.video(1990, &[0x17, 1, 0, 0, 0, 0, 0, 0, 2, 0x41, 60], NOW)
            .expect("last picture");
        assert!(!ing.finish(NOW).media_loss);
        let sound = packets(&ing, AUDIO_TRACK);
        assert_eq!(sound.len(), 91);
        assert_eq!(sound[90], (92_128, 1024, 90));
        let video = packets(&ing, VIDEO_TRACK);
        assert_eq!(video[60], (1990 * 90, 23 * 90, 60), "{late} ms");
    }
}

#[test]
fn rtmp_aac_crossing_the_part_target_makes_a_recordable_tail() {
    // The last open part runs from 144000 to at most 165060 ticks.
    // Even a single tick of spill needs a real sample in the final part.
    for (asc, units, split) in [
        ([0x11, 0x90], 86, 85),
        ([0x12, 0x10], 79, 78),
        ([0x12, 0x10], 80, 79),
        ([0x12, 0x10], 87, 79),
    ] {
        let cfg = MuxerConfig::default();
        let mut first = FlvIngest::new(cfg);
        setup(&mut first, &asc);
        send(&mut first, 54, units, 0);
        let update = first.finish(NOW);
        assert!(update.segment && !update.media_loss);
        assert_eq!(first.take_aac_receipts(), Some(u64::from(units)));
        let audio = packets(&first, AUDIO_TRACK);
        assert_eq!(audio.len(), units as usize);
        for (i, &(_, _, marker)) in audio.iter().enumerate() {
            assert_eq!(i, usize::from(marker));
        }
        let video = packets(&first, VIDEO_TRACK);
        assert_eq!(video.len(), 54);
        let muxer = first.take_muxer().expect("muxer");
        let rate = u64::from(muxer.audio().expect("AAC").sample_rate);
        let end = audio.last().expect("last unit").0 + 1024;
        let tail = muxer.next_part_id() - 1;
        assert_eq!(muxer.part_tracks(tail), Some(TrackSet::AudioOnly));
        let cut = audio[split].0 * 90_000 / rate;
        assert_eq!(video[53].0 + u64::from(video[53].1), cut);
        let mut next = FlvIngest::resume(cfg, muxer);
        setup(&mut next, &asc);
        send(&mut next, 60, 87, 0);
        assert!(!next.finish(NOW).media_loss);
        assert_eq!(packets(&next, AUDIO_TRACK)[units as usize].0, end);
    }
}

#[test]
fn an_oversized_audio_suffix_cannot_overlap_the_next_recording() {
    let cfg = MuxerConfig::default();
    let asc = [0x12, 0x10];
    let mut first = FlvIngest::new(cfg);
    setup(&mut first, &asc);
    send(&mut first, 54, 100, 0);
    let update = first.finish(NOW);
    assert!(update.segment && update.media_loss);
    let audio = packets(&first, AUDIO_TRACK);
    let last = audio.last().expect("sealed prefix");
    let mut next = FlvIngest::resume(cfg, first.take_muxer().expect("muxer"));
    setup(&mut next, &asc);
    send(&mut next, 60, 87, 0);
    assert!(!next.finish(NOW).media_loss);
    let resumed = packets(&next, AUDIO_TRACK)[audio.len()].0;
    assert!(
        resumed >= last.0 + u64::from(last.1),
        "{resumed} follows {last:?}"
    );
}

#[test]
fn a_one_picture_rtmp_resume_with_one_aac_unit_keeps_the_whole_packet() {
    let cfg = MuxerConfig::default();
    let mut ing = FlvIngest::new(cfg);
    setup(&mut ing, &[0x11, 0x90]);
    send(&mut ing, 60, 95, 0);
    assert!(!ing.finish(NOW).media_loss);
    for _ in 0..3 {
        ing = FlvIngest::resume(cfg, ing.take_muxer().expect("held muxer"));
        setup(&mut ing, &[0x11, 0x90]);
        send(&mut ing, 1, 1, 0);
        assert!(!ing.finish(NOW).media_loss);
        assert_eq!(ing.take_aac_receipts(), Some(1));
    }
    let sound = packets(&ing, AUDIO_TRACK);
    assert_eq!(sound.len(), 98);
    assert!(sound[94..].windows(2).all(|p| p[1].0 == p[0].0 + 1024));
    let video = packets(&ing, VIDEO_TRACK);
    assert_eq!(video.len(), 63);
    assert!(video[60..].iter().all(|v| v.1 == 1920));
}

#[test]
fn rtmp_44100_reconnect_starts_after_the_last_sample_even_in_a_separate_tail_part() {
    let cfg = MuxerConfig::default();
    let asc = [0x12, 0x10];
    // At 54 pictures the final music spills beyond the 234 ms part
    // target. One more picture opens a new part that can hold it all.
    for (pictures, last_tracks) in [(54, TrackSet::AudioOnly), (55, TrackSet::AudioVideo)] {
        let mut first = FlvIngest::new(cfg);
        setup(&mut first, &asc);
        send(&mut first, pictures, 87, 0);
        let update = first.finish(NOW);
        assert!(update.segment && !update.media_loss);
        assert_eq!(first.take_aac_receipts(), Some(87));
        let muxer = first.take_muxer().expect("retained muxer");
        assert_eq!(
            muxer.part_tracks(muxer.next_part_id() - 1),
            Some(last_tracks)
        );
        let mut next = FlvIngest::resume(cfg, muxer);
        setup(&mut next, &asc);
        send(&mut next, 60, 87, 0);
        assert!(!next.finish(NOW).media_loss);
        assert_eq!(next.take_aac_receipts(), Some(87));
        let audio = packets(&next, AUDIO_TRACK);
        assert_eq!(audio.len(), 174);
        // 88,023 + 1,024 ends at 181,728.57 ticks on the picture clock.
        assert_eq!(audio[86], (88_023, 1024, 86));
        assert_eq!(audio[87].0, 89_047, "after {pictures} pictures");
        assert_eq!(audio[87].2, 0);
    }
}

#[test]
fn rtmp_reconnect_keeps_the_first_sample_at_a_fractional_audio_boundary() {
    let mut first = FlvIngest::new(MuxerConfig::default());
    let asc = [0x12, 0x10]; // 44.1 kHz stereo
    setup(&mut first, &asc);
    send(&mut first, 60, 88, 23);
    assert!(
        first
            .muxer_mut()
            .expect("mixed muxer")
            .interrupt(NOW)
            .segment
    );
    assert_eq!(
        first.muxer_mut().expect("mixed muxer").interrupt(NOW),
        Update::default()
    );
    let before = packets(&first, AUDIO_TRACK);
    assert_eq!(before.len(), 88);
    let mut next = FlvIngest::resume(
        MuxerConfig::default(),
        first.take_muxer().expect("retained muxer"),
    );
    setup(&mut next, &asc);
    send(&mut next, 60, 88, 23);
    assert!(
        next.muxer_mut()
            .expect("mixed muxer")
            .interrupt(NOW)
            .segment
    );
    let after = packets(&next, AUDIO_TRACK);
    assert_eq!(&after[..before.len()], before);
    let last = before.last().expect("last packet");
    let resumed = after[before.len()];
    assert_eq!(resumed.2, 0, "retain the leading AAC packet");
    assert_eq!(after[before.len() + 1].2, 1, "keep the IDR-aligned packet");
    assert_eq!(resumed.0, last.0 + u64::from(last.1));
    assert_eq!(after.len(), before.len() + 88);
}

#[test]
fn stale_or_oversized_audio_does_not_shift_the_video_clock() {
    for (ms, bytes) in [(23, MAX_LEAD_BYTES), (21, MAX_LEAD_BYTES + 1)] {
        let mut ing = FlvIngest::new(MuxerConfig::default());
        setup(&mut ing, &[0x11, 0x88]);
        let mut tag = vec![0xaf, 1];
        tag.resize(bytes + 2, 7);
        ing.audio_at(0, &tag, NOW).expect("accepted media");
        assert_eq!(!ing.lead.is_empty(), bytes == MAX_LEAD_BYTES);
        send(&mut ing, 60, 0, ms);
        assert!(ing.lead.is_empty());
        assert_eq!(packets(&ing, VIDEO_TRACK)[0].0, 0);
        assert!(packets(&ing, AUDIO_TRACK).is_empty());
        assert_eq!(ing.take_aac_receipts(), None);
    }
}

#[test]
fn nonstandard_aac_headers_never_shift_the_first_picture() {
    for asc in [&[0x11, 0x8c][..], &[0x11, 0x88, 0x56, 0xe5, 0x80]] {
        let mut ing = FlvIngest::new(MuxerConfig::default());
        setup(&mut ing, asc);
        send(&mut ing, 60, 95, 21);
        assert_eq!(packets(&ing, VIDEO_TRACK)[0].0, 0);
        assert_eq!(packets(&ing, AUDIO_TRACK)[0].2, 1);
        assert_eq!(ing.take_aac_receipts(), None);
    }
}

#[test]
fn compact_tags_transfer_ownership_and_spare_capacity_stays_out_of_the_muxer() {
    let mut ing = FlvIngest::new(MuxerConfig::default());
    let compact = vec![0x17, 1, 0, 0, 0, 0, 0, 0, 2, 0x65, 42];
    let body_ptr = compact[5..].as_ptr();
    let bytes = ing.direct_payload(Cow::Owned(compact), true);
    assert_eq!(bytes.as_ptr(), body_ptr);
    assert_eq!(&bytes[..], &[0, 0, 0, 2, 0x65, 42]);

    let mut oversized = Vec::with_capacity(1024 * 1024);
    oversized.extend_from_slice(&[0x17, 1, 0, 0, 0]);
    oversized.extend_from_slice(&bytes);
    let oversized_ptr = oversized[5..].as_ptr();
    let copied = ing.direct_payload(Cow::Owned(oversized), true);
    assert_ne!(copied.as_ptr(), oversized_ptr);
    assert_eq!(copied, bytes);
    assert_eq!(ing.keyframe.capacity(), 0);
}

#[test]
fn borrowed_keyframes_reuse_only_released_storage() {
    let mut ing = FlvIngest::new(MuxerConfig::default());
    let mut tag = vec![1; 5 + 90_000];
    let first = ing.direct_payload(Cow::Borrowed(&tag), true);
    let ptr = first.as_ptr();
    drop(first);
    tag[5] = 2;
    let held = ing.direct_payload(Cow::Borrowed(&tag), true);
    assert_eq!(ptr, held.as_ptr());
    tag[5] = 3;
    let next = ing.direct_payload(Cow::Borrowed(&tag), true);
    assert_ne!(held.as_ptr(), next.as_ptr());
    assert_eq!(held[0], 2);
    assert_eq!(next[0], 3);
    ing.take_muxer();
    assert_eq!(ing.keyframe.capacity(), 0);
    let huge = vec![4; 5 + 128 * 1024 + 1];
    assert_eq!(
        ing.direct_payload(Cow::Borrowed(&huge), true).len(),
        huge.len() - 5
    );
    assert_eq!(ing.keyframe.capacity(), 0);
    assert_eq!(next[0], 3);
}

#[test]
fn owned_avc_and_borrowed_avc_seal_identical_mixed_parts() {
    let mut owned = FlvIngest::new(MuxerConfig::default());
    let mut borrowed = FlvIngest::new(MuxerConfig::default());
    for feed in [&mut owned, &mut borrowed] {
        setup(feed, &[0x11, 0x88]);
    }
    for frame in 0..60 {
        let ms = frame * 1000 / 30;
        let tag = if frame % 30 == 0 {
            vec![
                0x17, 1, 0, 0, 0, 0, 0, 0, 1, 6, 0, 0, 0, 2, 0x65, 1, 0, 0, 0, 2, 0x65, 2,
            ]
        } else if frame % 3 == 0 {
            // AUD requires the normal converter. Drop the incomplete tail.
            vec![
                0x27, 1, 0, 0, 0, 0, 0, 0, 1, 9, 0, 0, 0, 2, 0x41, 3, 0, 0, 0, 5, 0x41,
            ]
        } else {
            vec![0x27, 1, 0, 0, 0, 0, 0, 0, 2, 0x41, 4]
        };
        for feed in [&mut owned, &mut borrowed] {
            feed.audio_at(ms, &[0xaf, 1, frame as u8], NOW)
                .expect("audio");
        }
        let update = borrowed.video(ms, &tag, NOW).expect("borrowed");
        assert_eq!(owned.video_owned(ms, tag, NOW).expect("owned"), update);
    }
    for feed in [&mut owned, &mut borrowed] {
        assert!(feed.muxer_mut().expect("started").interrupt(NOW).segment);
    }
    let a = owned.muxer().expect("started");
    let b = borrowed.muxer().expect("started");
    assert_eq!(a.next_part_id(), b.next_part_id());
    assert!(a.next_part_id() > 1);
    for id in 0..a.next_part_id() {
        let (crate::PartLookup::Found(left), crate::PartLookup::Found(right)) =
            (a.part(id), b.part(id))
        else {
            panic!("missing mixed part")
        };
        assert_eq!(left.data, right.data);
    }
}

#[test]
fn incomplete_rtmp_start_never_leaks_its_held_audio_or_clock_into_the_retry() {
    let cfg = MuxerConfig::default();
    let asc = [0x11, 0x90]; // 48 kHz stereo
    let mut first = FlvIngest::new(cfg);
    setup(&mut first, &asc);
    send(&mut first, 15, 24, 21);
    assert_eq!(first.take_aac_receipts(), Some(0));
    let mut muxer = first.take_muxer().expect("unpublished muxer");
    muxer.interrupt(NOW);
    assert!(!muxer.has_content());

    let mut retry = FlvIngest::resume(cfg, muxer);
    setup(&mut retry, &asc);
    send(&mut retry, 60, 95, 21);
    retry.muxer_mut().expect("retry").interrupt(NOW);

    let mut fresh = FlvIngest::new(cfg);
    setup(&mut fresh, &asc);
    send(&mut fresh, 60, 95, 21);
    fresh.muxer_mut().expect("fresh").interrupt(NOW);
    for track in [AUDIO_TRACK, VIDEO_TRACK] {
        let got = packets(&retry, track);
        let expected = packets(&fresh, track);
        assert_eq!(got.len(), expected.len(), "track {track} packet count");
        for (index, (a, b)) in got.iter().zip(expected).enumerate() {
            assert_eq!(*a, b, "track {track} packet {index}");
        }
    }
}

#[test]
fn rtmp_reconnect_preserves_aac_that_arrives_immediately_before_its_idr() {
    let cfg = MuxerConfig::default();
    for (lead, expected) in [(0, 2), (21, 95), (140, 100)] {
        let asc = [0x11, 0x90]; // 48 kHz stereo
        let mut first = FlvIngest::new(cfg);
        setup(&mut first, &asc);
        send(&mut first, 60, 95, 21);
        let mut held = first.take_muxer().expect("muxer");
        held.interrupt(NOW);
        let mut retry = FlvIngest::resume(cfg, held);
        setup(&mut retry, &asc);
        // A packet at the IDR timestamp can arrive before its video tag.
        if lead == 0 {
            retry.audio_at(0, &[0xaf, 1, 0], NOW).expect("AAC first");
            retry
                .video(0, &[0x17, 1, 0, 0, 0, 0, 0, 0, 2, 0x65, 0], NOW)
                .expect("IDR");
            retry.audio_at(21, &[0xaf, 1, 1], NOW).expect("next AAC");
            retry
                .video(33, &[0x17, 1, 0, 0, 0, 0, 0, 0, 2, 0x41, 1], NOW)
                .expect("P");
        } else {
            send(&mut retry, 60, expected, lead);
        }
        let update = retry.muxer_mut().expect("retry").interrupt(NOW);
        assert!(!update.media_loss);
        let audio = packets(&retry, AUDIO_TRACK);
        let received = &audio[95..];
        assert_eq!(
            received.len(),
            expected as usize,
            "lead {lead} ms, first received {:?}",
            received.first()
        );
        for (index, &(_, _, marker)) in received.iter().enumerate() {
            assert_eq!(usize::from(marker), index);
        }
        let previous = audio[94];
        assert_eq!(received[0].0, previous.0 + u64::from(previous.1));
        let first_video = packets(&retry, VIDEO_TRACK)[60];
        assert_eq!(
            first_video.0,
            received[0].0 * 90 / 48 + u64::from(lead) * 90
        );
    }
}

#[test]
fn only_a_bounded_contiguous_lead_survives_until_the_first_idr() {
    let mut ing = FlvIngest::new(MuxerConfig::default());
    setup(&mut ing, &[0x11, 0x90]);
    for i in 0..20 {
        ing.audio_at(i * 1_024_000 / 48_000, &[0xaf, 1, i as u8], NOW)
            .expect("AAC");
    }
    assert_eq!(ing.lead.len(), MAX_LEAD_PACKETS);
    assert_eq!(ing.take_aac_receipts(), None);
    assert_eq!(ing.lead.front().expect("last eight").1[0], 12);

    // Duplicate stamps, a missing packet and a clock reset each start over.
    for stamp in [405, 469, 0] {
        ing.audio_at(stamp, &[0xaf, 1, 42], NOW).expect("AAC");
        assert_eq!(ing.lead.len(), 1);
        ing.audio_at(stamp + 21, &[0xaf, 1, 43], NOW)
            .expect("next AAC");
        assert_eq!(ing.lead.len(), 2);
    }
    let mut tag = vec![0xaf, 1];
    tag.resize(MAX_LEAD_BYTES + 2, 7);
    ing.audio_at(42, &tag, NOW).expect("at byte limit");
    assert_eq!(ing.lead.len(), 1);
    assert_eq!(ing.lead.front().expect("full lead").1.len(), MAX_LEAD_BYTES);
    tag.push(8);
    ing.audio_at(64, &tag, NOW).expect("too big for lead");
    assert!(ing.lead.is_empty());
}

#[test]
fn aac_before_the_idr_in_wire_order_can_span_or_follow_its_timestamp() {
    let cfg = MuxerConfig::default();
    for (first, idr) in [(0, 33), (0, 0), (1, 0)] {
        let mut ing = FlvIngest::new(cfg);
        for pass in 0..2 {
            setup(&mut ing, &[0x11, 0x90]);
            assert_eq!(ing.take_aac_receipts(), Some(0));
            for i in first..4 {
                ing.audio_at(i * 1_024_000 / 48_000, &[0xaf, 1, i as u8], NOW)
                    .expect("AAC before video");
                assert_eq!(ing.take_aac_receipts(), Some(0));
            }
            ing.audio_at(u32::MAX, &[0xaf, 1], NOW).expect("empty tag");
            assert_eq!(ing.take_aac_receipts(), Some(0));
            send_from(&mut ing, 60, 4..95, idr);
            let sealed = ing.take_aac_receipts().expect("intact prefix");
            assert!(sealed > 0 && sealed < u64::from(95 - first));
            let previous = pass * (95 - first) as usize;
            assert_eq!(packets(&ing, AUDIO_TRACK).len(), previous + sealed as usize);
            assert_eq!(ing.take_aac_receipts(), Some(0));
            assert!(!ing.muxer_mut().expect("muxer").interrupt(NOW).media_loss);
            assert_eq!(
                ing.take_aac_receipts(),
                Some(u64::from(95 - first) - sealed)
            );
            assert_eq!(ing.take_aac_receipts(), Some(0));

            let audio = packets(&ing, AUDIO_TRACK);
            let video = packets(&ing, VIDEO_TRACK);
            let start = if pass == 0 {
                0
            } else {
                // Resume after both tracks, even when video ends later.
                let audio_end = audio[previous - 1].0 + u64::from(audio[previous - 1].1);
                let video_end = video[59].0 + u64::from(video[59].1);
                video_end.max(audio_end * 90 / 48)
            };
            let got = &audio[previous..];
            assert_eq!(got.len(), (95 - first) as usize);
            for (i, &(at, _, marker)) in (first..95).zip(got) {
                assert_eq!(marker, i as u8);
                assert_eq!(at, start * 48 / 90 + u64::from(i * 1_024_000 / 48_000) * 48);
            }
            assert_eq!(video[pass * 60].0, start + u64::from(idr) * 90);
            ing = FlvIngest::resume(cfg, ing.take_muxer().expect("retained muxer"));
        }
    }
}

#[test]
fn audio_only_receipts_wait_for_a_part_and_account_for_the_final_tail_once() {
    let mut ing = FlvIngest::new(MuxerConfig::default());
    ing.declare_tracks(TrackSet::AudioOnly, NOW)
        .expect("audio only");
    setup(&mut ing, &[0x11, 0x90]);
    ing.audio_at(0, &[0x2f, 1, 1], NOW)
        .expect("ignored non-AAC");
    ing.audio_at(0, &[0xaf, 1], NOW).expect("empty tag");
    assert_eq!(ing.take_aac_receipts(), Some(0));
    let mut credited = 0;
    for i in 0..51 {
        ing.audio_at(i * 1_024_000 / 48_000, &[0xaf, 1, i as u8], NOW)
            .expect("AAC");
        credited += ing.take_aac_receipts().expect("continuous");
        if i == 0 {
            assert_eq!(credited, 0);
        }
    }
    assert!(credited < 51);
    assert!(!ing.muxer_mut().expect("muxer").interrupt(NOW).media_loss);
    assert_eq!(ing.take_aac_receipts(), Some(51 - credited));
    assert_eq!(ing.take_aac_receipts(), Some(0));
    assert_eq!(packets(&ing, AUDIO_TRACK).len(), 51);
}

#[test]
fn dropped_aac_disables_the_hint_even_when_later_frames_are_sealed() {
    for case in [
        "headerless",
        "future",
        "negative",
        "late declaration",
        "video only",
    ] {
        let mut ing = FlvIngest::new(MuxerConfig::default());
        match case {
            "headerless" => {
                ing.audio_at(0, &[0xaf, 1, 1], NOW).expect("ignored AAC");
                setup(&mut ing, &[0x11, 0x90]);
            }
            "future" => {
                setup(&mut ing, &[0x11, 0x90]);
                ing.audio_at(2000, &[0xaf, 1, 1], NOW)
                    .expect("ahead of video");
                send(&mut ing, 60, 0, 0);
            }
            "negative" => {
                setup(&mut ing, &[0x11, 0x90]);
                send(&mut ing, 1, 0, 33);
                ing.audio_at(0, &[0xaf, 1, 1], NOW).expect("before origin");
            }
            "late declaration" => {
                setup(&mut ing, &[0x11, 0x90]);
                ing.audio_at(0, &[0xaf, 1, 1], NOW).expect("provisional");
                ing.declare_tracks(TrackSet::AudioOnly, NOW)
                    .expect("audio only");
            }
            _ => {
                setup(&mut ing, &[0x11, 0x90]);
                ing.expect_audio(false);
                send(&mut ing, 60, 0, 0);
                assert!(ing.muxer().expect("video only").audio().is_none());
                ing.audio_at(2000, &[0xaf, 1, 1], NOW)
                    .expect("ignored by video only");
            }
        }
        assert_eq!(ing.take_aac_receipts(), None, "{case}");
        if case == "headerless" {
            send(&mut ing, 60, 95, 21);
            assert!(!packets(&ing, AUDIO_TRACK).is_empty());
        }
        assert_eq!(ing.take_aac_receipts(), None, "{case}");
    }
}

#[test]
fn disconnect_before_a_usable_idr_cannot_credit_or_poison_the_retry() {
    let cfg = MuxerConfig::default();
    let asc = [0x11, 0x90];
    let mut first = FlvIngest::new(cfg);
    setup(&mut first, &asc);
    send(&mut first, 60, 95, 21);
    first.muxer_mut().expect("first").interrupt(NOW);
    assert_eq!(first.take_aac_receipts(), Some(95));
    let mut attempt = FlvIngest::resume(cfg, first.take_muxer().expect("retained"));
    // The previous muxer is retained, but no AVC config came on this
    // connection. Its early IDR cannot claim AAC on the old timeline.
    attempt
        .audio_at(0, &[0xaf, 0, 0x11, 0x90], NOW)
        .expect("header");
    attempt
        .audio_at(0, &[0xaf, 1, 42], NOW)
        .expect("provisional AAC");
    send(&mut attempt, 1, 0, 21);
    assert_eq!(attempt.lead.len(), 1);
    assert_eq!(attempt.take_aac_receipts(), Some(0));
    attempt.muxer_mut().expect("old muxer").interrupt(NOW);
    assert_eq!(attempt.take_aac_receipts(), Some(0));

    let mut retry = FlvIngest::resume(cfg, attempt.take_muxer().expect("retained"));
    setup(&mut retry, &asc);
    send(&mut retry, 60, 95, 21);
    retry.muxer_mut().expect("retry").interrupt(NOW);
    assert_eq!(retry.take_aac_receipts(), Some(95));
    let audio = packets(&retry, AUDIO_TRACK);
    assert_eq!(audio.len(), 190);
    assert_eq!(audio[95].2, 0);
}

#[test]
fn interrupt_after_a_non_idr_break_clears_only_the_unsealable_tail() {
    let cfg = MuxerConfig::default();
    let mut first = FlvIngest::new(cfg);
    setup(&mut first, &[0x11, 0x90]);
    send(&mut first, 60, 95, 21);
    let p = [0x27, 1, 0, 0, 0, 0, 0, 0, 2, 0x41, 0x55];
    first.video(5800, &p, NOW).expect("jump with no IDR");
    let count = first.take_aac_receipts().expect("unambiguous prefix");
    assert_eq!(count, 94);
    assert_eq!(first.muxer().expect("first run").audio_units(), (94, 1));
    let update = first.finish(NOW);
    assert!(update.media_loss, "the held frame had no picture to join");
    assert_eq!(first.muxer().expect("first").audio_units(), (94, 0));
    assert_eq!(first.take_aac_receipts(), Some(0));
    assert_eq!(
        first.muxer_mut().expect("first").interrupt(NOW),
        Update::default()
    );
    let mut retry = FlvIngest::resume(cfg, first.take_muxer().expect("retained"));
    setup(&mut retry, &[0x11, 0x90]);
    send(&mut retry, 60, 95, 21);
    retry.muxer_mut().expect("retry").interrupt(NOW);
    assert_eq!(retry.take_aac_receipts(), Some(95));
    let audio = packets(&retry, AUDIO_TRACK);
    assert_eq!(audio.len(), 94 + 95);
    assert_eq!(audio[93].2, 93);
    assert_eq!(audio[94].2, 0);
}

#[test]
fn rtmp_lead_ignores_previous_publishers_last_picture_stall() {
    let cfg = MuxerConfig::default();
    let mut ing = FlvIngest::new(cfg);
    setup(&mut ing, &[0x11, 0x90]);
    send(&mut ing, 60, 94, 0);
    ing.video(2167, &[0x17, 1, 0, 0, 0, 0, 0, 0, 2, 0x41, 60], NOW)
        .expect("valid test publisher");
    ing.muxer_mut()
        .expect("valid test publisher")
        .interrupt(NOW);
    let count = packets(&ing, AUDIO_TRACK).len();
    let mut retry = FlvIngest::resume(cfg, ing.take_muxer().expect("valid test publisher"));
    setup(&mut retry, &[0x11, 0x90]);
    send(&mut retry, 60, 95, 21);
    retry
        .muxer_mut()
        .expect("valid test publisher")
        .interrupt(NOW);
    let result = packets(&retry, AUDIO_TRACK);
    assert_eq!(result[count].2, 0);
    assert_eq!(result.len(), count + 95);
}

#[test]
fn rtmp_lead_keeps_the_last_packet_when_idr_rounds_up_on_the_wire() {
    for (asc, step) in [([0x11, 0x90], 21), ([0x12, 0x10], 23)] {
        for legacy in [true, false] {
            let mut ing = FlvIngest::new(MuxerConfig::default());
            setup(&mut ing, &asc);
            ing.audio_at(0, &[0xaf, 1, 0], NOW)
                .expect("valid test publisher");
            ing.video(step + 1, &[0x17, 1, 0, 0, 0, 0, 0, 0, 2, 0x65, 0], NOW)
                .expect("valid test publisher");
            if legacy {
                ing.audio(step, &[0xaf, 1, 1])
                    .expect("valid test publisher");
            } else {
                ing.audio_at(step, &[0xaf, 1, 1], NOW)
                    .expect("valid test publisher");
            }
            for i in 1..61 {
                let nal = if i % 30 == 0 { 0x65 } else { 0x41 };
                ing.video(
                    step + 1 + (i * 1000 + 15) / 30,
                    &[0x17, 1, 0, 0, 0, 0, 0, 0, 2, nal, i as u8],
                    NOW,
                )
                .expect("video");
            }
            assert!(
                !ing.muxer_mut()
                    .expect("valid test publisher")
                    .interrupt(NOW)
                    .media_loss
            );
            let result = packets(&ing, AUDIO_TRACK);
            assert_eq!(result.iter().map(|p| p.2).collect::<Vec<_>>(), [0, 1]);
        }
    }
}

#[test]
fn startup_rtmp_rounded_idr_keeps_ceil_step_and_contiguous_receipts() {
    let mut ing = FlvIngest::new(MuxerConfig::default());
    setup(&mut ing, &[0x11, 0x90]);
    for (marker, stamp) in [0, 21, 42].into_iter().enumerate() {
        ing.audio_at(stamp, &[0xaf, 1, marker as u8], NOW)
            .expect("AAC");
        assert_eq!(ing.take_aac_receipts(), Some(0));
    }
    ing.video(65, &[0x17, 1, 0, 0, 0, 0, 0, 0, 2, 0x65, 0], NOW)
        .expect("rounded IDR");
    assert_eq!(ing.take_aac_receipts(), Some(0));
    ing.audio_at(64, &[0xaf, 1, 3], NOW).expect("rounded AAC");
    assert_eq!(ing.take_aac_receipts(), Some(0));
    let mut sealed = 0;
    for i in 1..61 {
        let nal = if i % 30 == 0 { 0x65 } else { 0x41 };
        ing.video(
            65 + (i * 1000 + 15) / 30,
            &[0x17, 1, 0, 0, 0, 0, 0, 0, 2, nal, i as u8],
            NOW,
        )
        .expect("video");
        sealed += ing.take_aac_receipts().expect("continuous receipts");
    }
    assert!(!ing.finish(NOW).media_loss);
    sealed += ing.take_aac_receipts().expect("sealed receipts");
    assert_eq!(sealed, 4);
    assert_eq!(
        packets(&ing, AUDIO_TRACK),
        [
            (0, 1008, 0),
            (1008, 1008, 1),
            (2016, 1056, 2),
            (3072, 1024, 3)
        ]
    );
    assert_eq!(packets(&ing, VIDEO_TRACK)[0].0, 65 * 90);
}

#[test]
fn startup_rtmp_stale_or_duplicate_rounded_tail_disables_receipts() {
    for (stamp, duplicate) in [(24, false), (23, true)] {
        let mut ing = FlvIngest::new(MuxerConfig::default());
        setup(&mut ing, &[0x11, 0x90]);
        ing.audio_at(0, &[0xaf, 1, 0], NOW).expect("AAC");
        ing.video(stamp, &[0x17, 1, 0, 0, 0, 0, 0, 0, 2, 0x65, 0], NOW)
            .expect("IDR");
        if duplicate {
            assert_eq!(ing.take_aac_receipts(), Some(0));
            ing.audio_at(22, &[0xaf, 1, 1], NOW).expect("AAC");
            assert_eq!(ing.take_aac_receipts(), Some(0));
            ing.audio_at(22, &[0xaf, 1, 2], NOW).expect("duplicate");
        }
        assert_eq!(ing.take_aac_receipts(), None);
    }
}

#[test]
fn startup_unpublished_non_idr_break_does_not_shift_retry() {
    let cfg = MuxerConfig::default();
    let mut first = FlvIngest::new(cfg);
    setup(&mut first, &[0x11, 0x90]);
    send(&mut first, 1, 1, 21);
    first
        .video(2000, &[0x17, 1, 0, 0, 0, 0, 0, 0, 2, 0x41, 1], NOW)
        .expect("clock break");
    first.finish(NOW);
    let mut retry = FlvIngest::resume(cfg, first.take_muxer().expect("unpublished"));
    setup(&mut retry, &[0x11, 0x90]);
    send(&mut retry, 60, 95, 21);
    retry.finish(NOW);
    assert_eq!(packets(&retry, AUDIO_TRACK)[0].0, 0);
    assert_eq!(packets(&retry, VIDEO_TRACK)[0].0, 21 * 90);
}

#[test]
fn startup_rounded_resume_rebases_once_after_last_sealed_sample() {
    let cfg = MuxerConfig::default();
    let mut first = FlvIngest::new(cfg);
    setup(&mut first, &[0x11, 0x90]);
    send(&mut first, 60, 95, 21);
    assert!(!first.finish(NOW).media_loss);
    assert_eq!(first.take_aac_receipts(), Some(95));
    let last = packets(&first, AUDIO_TRACK)[94];
    let start = last.0 + u64::from(last.1);
    let mut retry = FlvIngest::resume(cfg, first.take_muxer().expect("published"));
    setup(&mut retry, &[0x11, 0x90]);
    for (i, stamp) in [0, 21, 42].into_iter().enumerate() {
        retry.audio(stamp, &[0xaf, 1, i as u8]).expect("lead");
    }
    retry
        .video(65, &[0x17, 1, 0, 0, 0, 0, 0, 0, 2, 0x65, 0], NOW)
        .expect("IDR");
    retry.audio(64, &[0xaf, 1, 3]).expect("rounded successor");
    assert_eq!(retry.take_aac_receipts(), Some(0));
    assert!(!retry.finish(NOW).media_loss);
    assert_eq!(retry.take_aac_receipts(), Some(4));
    assert_eq!(
        packets(&retry, VIDEO_TRACK)[60].0,
        start * 90 / 48 + 65 * 90
    );
    assert_eq!(
        &packets(&retry, AUDIO_TRACK)[95..],
        &[
            (start, 1008, 0),
            (start + 1008, 1008, 1),
            (start + 2016, 1056, 2),
            (start + 3072, 1024, 3)
        ]
    );
}

#[test]
fn startup_unproved_or_over_budget_rounded_lead_never_gets_a_receipt() {
    for next in [None, Some(22), Some(23)] {
        let mut ing = FlvIngest::new(MuxerConfig::default());
        setup(&mut ing, &[0x11, 0x90]);
        let mut tag = vec![0xaf, 1];
        tag.resize(MAX_LEAD_BYTES + 2, 7);
        ing.audio_at(0, &tag, NOW).expect("full lead");
        ing.video(23, &[0x17, 1, 0, 0, 0, 0, 0, 0, 2, 0x65, 0], NOW)
            .expect("IDR");
        assert_eq!(ing.take_aac_receipts(), Some(0));
        if let Some(at) = next {
            ing.audio_at(at, &[0xaf, 1, 1], NOW).expect("next frame");
            assert_eq!(ing.take_aac_receipts(), None);
        }
        ing.finish(NOW);
        assert!(ing.lead.is_empty());
        assert_eq!(ing.take_aac_receipts(), None);
    }
}
