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
    let (before, after): (Vec<&(bool, i64, i64, i64)>, Vec<_>) = samples.iter().partition(|s| !s.0);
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
                    samples * 100_000 >= 85 * u64::from(rate) * m.part_target().as_millis() as u64,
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
                    <= m.timing.expect("timing").target + 3 * AAC_FRAME * 90_000 / i64::from(rate)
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
    let mut m = Muxer::new(MuxerConfig::default(), video(), Some(aac())).with_retention_pool(pool);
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
            let (start, len, _) = track_run(segment.parts.last().expect("picture"), AUDIO_TRACK)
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
    fmp4::rebase_part_for_file_timed(&tail.data, Some(44_100), &mut None).expect("recordable tail");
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
