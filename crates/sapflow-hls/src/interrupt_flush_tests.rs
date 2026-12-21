//! An interrupt loses no media the muxer already has: every input frame
//! reaches the HLS parts, counted by payload, across a codec epoch change,
//! a reconnect and a re-anchor, for video with AAC, video with Opus and
//! audio-only Opus. Each playlist keeps the HLS rules, every part's video
//! sample durations add up to its duration, and the targets do not move.

use super::tests_support::{Es, elementary};
use super::*;
use crate::fmp4::{AUDIO_TRACK, VIDEO_TRACK};
use crate::muxer::{Muxer, Part};
use crate::playlist;
use mp4_atom::{Decode, Moof};
use std::time::Duration;

const FIXTURE: &[u8] = include_bytes!("../tests/fixtures/resolution-change.ts");
const OPUS_20: &[u8] = include_bytes!("../tests/fixtures/opus-48k-stereo-20ms.ogg");
const NOW: SystemTime = SystemTime::UNIX_EPOCH;
/// The fixture's change: the 128x72 half's first IDR, 90 kHz.
const CHANGE: i64 = 309_840;

/// An access unit's fields, copyable.
#[derive(Clone)]
struct Au {
    data: Vec<u8>,
    idr: bool,
    sps: Option<Vec<u8>>,
    pps: Option<Vec<u8>>,
}

impl Au {
    fn of(au: codec::AccessUnit) -> Self {
        Self {
            data: au.data,
            idr: au.idr,
            sps: au.sps,
            pps: au.pps,
        }
    }

    fn unit(self) -> codec::AccessUnit {
        codec::AccessUnit {
            data: self.data,
            idr: self.idr,
            sps: self.sps,
            pps: self.pps,
        }
    }
}

#[derive(Clone)]
enum Event {
    Video(i64, i64, Au),
    Aac(i64, AacConfig, Vec<u8>),
    Opus(i64, Vec<u8>),
}

impl Event {
    fn at(&self) -> i64 {
        match self {
            Self::Video(dts, ..) | Self::Aac(dts, ..) | Self::Opus(dts, ..) => *dts,
        }
    }
}

/// The fixture's events, in file order, video as access units.
fn events() -> Vec<Event> {
    let mut out = Vec::new();
    elementary(FIXTURE, |e| match e {
        Es::Video { dts, pts, annexb } => {
            out.push(Event::Video(dts, pts, Au::of(codec::access_unit(&annexb))));
        }
        Es::Audio {
            pts,
            config,
            payload,
        } => out.push(Event::Aac(pts, config, payload)),
    });
    out
}

fn aac() -> AacConfig {
    events()
        .into_iter()
        .find_map(|e| match e {
            Event::Aac(_, config, _) => Some(config),
            _ => None,
        })
        .expect("AAC")
}

/// Opus packets of the 20 ms Ogg fixture (RFC 7845: OpusHead and OpusTags,
/// then audio), each with its 90 kHz time from `start`, repeated until
/// `until`. Repeated packets have equal payloads, so counts are compared
/// in order, not as sets.
fn opus_events(start: i64, until: i64) -> Vec<Event> {
    let mut packets = Vec::new();
    let mut data = OPUS_20;
    let mut current = Vec::new();
    while data.len() >= 27 {
        let count = usize::from(data[26]);
        let table = &data[27..27 + count];
        let mut body = &data[27 + count..];
        let mut used = 0;
        for &lacing in table {
            let (segment, rest) = body.split_at(usize::from(lacing));
            current.extend_from_slice(segment);
            body = rest;
            used += usize::from(lacing);
            if lacing < 255 {
                packets.push(std::mem::take(&mut current));
            }
        }
        data = &data[27 + count + used..];
    }
    // Audio packets after OpusHead and OpusTags, repeated to cover the span.
    let audio: Vec<Vec<u8>> = packets.into_iter().skip(2).collect();
    let mut at = start;
    let mut out = Vec::new();
    for p in audio.iter().cycle().cloned() {
        if at >= until {
            break;
        }
        let samples = i64::from(codec::opus_packet(&p).expect("Opus").samples());
        out.push(Event::Opus(at, p));
        at += samples * 90_000 / 48_000;
    }
    out
}

/// Samples of `track` in every part the muxer has, in order.
fn track_samples(m: &Muxer, track: u32) -> Vec<Vec<u8>> {
    let mut out = Vec::new();
    for part in parts(m) {
        let moof = Moof::decode(&mut part.data.as_ref()).expect("moof");
        for traf in moof.traf.iter().filter(|t| t.tfhd.track_id == track) {
            for run in &traf.trun {
                let mut offset = run.data_offset.expect("offset") as usize;
                for entry in run.samples.iter() {
                    let end = offset + entry.size.expect("size") as usize;
                    out.push(part.data[offset..end].to_vec());
                    offset = end;
                }
            }
        }
    }
    out
}

fn parts(m: &Muxer) -> Vec<Arc<Part>> {
    (0..m.next_part_id())
        .filter_map(|id| match m.part(id) {
            crate::PartLookup::Found(p) => Some(p),
            _ => None,
        })
        .collect()
}

/// Every part's video sample durations add up to its duration (90 kHz).
fn assert_honest_parts(m: &Muxer) {
    for part in parts(m) {
        let moof = Moof::decode(&mut part.data.as_ref()).expect("moof");
        let Some(video) = moof.traf.iter().find(|t| t.tfhd.track_id == VIDEO_TRACK) else {
            continue;
        };
        let sum: u64 = video
            .trun
            .iter()
            .flat_map(|r| r.samples.iter())
            .map(|e| u64::from(e.duration.expect("duration")))
            .sum();
        let want = (part.duration.as_nanos() * 90_000 / 1_000_000_000) as u64;
        assert!(
            sum.abs_diff(want) <= 1,
            "part {}: samples {sum} ticks, duration {want}",
            part.id
        );
    }
}

/// The playlist rules after every step, and the targets once fixed.
#[derive(Default)]
struct Watch {
    check: playlist::RuleCheck,
    targets: Option<(u64, Duration)>,
}

impl Watch {
    fn step(&mut self, m: Option<&Muxer>) {
        let Some(m) = m.filter(|m| m.has_content()) else {
            return;
        };
        self.check
            .check(&playlist::media(m, "p"))
            .expect("every playlist keeps the HLS rules");
        let now = (m.target_duration(), m.part_target());
        assert_eq!(*self.targets.get_or_insert(now), now, "targets unchanged");
    }
}

fn config() -> MuxerConfig {
    // A window that keeps every part of the run.
    MuxerConfig {
        segment_count: 64,
        ..MuxerConfig::default()
    }
}

/// Feeds `events` to `es`, ending with the interrupt a disconnect makes.
fn feed(es: &mut EsIngest, events: &[Event], watch: &mut Watch) -> Update {
    let mut all = Update::default();
    for e in events {
        let up = match e.clone() {
            Event::Video(dts, pts, au) => es.video(dts, pts, au.unit(), NOW),
            Event::Aac(pts, config, payload) => es.audio_at(pts, config, &payload, NOW),
            Event::Opus(pts, packet) => es.opus_at(pts, &packet, NOW),
        }
        .expect("fixture");
        all.merge(up);
        watch.step(es.muxer());
    }
    all
}

fn finish(es: &mut EsIngest, watch: &mut Watch) -> Update {
    let up = es.muxer_mut().expect("muxer").interrupt(NOW);
    watch.step(es.muxer());
    up
}

/// What should come out: every video AU from the first IDR on, and every
/// audio frame from that IDR's time on. Left as it was at the start of a
/// stream (no interrupt is involved): audio before the first keyframe has
/// no run to join, and of the audio that arrives before the first part
/// opens, at the stream's second video frame, only the last frame is kept.
fn expected(events: &[Event]) -> (Vec<Vec<u8>>, Vec<Vec<u8>>) {
    let first = events
        .iter()
        .find_map(|e| match e {
            Event::Video(dts, _, au) if au.idr => Some(*dts),
            _ => None,
        })
        .unwrap_or(0);
    let second = events
        .iter()
        .enumerate()
        .filter(|(_, e)| matches!(e, Event::Video(..)))
        .nth(1)
        .map_or(0, |(i, _)| i);
    let early: Vec<usize> = (0..second)
        .filter(|&i| matches!(&events[i], Event::Aac(p, ..) | Event::Opus(p, _) if *p >= first))
        .collect();
    let dropped = &early[..early.len().saturating_sub(1)];
    let mut video = Vec::new();
    let mut audio = Vec::new();
    for (i, e) in events.iter().enumerate() {
        match e {
            Event::Video(dts, _, au) if *dts >= first => video.push(au.data.clone()),
            Event::Aac(pts, _, p) | Event::Opus(pts, p)
                if *pts >= first && !dropped.contains(&i) =>
            {
                audio.push(p.clone());
            }
            _ => {}
        }
    }
    (video, audio)
}

/// Every run ends with its media: each segment that a discontinuity
/// follows, and the last, lasts as long as its parts do (within a tick a
/// part), so a gap at a cut falls at the discontinuity. A playlist cannot
/// show this ([`playlist::RuleCheck`] allows a clamped part's hole).
fn assert_runs_end_with_their_media(m: &Muxer) {
    let segments: Vec<_> = m
        .entries()
        .iter()
        .filter_map(|e| match e {
            crate::muxer::Entry::Segment(s) => Some(s.clone()),
            crate::muxer::Entry::Gap { .. } => None,
        })
        .collect();
    for (i, segment) in segments.iter().enumerate() {
        let ends_run = segments.get(i + 1).is_none_or(|next| next.discontinuity);
        if !ends_run {
            continue;
        }
        let parts: Duration = segment.parts.iter().map(|p| p.duration).sum();
        let slack = Duration::from_nanos(11_200 * segment.parts.len() as u64);
        assert!(
            segment.duration.abs_diff(parts) <= slack,
            "segment {} ends a run lasting {:?}, its parts {parts:?}",
            segment.id,
            segment.duration
        );
    }
}

fn assert_all_out(es: &EsIngest, events: &[Event], what: &str) {
    let m = es.muxer().expect("muxer");
    assert_runs_end_with_their_media(m);
    let (video, audio) = expected(events);
    let (got_video, got_audio) = (track_samples(m, VIDEO_TRACK), track_samples(m, AUDIO_TRACK));
    assert_eq!(
        (got_video.len(), got_audio.len()),
        (video.len(), audio.len()),
        "{what}: video and audio frames out of those in"
    );
    assert_eq!(got_video, video, "{what}: video payloads");
    assert_eq!(got_audio, audio, "{what}: audio payloads");
    assert_honest_parts(m);
}

fn aac_ingest() -> EsIngest {
    let mut es = EsIngest::new(config());
    es.audio_config(aac());
    es
}

// The trun itself must meet the 85% floor, even if sound from the
// preceding picture part plays across the start of this part.
fn assert_real_aac_parts(m: &Muxer, rate: u32, first_sample: u64, expected_end: u64) {
    let target = m.part_target().as_millis() as u64 * u64::from(rate);
    let mut end = first_sample;
    for entry in m.entries() {
        let crate::muxer::Entry::Segment(segment) = entry else {
            continue;
        };
        for (i, p) in segment.parts.iter().enumerate() {
            let moof = Moof::decode(&mut p.data.as_ref()).expect("moof");
            let Some(traf) = moof.traf.iter().find(|t| t.tfhd.track_id == AUDIO_TRACK) else {
                continue;
            };
            assert_eq!(
                traf.tfdt
                    .as_ref()
                    .expect("AAC clock")
                    .base_media_decode_time,
                end
            );
            let samples: u64 = traf
                .trun
                .iter()
                .flat_map(|tr| tr.samples.iter())
                .map(|s| u64::from(s.duration.expect("audio duration")))
                .sum();
            end += samples;
            if m.part_tracks(p.id) != Some(TrackSet::AudioOnly) {
                continue;
            }
            assert!(p.independent);
            assert!(samples > 0 && samples * 1000 <= target);
            if i + 1 < segment.parts.len() {
                assert!(
                    samples * 100_000 >= target * 85,
                    "{rate} Hz, {} real samples below 85% of {:?}, advertised {:?}",
                    samples,
                    m.part_target(),
                    p.duration
                );
            }
        }
    }
    assert_eq!(end, expected_end);
}

// Every offset of the first AAC frame within its 1024-sample period,
// including all phases reached by clocks starting together at zero.
#[test]
fn transport_phase_sweep_keeps_complete_audio_after_the_picture() {
    for (fps, rate, index, part_ms, concert) in [
        (60, 64_000, 2, 50, false),
        (60, 32_000, 5, 85, false),
        (50, 44_100, 4, 100, false),
        (60, 44_100, 4, 100, false),
        (60, 44_100, 4, 100, true),
        (60, 48_000, 3, 100, false),
        (30, 16_000, 8, 200, false),
        (30, 16_000, 8, 200, true),
        (30, 22_050, 7, 200, false),
        (30, 24_000, 6, 200, false),
        (30, 24_000, 6, 200, true),
        (30, 44_100, 4, 200, false),
        (30, 44_100, 4, 200, true),
        (30, 48_000, 3, 200, false),
        (30, 48_000, 3, 200, true),
    ] {
        let cfg = MuxerConfig {
            part_min: Duration::from_millis(part_ms),
            ..MuxerConfig::default()
        };
        let audio = AacConfig {
            sample_rate: rate,
            sample_rate_index: index,
            ..crate::muxer::tests::aac()
        };
        for phase in 0..1024 {
            let mut m = Muxer::new(cfg, crate::muxer::tests::video(), Some(audio));
            if concert {
                m.enable_concert_audio();
            }
            let mut i = 0;
            let count = u64::from(rate) / 1024 + 24;
            for k in 0..count {
                let at = ((phase + k * 1024) * 90_000).div_ceil(u64::from(rate)) as i64;
                while i < fps + 6 && i * 90_000 / fps <= at {
                    let dts = i * 90_000 / fps;
                    m.push_video(dts, dts, i % fps == 0, Bytes::from_static(b"v"), NOW)
                        .expect("video frame");
                    if i == 0 {
                        m.prepare_startup_audio(NOW);
                    }
                    i += 1;
                }
                m.push_audio(at, Bytes::from_static(b"a"))
                    .expect("AAC unit");
                if concert && i == fps + 6 {
                    m.hold_next_gap();
                    m.advance_concert_audio().expect("live hold");
                }
            }
            let mut watch = Watch::default();
            watch.step(Some(&m));
            m.hold_next_gap();
            let update = m.interrupt(NOW);
            assert_eq!(
                (m.audio_units(), update.media_loss),
                ((count, 0), false),
                "{rate} Hz, {fps} fps, concert {concert}, phase {phase}"
            );
            watch.step(Some(&m));
            assert_honest_parts(&m);
            assert_real_aac_parts(&m, rate, phase, phase + count * 1024);
            assert_runs_end_with_their_media(&m);
        }
    }
}

// The final picture part is too short to move its cut back to the AAC
// boundary. The following independent parts must keep all received units.
#[test]
fn transport_straddler_keeps_the_audio_tail_and_recording_clock() {
    for (fps, rate, index, pictures, count, missing) in [
        (30, 16_000, 8, 36, 50, None),
        (30, 22_050, 7, 42, 70, None),
        (30, 24_000, 6, 36, 81, None),
        (30, 48_000, 3, 36, 161, Some(57)),
        (60, 48_000, 3, 132, 150, None),
        (60, 44_100, 4, 84, 120, None),
        (60, 44_100, 4, 102, 150, None),
    ] {
        let cfg = MuxerConfig {
            part_min: Duration::from_millis(if fps == 60 { 100 } else { 200 }),
            ..MuxerConfig::default()
        };
        let audio = AacConfig {
            sample_rate: rate,
            sample_rate_index: index,
            ..crate::muxer::tests::aac()
        };
        for reconnect in [true, false] {
            let mut m = Muxer::new(cfg, crate::muxer::tests::video(), Some(audio));
            let mut expected = Vec::new();
            let video = Bytes::from_static(b"v");
            let stamp = |k: u64| (k * 1024 * 90_000).div_ceil(u64::from(rate)) as i64;
            let mut i = 0;
            for k in 0..count {
                while i < pictures && i * 90_000 / fps <= stamp(k) {
                    let at = i * 90_000 / fps;
                    m.push_video(at, at, i % fps == 0, video.clone(), NOW)
                        .expect("video frame");
                    if i == 0 {
                        m.prepare_startup_audio(NOW);
                    }
                    i += 1;
                }
                if Some(k) != missing {
                    let bytes = k.to_be_bytes().to_vec();
                    m.push_audio(stamp(k), Bytes::from(bytes.clone()))
                        .expect("AAC unit");
                    expected.push(bytes);
                }
            }
            m.hold_next_gap();
            let resume = if reconnect { 0 } else { 450_000 };
            let update = if reconnect {
                let up = m.interrupt(NOW);
                m.push_video(0, 0, true, video.clone(), NOW)
                    .expect("fresh IDR");
                up
            } else {
                m.push_video(resume, resume, true, video.clone(), NOW)
                    .expect("IDR after loss")
            };
            assert_eq!(
                m.audio_units(),
                (expected.len() as u64, 0),
                "{rate} Hz, {fps} fps"
            );
            assert!(update.segment && !update.media_loss);
            m.push_audio(resume, Bytes::from_static(b"new"))
                .expect("new AAC");
            assert!(!m.interrupt(NOW).media_loss);
            expected.push(b"new".to_vec());
            assert_eq!(track_samples(&m, AUDIO_TRACK), expected);
            assert_honest_parts(&m);
            assert_real_aac_parts(&m, rate, 0, (count + 1) * 1024);
            assert_runs_end_with_their_media(&m);
            playlist::RuleCheck::default()
                .check(&playlist::media(&m, "p"))
                .expect("valid held parts");

            let mut origin = None;
            let mut end = 0;
            let mut played = 0;
            let mut tails = 0;
            let mut cuts = 0;
            for p in parts(&m) {
                played += ((p.duration.as_nanos() * 90_000 + 500_000_000) / 1_000_000_000) as u64;
                let tail = m.part_tracks(p.id) == Some(TrackSet::AudioOnly);
                if tail {
                    assert!(p.independent);
                    tails += 1;
                }
                if let Some(cut) = p.recording_cut {
                    assert_eq!(cut.pts_90khz, stamp(count) as u64);
                    assert_eq!(end, count * 1024);
                    cuts += 1;
                }
                let (bytes, _) =
                    crate::fmp4::rebase_part_for_file_timed(&p.data, Some(rate), &mut origin)
                        .expect("recording fragment");
                let moof = Moof::decode(&mut bytes.as_ref()).expect("recorded moof");
                for track in moof.traf.iter().filter(|t| t.tfhd.track_id == AUDIO_TRACK) {
                    assert_eq!(
                        track
                            .tfdt
                            .as_ref()
                            .expect("AAC base")
                            .base_media_decode_time,
                        end
                    );
                    for sample in track.trun.iter().flat_map(|r| r.samples.iter()) {
                        end += u64::from(sample.duration.expect("sample duration"));
                    }
                }
                if tail {
                    // The first tail can begin with sound already
                    // stored in the picture part. Its advertised end
                    // must still coincide with its final AAC sample.
                    assert_eq!(played, (end * 90_000).div_ceil(u64::from(rate)));
                }
            }
            assert_eq!((cuts, end), (1, (count + 1) * 1024));
            assert!(tails > 1);
        }
    }
}

/// The codec epoch change with the fixture in time order, then the end.
#[test]
fn an_epoch_change_keeps_every_video_and_aac_frame() {
    let mut events = events();
    let from = events
        .iter()
        .position(|e| e.at() >= CHANGE - 9_000)
        .expect("the change");
    events[from..].sort_by_key(Event::at);
    let mut es = aac_ingest();
    let mut watch = Watch::default();
    let up = feed(&mut es, &events, &mut watch);
    assert!(up.restarted, "the change starts an epoch");
    assert!(!up.media_loss, "nothing lost");
    assert!(!finish(&mut es, &mut watch).media_loss);
    assert_all_out(&es, &events, "epoch change");
    assert_continuous_audio(es.muxer().expect("muxer"));
}

/// In the fixture's own order, its audio PES arrive up to 200 ms after the
/// video they go with (FFmpeg packs several AAC frames a PES). The frame
/// stamped just before the change (3.4213 s) then arrives after the new
/// run's first part has closed: no part it fits is open, so it is dropped.
/// The loss is the old epoch's (its audio stops short of its end), so it is
/// counted against epoch 0, not reported by the new run's updates.
/// Everything else comes out.
#[test]
fn late_audio_after_the_new_runs_first_part_is_counted_for_the_old_epoch() {
    let events = events();
    let mut es = aac_ingest();
    let mut watch = Watch::default();
    let up = feed(&mut es, &events, &mut watch);
    assert!(up.restarted && !up.media_loss, "the new run lost nothing");
    let m = es.muxer_mut().expect("muxer");
    assert_eq!(m.take_late_audio_loss(), vec![0], "the old epoch lost it");
    assert_eq!(m.late_audio_epoch(), None, "audio caught up");
    finish(&mut es, &mut watch);
    let late = events
        .iter()
        .find_map(|e| match e {
            Event::Aac(pts, _, p) if *pts == 307_920 => Some(p.clone()),
            _ => None,
        })
        .expect("the late frame");
    let kept: Vec<Event> = events
        .iter()
        .filter(|e| !matches!(e, Event::Aac(_, _, p) if *p == late))
        .cloned()
        .collect();
    assert_all_out(&es, &kept, "late audio");
    assert_continuous_audio_but_for(es.muxer().expect("muxer"), 1024);
}

/// A late frame dropped and then the stream's end: the loss is counted
/// when the next audio frame drops it, though no video came after it, and
/// the window stays open for it until then.
#[test]
fn late_audio_lost_just_before_the_end_is_counted_for_its_epoch() {
    let events = events();
    // Up to and including the late frame, and no video after it.
    let late = events
        .iter()
        .position(|e| matches!(e, Event::Aac(pts, ..) if *pts == 307_920))
        .expect("the late frame");
    let mut es = aac_ingest();
    let mut watch = Watch::default();
    // The new run's first part must have closed before the late frame
    // comes; in the fixture's order it has, by the frame's arrival.
    let up = feed(&mut es, &events[..late], &mut watch);
    assert!(up.restarted && !up.media_loss);
    let m = es.muxer_mut().expect("muxer");
    assert_eq!(m.late_audio_epoch(), Some(0), "epoch 0's audio may come");
    assert!(m.take_late_audio_loss().is_empty());
    feed(&mut es, &events[late..=late], &mut watch);
    // The frame is held until the next audio places or drops it.
    let m = es.muxer_mut().expect("muxer");
    assert!(m.take_late_audio_loss().is_empty(), "held, not yet dropped");
    let next_audio = events[late + 1..]
        .iter()
        .find(|e| matches!(e, Event::Aac(..)))
        .cloned()
        .expect("audio after it");
    feed(&mut es, &[next_audio], &mut watch);
    assert_eq!(
        es.muxer_mut().expect("muxer").take_late_audio_loss(),
        vec![0]
    );
    assert!(!finish(&mut es, &mut watch).media_loss, "not the new run's");
    assert_eq!(es.muxer().expect("muxer").late_audio_epoch(), None);
}

/// Video pauses for more than a second before the new IDR while audio
/// carries on: too long a gap to hold, so the change cuts as a break does,
/// and the audio in the gap that no part can take is reported.
#[test]
fn an_epoch_change_after_a_pause_over_a_second_reports_the_loss() {
    for pause in [90_001, 180_000] {
        let mut events: Vec<Event> = events()
            .into_iter()
            .map(|e| match e {
                Event::Video(dts, pts, au) if dts >= CHANGE => {
                    Event::Video(dts + pause, pts + pause, au)
                }
                Event::Aac(pts, config, p) if pts >= CHANGE => Event::Aac(pts + pause, config, p),
                other => other,
            })
            .collect();
        // Audio carries on through the pause.
        let config = aac();
        let mut gap = Vec::new();
        let mut at = CHANGE;
        while at < CHANGE + pause {
            gap.push(Event::Aac(
                at,
                config,
                vec![0x21, 0x10, 0x04, 0x60, 0x8c, 0x1c],
            ));
            at += 1920;
        }
        events.extend(gap);
        let from = events
            .iter()
            .position(|e| e.at() >= CHANGE - 9_000)
            .expect("the change");
        events[from..].sort_by_key(Event::at);
        let mut es = aac_ingest();
        let mut watch = Watch::default();
        let up = feed(&mut es, &events, &mut watch);
        assert!(up.restarted, "{pause}: the change starts an epoch");
        assert!(up.media_loss, "{pause}: the audio in the gap is reported");
        finish(&mut es, &mut watch);
    }
}

/// The video parts of `epoch`: each one's decode time and end, 90 kHz.
fn video_spans(m: &Muxer, epoch: u64) -> Vec<(u64, u64)> {
    parts(m)
        .into_iter()
        .filter(|p| p.initialization.id == epoch)
        .filter_map(|part| {
            let moof = Moof::decode(&mut part.data.as_ref()).expect("moof");
            let video = moof.traf.iter().find(|t| t.tfhd.track_id == VIDEO_TRACK)?;
            let base = video.tfdt.as_ref().expect("tfdt").base_media_decode_time;
            let length: u64 = video
                .trun
                .iter()
                .flat_map(|r| r.samples.iter())
                .map(|e| u64::from(e.duration.expect("duration")))
                .sum();
            Some((base, base + length))
        })
        .collect()
}

/// [`Muxer::reconfigure_with_audio_at`], then an interrupt before the new
/// keyframe comes (the publisher left): the next connection, whose clock
/// starts again at 0, carries on where the old run ended, as it does after
/// [`Muxer::reconfigure_with_audio`].
#[test]
fn an_interrupt_before_a_cuts_keyframe_resumes_where_the_run_ended() {
    use crate::muxer::tests::{aac, feed, video};
    for continuing in [true, false] {
        let mut m = Muxer::new(config(), video(), Some(aac()));
        feed(&mut m, 0..90, 30);
        let audio = Some(AudioConfig::Aac(aac()));
        if continuing {
            m.reconfigure_with_audio_at(Some(video()), audio, 270_000, NOW)
        } else {
            m.reconfigure_with_audio(Some(video()), audio, NOW)
        }
        .expect("a new epoch");
        m.interrupt(NOW);
        feed(&mut m, 0..60, 30);
        m.interrupt(NOW);
        let old = video_spans(&m, 0);
        let new = video_spans(&m, 1);
        let end = old.last().expect("old parts").1;
        let start = new.first().expect("new parts").0;
        assert_eq!(start, end, "continuing {continuing}: resumes at the end");
    }
}

/// A stall clamped into the open part, then a break before the next frame:
/// the segment ends with its media, not after the stall's hole, and the
/// next run resumes there, so `EXTINF` is the sum of its parts before the
/// discontinuity and output time has no hole.
#[test]
fn a_break_after_a_clamped_stall_ends_the_segment_with_its_media() {
    use crate::muxer::tests::{aac, feed, video};
    let mut m = Muxer::new(config(), video(), Some(aac()));
    let mut check = playlist::RuleCheck::default();
    feed(&mut m, 0..95, 30);
    let mut push = |m: &mut Muxer, dts: i64, sync: bool| {
        m.push_video(dts, dts, sync, Bytes::from(vec![0u8; 100]), NOW)
            .expect("video");
        if m.has_content() {
            check
                .check(&playlist::media(m, "p"))
                .expect("every playlist keeps the HLS rules");
        }
    };
    // Frame 94 lasts 0.7 s (clamped), the frame after it 1.5 s (a break).
    push(&mut m, 282_000 + 63_000, false);
    push(&mut m, 282_000 + 63_000 + 135_000, true);
    for i in 1..40 {
        push(&mut m, 480_000 + i * 3000, i % 30 == 0);
    }
    m.interrupt(NOW);
    check
        .check(&playlist::media(&m, "p"))
        .expect("every playlist keeps the HLS rules");
    assert_runs_end_with_their_media(&m);
    let spans = video_spans(&m, 0);
    let resumed = spans
        .windows(2)
        .find(|w| w[1].0 != w[0].1)
        .map(|w| (w[0].1, w[1].0));
    assert_eq!(resumed, None, "no hole in output time: {spans:?}");
}

/// A short stall clamped into an open part, then a break: while the open
/// part's span counts the stall's hole, older part tags leave the playlist;
/// the run then ends with its media and the edge steps back by the hole.
/// The tags must not be listed again (RFC 8216bis 6.2.1), and each part
/// must stay served three target durations after its tag first left.
/// Rendered after every push, across stall lengths (up to the break gap)
/// and positions.
#[test]
fn part_tags_removed_before_a_run_end_are_never_listed_again() {
    use crate::muxer::tests::{aac, video};
    let mut failures = Vec::new();
    for stall_ms in (50..=900).step_by(50) {
        for at in 186..202 {
            let pool = Arc::new(sapflow_core::fragment::FragmentQuota::new(
                crate::muxer::RETENTION_POOL_BYTES,
            ));
            let mut m =
                Muxer::new(MuxerConfig::default(), video(), Some(aac())).with_retention_pool(pool);
            let mut retention = playlist::RetentionCheck::default();
            let mut audio = 0i64;
            let mut dts = 0i64;
            let mut result = Ok(());
            for i in 0..300i64 {
                while audio <= dts {
                    m.push_audio(audio, Bytes::from_static(b"aac"))
                        .expect("audio");
                    audio += 1920;
                    result = result.and_then(|()| retention.check(&m));
                }
                m.push_video(dts, dts, i % 30 == 0, Bytes::from(vec![0u8; 100]), NOW)
                    .expect("video");
                result = result.and_then(|()| retention.check(&m));
                dts += 3000;
                if i == at {
                    dts += stall_ms * 90;
                } else if i == at + 1 {
                    // A break: the frame before it is dropped and the run
                    // ends with its media.
                    dts += 135_000;
                    audio = dts;
                }
            }
            if let Err(e) = result {
                failures.push(format!("{stall_ms} ms at {at}: {e}"));
            }
        }
    }
    assert!(
        failures.is_empty(),
        "{} of 288: {:?}",
        failures.len(),
        &failures[..failures.len().min(5)]
    );
}

/// A timestamp at the edge of `i64` after an interrupt rebases without
/// overflowing.
#[test]
fn an_extreme_timestamp_after_an_interrupt_does_not_overflow() {
    use crate::muxer::tests::{aac, feed, video};
    for dts in [i64::MIN, i64::MAX] {
        let mut m = Muxer::new(config(), video(), Some(aac()));
        feed(&mut m, 0..90, 30);
        m.interrupt(NOW);
        let _ = m.push_video(dts, dts, true, Bytes::from(vec![0u8; 100]), NOW);
        let _ = m.push_video(dts, dts, true, Bytes::from(vec![0u8; 100]), NOW);
    }
}

/// Audio carried past the old run at a cut, then a change of audio
/// configuration: the carried samples are of the old one and go, reported.
/// With the same configuration they are kept.
#[test]
fn carried_audio_goes_with_its_audio_configuration() {
    use crate::muxer::tests::{aac, feed, video};
    for (changed, lost) in [(false, false), (true, true)] {
        let mut m = Muxer::new(config(), video(), Some(aac()));
        feed(&mut m, 0..90, 30);
        // Audio runs 600 ms past the held frame (267000), further than the
        // open part's room.
        let mut at = 270_000;
        while at < 324_000 {
            m.push_audio(at, Bytes::from_static(b"aac")).expect("audio");
            at += 1920;
        }
        let next = if changed {
            AacConfig {
                channels: 1,
                ..aac()
            }
        } else {
            aac()
        };
        let up = m
            .reconfigure_with_audio_at(Some(video()), Some(AudioConfig::Aac(next)), 330_000, NOW)
            .expect("a new epoch");
        assert_eq!(up.media_loss, lost, "audio changed: {changed}");
    }
}

/// The late-audio window: open after a cut with the audio short of the new
/// keyframe, closed with no loss once audio stamped at or after it comes,
/// and closed with the epoch counted as lost if video runs two seconds on
/// with no such audio.
#[test]
fn the_late_audio_window_closes_on_audio_or_after_two_seconds() {
    use crate::muxer::tests::{aac, video};
    for audio_comes in [true, false] {
        let mut m = Muxer::new(config(), video(), Some(aac()));
        let push = |m: &mut Muxer, from: i64, to: i64, audio: bool| {
            let mut next_audio = from * 3000;
            for i in from..to {
                let dts = i * 3000;
                while audio && next_audio <= dts {
                    m.push_audio(next_audio, Bytes::from_static(b"aac"))
                        .expect("audio");
                    next_audio += 1920;
                }
                m.push_video(dts, dts, i % 30 == 0, Bytes::from(vec![0u8; 100]), NOW)
                    .expect("video");
            }
        };
        // Audio stops 200 ms before the last frame of the old run.
        push(&mut m, 0, 84, true);
        push(&mut m, 84, 90, false);
        m.reconfigure_with_audio_at(Some(video()), Some(AudioConfig::Aac(aac())), 270_000, NOW)
            .expect("a new epoch");
        assert_eq!(m.late_audio_epoch(), Some(0));
        push(&mut m, 90, 91, false);
        if audio_comes {
            // From where it stopped, so the first frames are late.
            let mut at = 252_000;
            while at < 276_000 {
                m.push_audio(at, Bytes::from_static(b"aac")).expect("audio");
                at += 1920;
            }
            assert_eq!(m.late_audio_epoch(), None, "caught up");
            assert!(m.take_late_audio_loss().is_empty(), "joined the first part");
        } else {
            push(&mut m, 91, 150, false);
            assert_eq!(m.late_audio_epoch(), Some(0), "under two seconds");
            push(&mut m, 150, 152, false);
            assert_eq!(m.late_audio_epoch(), None, "two seconds on");
            assert_eq!(m.take_late_audio_loss(), vec![0], "its audio is short");
        }
    }
}

/// Audio-only Opus through a codec change of its own (a new channel count
/// on reconnect, which reconfigures the audio track): every packet out.
#[test]
fn an_audio_only_opus_epoch_change_keeps_every_packet() {
    let first = opus_events(0, 90_000);
    let second = opus_events(90_000, 2 * 90_000);
    let mut es = EsIngest::new(config());
    es.opus_config(OpusConfig::STEREO).expect("stereo");
    es.declare_tracks(TrackSet::AudioOnly, NOW)
        .expect("audio only");
    let mut watch = Watch::default();
    feed(&mut es, &first, &mut watch);
    let m = es.muxer_mut().expect("muxer");
    let up = m
        .reconfigure_with_audio(None, Some(AudioConfig::Opus(OpusConfig::MONO)), NOW)
        .expect("a new audio epoch");
    assert!(!up.media_loss);
    // The fixture's packets are stereo; the new epoch only has to keep
    // whatever comes, so count them through it.
    feed(&mut es, &second, &mut watch);
    finish(&mut es, &mut watch);
    let m = es.muxer().expect("muxer");
    assert_eq!(m.current_initialization_id(), 1);
    let audio: Vec<Vec<u8>> = first
        .iter()
        .chain(&second)
        .filter_map(|e| match e {
            Event::Opus(_, p) => Some(p.clone()),
            _ => None,
        })
        .collect();
    assert_eq!(track_samples(m, AUDIO_TRACK), audio);
}

/// As [`assert_continuous_audio`], but allowing one gap of up to
/// `samples`, where a frame was dropped.
fn assert_continuous_audio_but_for(m: &Muxer, samples: u64) {
    let mut end: Option<u64> = None;
    let mut gaps = 0;
    for part in parts(m) {
        let moof = Moof::decode(&mut part.data.as_ref()).expect("moof");
        let Some(audio) = moof.traf.iter().find(|t| t.tfhd.track_id == AUDIO_TRACK) else {
            continue;
        };
        let base = audio.tfdt.as_ref().expect("tfdt").base_media_decode_time;
        if let Some(previous) = end
            && base.abs_diff(previous) > 2
        {
            assert!(
                base > previous && base - previous <= samples + 2,
                "part {}: a gap of {} samples",
                part.id,
                base as i64 - previous as i64
            );
            gaps += 1;
        }
        end = Some(
            base + audio
                .trun
                .iter()
                .flat_map(|r| r.samples.iter())
                .map(|e| u64::from(e.duration.expect("duration")))
                .sum::<u64>(),
        );
    }
    assert!(gaps <= 1, "{gaps} gaps");
}

/// As above, but video pauses 300 ms before the new IDR while audio carries
/// on, as a browser restarting its encoder does.
#[test]
fn an_epoch_change_after_a_video_pause_keeps_every_frame() {
    let mut events: Vec<Event> = events()
        .into_iter()
        .map(|e| match e {
            Event::Video(dts, pts, au) if dts >= CHANGE => {
                Event::Video(dts + 27_000, pts + 27_000, au)
            }
            other => other,
        })
        .collect();
    // Arrival in time order from just before the change; the stream's
    // start keeps its file order.
    let from = events
        .iter()
        .position(|e| e.at() >= CHANGE - 9_000)
        .expect("the change");
    events[from..].sort_by_key(Event::at);
    let mut es = aac_ingest();
    let mut watch = Watch::default();
    let up = feed(&mut es, &events, &mut watch);
    assert!(!up.media_loss, "nothing lost");
    finish(&mut es, &mut watch);
    assert_all_out(&es, &events, "epoch change after a pause");
}

/// A publisher leaves (the disconnect's interrupt) and another resumes the
/// stream with a new configuration.
#[test]
fn a_reconnect_keeps_every_frame_of_both_connections() {
    let events = events();
    let (first, second): (Vec<Event>, Vec<Event>) =
        events.iter().cloned().partition(|e| e.at() < CHANGE);
    let mut watch = Watch::default();
    let mut es = aac_ingest();
    feed(&mut es, &first, &mut watch);
    let mut held = es.take_muxer().expect("muxer");
    held.interrupt(NOW);
    let mut back = EsIngest::resume(config(), held);
    back.audio_config(aac());
    feed(&mut back, &second, &mut watch);
    finish(&mut back, &mut watch);
    let m = back.muxer().expect("muxer");
    let (mut video, mut audio) = expected(&first);
    let (v2, a2) = expected(&second);
    video.extend(v2);
    audio.extend(a2);
    assert_eq!(
        (
            track_samples(m, VIDEO_TRACK).len(),
            track_samples(m, AUDIO_TRACK).len()
        ),
        (video.len(), audio.len()),
        "reconnect: video and audio frames out of those in"
    );
    assert_eq!(track_samples(m, VIDEO_TRACK), video);
    assert_eq!(track_samples(m, AUDIO_TRACK), audio);
    assert_honest_parts(m);
}

/// Audio a little ahead of video at the change: audio stamped after the
/// new keyframe arrives before it. It is carried into the new run, and the
/// audio timeline runs on across the boundary with no hole or overlap.
#[test]
fn an_epoch_change_with_audio_ahead_carries_it_into_the_new_run() {
    let mut events = events();
    // Video from the change on arrives 250 ms later than its own time.
    let late: Vec<Event> = events
        .iter()
        .filter(|e| matches!(e, Event::Video(dts, ..) if *dts >= CHANGE))
        .cloned()
        .collect();
    events.retain(|e| !matches!(e, Event::Video(dts, ..) if *dts >= CHANGE));
    for e in late {
        let arrives = e.at() + 22_500;
        let at = events
            .iter()
            .position(|x| x.at() > arrives)
            .unwrap_or(events.len());
        events.insert(at, e);
    }
    let mut es = aac_ingest();
    let mut watch = Watch::default();
    let up = feed(&mut es, &events, &mut watch);
    assert!(up.restarted && !up.media_loss);
    finish(&mut es, &mut watch);
    assert_all_out(&es, &events, "audio ahead");
    assert_continuous_audio(es.muxer().expect("muxer"));
}

/// Each part's audio starts where the previous part's ended, at 48 kHz.
fn assert_continuous_audio(m: &Muxer) {
    let mut end: Option<u64> = None;
    for part in parts(m) {
        let moof = Moof::decode(&mut part.data.as_ref()).expect("moof");
        let Some(audio) = moof.traf.iter().find(|t| t.tfhd.track_id == AUDIO_TRACK) else {
            continue;
        };
        let base = audio.tfdt.as_ref().expect("tfdt").base_media_decode_time;
        let length: u64 = audio
            .trun
            .iter()
            .flat_map(|r| r.samples.iter())
            .map(|e| u64::from(e.duration.expect("duration")))
            .sum();
        if let Some(previous) = end {
            assert!(
                base.abs_diff(previous) <= 2,
                "part {}: audio at {base}, the last ended at {previous}",
                part.id
            );
        }
        end = Some(base + length);
    }
}

/// Two audio frames between the new keyframe and the frame after it: the
/// new run's part is open from its keyframe, so neither is lost.
#[test]
fn audio_between_the_new_keyframe_and_its_next_frame_is_kept() {
    let mut events = video_with_opus();
    let find_idr = |events: &[Event]| {
        events
            .iter()
            .position(|e| matches!(e, Event::Video(dts, _, au) if au.idr && *dts == CHANGE))
            .expect("the change")
    };
    // The packet stamped just before the keyframe arrives just after it,
    // so two packets fall between the keyframe and the next frame.
    let idr = find_idr(&events);
    let before = events[..idr]
        .iter()
        .rposition(|e| matches!(e, Event::Opus(..)))
        .expect("a packet before the change");
    let packet = events.remove(before);
    events.insert(idr, packet);
    let idr = find_idr(&events);
    let next = idr
        + events[idr + 1..]
            .iter()
            .position(|e| matches!(e, Event::Video(..)))
            .expect("a frame after it")
        + 1;
    let between = events[idr + 1..next]
        .iter()
        .filter(|e| matches!(e, Event::Opus(..)))
        .count();
    assert!(between >= 2, "{between} packets in the window");
    let mut es = EsIngest::new(config());
    es.opus_config(OpusConfig::STEREO).expect("stereo");
    let mut watch = Watch::default();
    feed(&mut es, &events, &mut watch);
    finish(&mut es, &mut watch);
    assert_all_out(&es, &events, "audio after the new keyframe");
}

/// A reconnect whose old connection ends with audio further past its last
/// video than the open part and one more part can hold: what does not fit
/// is dropped, and said so.
#[test]
fn a_reconnect_with_audio_past_the_part_room_reports_the_loss() {
    let first: Vec<Event> = events()
        .into_iter()
        .filter(|e| match e {
            // Video stops 800 ms before the change; audio carries on to it.
            Event::Video(dts, ..) => *dts < CHANGE - 72_000,
            other => other.at() < CHANGE,
        })
        .collect();
    let mut es = aac_ingest();
    let mut watch = Watch::default();
    feed(&mut es, &first, &mut watch);
    let mut held = es.take_muxer().expect("muxer");
    let up = held.interrupt(NOW);
    assert!(up.media_loss, "the audio past the part's room is reported");
}

fn video_with_opus() -> Vec<Event> {
    let mut events: Vec<Event> = events()
        .into_iter()
        .filter(|e| matches!(e, Event::Video(..)))
        .collect();
    let first = events.first().map_or(0, Event::at);
    let last = events.last().map_or(0, Event::at);
    events.extend(opus_events(first, last));
    events.sort_by_key(Event::at);
    events
}

/// WHIP's shape: video with Opus, through the codec epoch change.
#[test]
fn an_epoch_change_keeps_every_video_and_opus_frame() {
    let events = video_with_opus();
    let mut es = EsIngest::new(config());
    es.opus_config(OpusConfig::STEREO).expect("stereo");
    let mut watch = Watch::default();
    let up = feed(&mut es, &events, &mut watch);
    assert!(up.restarted);
    finish(&mut es, &mut watch);
    assert_all_out(&es, &events, "video and Opus");
}

/// Audio-only Opus, re-anchored as the WHIP server does on an arrival-time
/// jump: an interrupt, then packets 500 ms later on the sender's clock.
#[test]
fn an_audio_only_opus_reanchor_keeps_every_packet() {
    let mut events = opus_events(0, 90_000);
    events.extend(opus_events(90_000 + 45_000, 2 * 90_000 + 45_000));
    let mut es = EsIngest::new(config());
    es.opus_config(OpusConfig::STEREO).expect("stereo");
    es.declare_tracks(TrackSet::AudioOnly, NOW)
        .expect("audio only");
    let mut watch = Watch::default();
    let half = events.len() / 2;
    feed(&mut es, &events[..half], &mut watch);
    finish(&mut es, &mut watch);
    feed(&mut es, &events[half..], &mut watch);
    finish(&mut es, &mut watch);
    let m = es.muxer().expect("muxer");
    let audio: Vec<Vec<u8>> = events
        .iter()
        .filter_map(|e| match e {
            Event::Opus(_, p) => Some(p.clone()),
            _ => None,
        })
        .collect();
    assert_eq!(
        track_samples(m, AUDIO_TRACK).len(),
        audio.len(),
        "Opus packets"
    );
    assert_eq!(track_samples(m, AUDIO_TRACK), audio);
}
