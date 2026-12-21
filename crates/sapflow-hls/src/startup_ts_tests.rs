//! Generated startup quality and resource-policy regressions; no sockets.
use super::*;
use mp4_atom::Decode;
use std::time::Duration;

const FIXTURE: &[u8] = include_bytes!("../tests/fixtures/testsrc-3s.ts");
const NOW: SystemTime = SystemTime::UNIX_EPOCH;

fn source_frames(fixture: &[u8]) -> Vec<(i64, i64, Vec<u8>)> {
    let mut frames = Vec::new();
    tests_support::elementary(fixture, |event| {
        if let tests_support::Es::Video { dts, pts, annexb } = event {
            frames.push((dts, pts, annexb));
        }
    });
    assert!(frames.len() > 3);
    assert!(codec::access_unit(&frames[0].2).idr);
    frames
}

fn frames() -> Vec<(i64, i64, Vec<u8>)> {
    source_frames(FIXTURE)
}

fn aac_config() -> AacConfig {
    let mut config = None;
    tests_support::elementary(FIXTURE, |event| {
        if let tests_support::Es::Audio { config: aac, .. } = event {
            config.get_or_insert(aac);
        }
    });
    config.expect("fixture AAC")
}

fn declared() -> TsIngest {
    let mut ts = TsIngest::new(MuxerConfig::default());
    ts.es
        .declare_tracks(TrackSet::AudioVideo, NOW)
        .expect("A/V declaration");
    ts
}

fn frame(ts: &mut TsIngest, n: usize, now: SystemTime) -> Result<(), IngestError> {
    let frames = frames();
    let (dts, pts, annexb) = &frames[n];
    ts.on_video(*pts as u64, Some(*dts as u64), annexb, now)
}

fn retained(ts: &TsIngest) -> usize {
    ts.startup_bytes
        + ts.es.sps.as_ref().map_or(0, Vec::capacity)
        + ts.es.pps.as_ref().map_or(0, Vec::capacity)
}

fn released(ts: &TsIngest) {
    assert!(ts.startup.is_empty());
    assert_eq!(ts.startup_bytes, 0);
    assert!(ts.es.sps.is_none() && ts.es.pps.is_none());
    assert!(ts.pes.is_none(), "refusal releases pending PES too");
    assert!(ts.input.lock().expect("input").buf.is_empty());
    assert!(ts.muxer().is_none(), "no provisional video-only init");
}

fn discarded_startup(ts: &TsIngest) {
    assert!(ts.startup.is_empty());
    assert_eq!(ts.startup_bytes, 0);
    assert!(retained(ts) <= ts.startup_limits.bytes);
    assert!(ts.startup_error.is_none() && ts.waiting_keyframe);
    assert!(ts.pes.is_some(), "transport/PES parser remains recoverable");
    assert!(!ts.input.lock().expect("input").limit_exceeded);
    assert!(ts.pending.media_loss);
    assert!(ts.muxer().is_none(), "no provisional init");
}

fn video_samples(ts: &TsIngest) -> Vec<Vec<u8>> {
    let muxer = ts.muxer().expect("A/V muxer");
    let mut output = Vec::new();
    for id in 0..muxer.next_part_id() {
        let crate::PartLookup::Found(part) = muxer.part(id) else {
            continue;
        };
        let moof = mp4_atom::Moof::decode(&mut part.data.as_ref()).expect("actual fragment");
        for track in moof.traf.iter().filter(|track| track.tfhd.track_id == 1) {
            for run in &track.trun {
                let mut offset = run.data_offset.expect("offset") as usize;
                for entry in run.samples.iter() {
                    let end = offset + entry.size.expect("size") as usize;
                    output.push(part.data[offset..end].to_vec());
                    offset = end;
                }
            }
        }
    }
    output
}

#[test]
fn generated_av_preserves_the_first_idr_and_entire_known_duration_prefix() {
    let expected: Vec<_> = frames()
        .iter()
        .map(|(_, _, data)| codec::access_unit(data).data)
        .collect();
    for chunk in [188, 1000, 1316] {
        let mut ts = TsIngest::new(MuxerConfig::default());
        let mut held = false;
        for bytes in FIXTURE.chunks(chunk) {
            ts.push(bytes, NOW).expect("complete generated TS");
            held |= !ts.startup.is_empty();
            assert!(ts.startup.len() <= 64);
            if !ts.startup.is_empty() {
                assert!(retained(&ts) <= 1024 * 1024);
                if ts.waiting_for_startup_audio() {
                    assert!(
                        ts.muxer().is_none(),
                        "AAC is required before A/V initialization"
                    );
                } else {
                    let muxer = ts
                        .muxer()
                        .expect("AAC-known catch-up has authoritative config");
                    assert_eq!(muxer.tracks(), TrackSet::AudioVideo);
                    assert!(muxer.audio().is_some());
                }
            }
        }
        if chunk == 188 {
            assert!(held, "fixture must exercise IDR-before-AAC ordering");
        }
        assert!(!ts.finish(NOW).expect("normal terminal policy").media_loss);
        // The unbounded final video PES is still excluded. The muxer's held
        // AU is not: the terminal interrupt writes it, with the duration of
        // the frame before it.
        assert_eq!(
            video_samples(&ts).as_slice(),
            &expected[..expected.len() - 1],
            "chunk={chunk}"
        );
        assert_eq!(ts.dropped_packets(), 0);
        assert_eq!(ts.muxer().expect("muxer").tracks(), TrackSet::AudioVideo);
        assert!(ts.startup.is_empty());
        assert_eq!(ts.startup_bytes, 0);
    }
}

#[test]
fn startup_count_and_owned_capacity_bounds_discard_and_release() {
    let mut count = declared();
    count.startup_limits.aus = 2;
    frame(&mut count, 0, NOW).expect("first IDR");
    frame(&mut count, 1, NOW).expect("second AU at count bound");
    assert_eq!(count.startup.len(), 2);
    frame(&mut count, 2, NOW).expect("optional prefix count overflow is recoverable");
    discarded_startup(&count);
    count.push(&[], NOW).expect("transport remains open");

    let mut bytes = declared();
    frame(&mut bytes, 0, NOW).expect("first IDR");
    let second = codec::access_unit(&frames()[1].2).data.capacity();
    bytes.startup_limits.bytes = retained(&bytes) + second;
    frame(&mut bytes, 1, NOW).expect("exact byte bound");
    assert_eq!(retained(&bytes), bytes.startup_limits.bytes);
    frame(&mut bytes, 2, NOW).expect("optional prefix byte overflow is recoverable");
    discarded_startup(&bytes);

    let mut parameters = declared();
    parameters.startup_limits.bytes = 8;
    let metadata = codec::AccessUnit {
        sps: Some(Vec::with_capacity(9)),
        ..Default::default()
    };
    parameters
        .startup_video(0, 0, metadata, NOW)
        .expect("oversized optional parameters are discarded");
    discarded_startup(&parameters);
    assert!(parameters.es.sps.is_none() && parameters.es.pps.is_none());
}

#[test]
fn startup_media_span_has_an_exact_bound() {
    let source = frames();
    let mut span = declared();
    span.startup_limits.ticks = source[1].0 - source[0].0;
    frame(&mut span, 0, NOW).expect("IDR");
    frame(&mut span, 1, NOW).expect("exact media span");
    frame(&mut span, 2, NOW).expect("optional prefix span overflow is recoverable");
    discarded_startup(&span);
}

#[test]
fn civil_clock_adjustments_do_not_refuse_valid_queued_startup() {
    let first_wall = NOW + Duration::from_secs(3600);
    let mut ts = declared();
    frame(&mut ts, 0, first_wall).expect("held first IDR");
    ts.push(&[], NOW)
        .expect("backwards civil clock is not admission policy");
    ts.push(&[], NOW + Duration::from_secs(7200))
        .expect("forwards civil clock is not admission policy");
    assert_eq!(ts.startup.front().expect("held IDR").now, first_wall);
    frame(&mut ts, 1, NOW).expect("next AU with earlier wall association");
    let mut config = None;
    tests_support::elementary(FIXTURE, |event| {
        if let tests_support::Es::Audio { config: aac, .. } = event {
            config.get_or_insert(aac);
        }
    });
    ts.startup_audio(config.expect("fixture AAC"))
        .expect("valid AAC prepares the first IDR");
    ts.release_startup_video()
        .expect("replay after AAC admission");
    assert_eq!(ts.es.origin, Some(frames()[0].0));
    assert!(ts.startup.is_empty());
    assert_eq!(ts.startup_bytes, 0);
    assert!(ts.startup_error.is_none());
    assert_eq!(ts.muxer().expect("A/V init").tracks(), TrackSet::AudioVideo);
}

#[test]
fn preinit_video_configuration_change_replaces_the_held_gop() {
    // Both clips are existing generated test patterns. A new encoder config
    // before the first A/V init must not disconnect an otherwise valid input.
    let replacement = source_frames(include_bytes!("../tests/fixtures/transport-loss-6s.ts"));
    let first = codec::access_unit(&replacement[0].2);
    let video = H264Config::new(
        first.sps.as_ref().expect("new SPS"),
        first.pps.as_ref().expect("new PPS"),
    )
    .expect("supported replacement config");
    let expected_first = first.data.clone();
    let mut ts = declared();
    frame(&mut ts, 0, NOW).expect("old IDR");
    frame(&mut ts, 1, NOW).expect("old following AU");
    assert_ne!(ts.es.sps.as_ref(), first.sps.as_ref());
    ts.startup_video(replacement[0].0, replacement[0].1, first, NOW)
        .expect("new IDR starts a bounded replacement GOP");
    assert_eq!(ts.startup.len(), 1);
    assert_eq!(ts.startup.front().expect("new IDR").au.data, expected_first);
    assert_eq!(ts.startup.front().expect("new IDR").dts, replacement[0].0);
    assert!(!ts.waiting_keyframe, "following AUs must still be retained");
    ts.on_video(
        replacement[1].1 as u64,
        Some(replacement[1].0 as u64),
        &replacement[1].2,
        NOW,
    )
    .expect("new GOP continuation");
    assert_eq!(ts.startup.len(), 2);
    assert!(retained(&ts) <= ts.startup_limits.bytes);
    assert!(ts.pending.media_loss, "discarded held GOP is visible loss");
    assert!(ts.startup_error.is_none() && ts.muxer().is_none());
    ts.startup_audio(aac_config())
        .expect("authoritative A/V init");
    ts.release_startup_video()
        .expect("replay after AAC admission");
    assert_eq!(ts.es.origin, Some(replacement[0].0));
    assert_eq!(ts.muxer().expect("new init").video(), Some(&video));
    assert_eq!(ts.muxer().expect("A/V init").tracks(), TrackSet::AudioVideo);
    assert!(ts.startup.is_empty());
    assert_eq!(ts.startup_bytes, 0);
}

#[test]
fn non_idr_configuration_change_waits_for_a_fresh_idr_and_keeps_limits() {
    let replacement = source_frames(include_bytes!("../tests/fixtures/transport-loss-6s.ts"));
    let parameters = codec::access_unit(&replacement[0].2);
    let mut non_idr = codec::access_unit(&replacement[1].2);
    assert!(!non_idr.idr);
    non_idr.sps = parameters.sps;
    non_idr.pps = parameters.pps;
    let mut ts = declared();
    ts.startup_limits.aus = 1;
    frame(&mut ts, 0, NOW).expect("old held IDR");
    ts.startup_video(replacement[1].0, replacement[1].1, non_idr, NOW)
        .expect("new parameters without an IDR do not disconnect");
    assert!(ts.startup.is_empty() && ts.waiting_keyframe);
    assert_eq!(ts.startup_bytes, 0);
    assert!(ts.muxer().is_none() && ts.pending.media_loss);
    assert!(retained(&ts) <= ts.startup_limits.bytes);
    ts.on_video(
        replacement[2].1 as u64,
        Some(replacement[2].0 as u64),
        &replacement[2].2,
        NOW,
    )
    .expect("intervening non-IDR is ignored");
    assert!(ts.startup.is_empty());
    ts.startup_video(
        replacement[0].0,
        replacement[0].1,
        codec::access_unit(&replacement[0].2),
        NOW,
    )
    .expect("fresh matching IDR can restart");
    assert_eq!(ts.startup.len(), 1);
    ts.startup_video(
        replacement[1].0,
        replacement[1].1,
        codec::access_unit(&replacement[1].2),
        NOW,
    )
    .expect("count bound still drops the optional GOP after a config restart");
    discarded_startup(&ts);
    ts.push(&[], NOW)
        .expect("transport still accepts valid input");
}

#[test]
fn unsupported_startup_aac_still_refuses_permanently() {
    let mut audio = declared();
    frame(&mut audio, 0, NOW).expect("IDR");
    let mut config = aac_config();
    config.object_type = 1;
    assert_eq!(audio.startup_audio(config), Err(IngestError::InvalidAudio));
    released(&audio);
    assert_eq!(audio.push(&[], NOW), Err(IngestError::InvalidAudio));
}

fn startup_video_packet(pes_start: bool) -> usize {
    let mut reader = TsPacketReader::new(FIXTURE);
    let video = loop {
        let packet = reader.read_ts_packet().expect("fixture TS").expect("PMT");
        if let Some(TsPayload::Pmt(pmt)) = packet.payload
            && let Some(video) = pmt
                .es_info
                .iter()
                .find(|es| es.stream_type == StreamType::H264)
        {
            break video.elementary_pid.as_u16();
        }
    };
    let mut probe = TsIngest::new(MuxerConfig::default());
    for (index, packet) in FIXTURE.chunks_exact(TS_SIZE).enumerate() {
        let pid = u16::from(packet[1] & 0x1f) << 8 | u16::from(packet[2]);
        if !probe.startup.is_empty()
            && pid == video
            && packet[3] & 0x10 != 0
            && (packet[1] & 0x40 != 0) == pes_start
        {
            assert!(probe.es.known_audio().is_none());
            return index;
        }
        probe.push(packet, NOW).expect("intact startup probe");
    }
    panic!("fixture must exercise a held GOP before AAC");
}

fn recovery_matches_the_generated_suffix(damaged: &[u8]) {
    let source = frames();
    let recovery = source
        .iter()
        .enumerate()
        .skip(1)
        .find(|(_, frame)| codec::access_unit(&frame.2).idr)
        .map(|(index, _)| index)
        .expect("fixture has a later intact IDR");
    let expected: Vec<_> = source
        .iter()
        .map(|(_, _, annexb)| codec::access_unit(annexb).data)
        .collect();
    for chunk in [188, 1000, 1316] {
        let mut ts = TsIngest::new(MuxerConfig::default());
        let mut visible_loss = false;
        for bytes in damaged.chunks(chunk) {
            visible_loss |= ts
                .push(bytes, NOW)
                .expect("recover without reconnect")
                .media_loss;
            assert!(ts.startup.len() <= ts.startup_limits.aus);
            if !ts.startup.is_empty() {
                assert!(retained(&ts) <= ts.startup_limits.bytes);
                if ts.waiting_for_startup_audio() {
                    assert!(ts.muxer().is_none(), "no provisional A/V init");
                } else {
                    let muxer = ts.muxer().expect("AAC-known catch-up");
                    assert_eq!(muxer.tracks(), TrackSet::AudioVideo);
                    assert!(muxer.audio().is_some());
                }
            }
            assert!(ts.startup_error.is_none());
            assert!(!ts.input.lock().expect("private input").limit_exceeded);
        }
        assert!(
            visible_loss,
            "discarded startup GOP is visible in push update"
        );
        assert!(ts.finish(NOW).expect("valid surviving input").media_loss);
        let actual = video_samples(&ts);
        assert!(!actual.is_empty(), "useful media recovers");
        // Compare bytes and order with the SAME generated input, including
        // every AU after the next clean IDR. The unbounded final PES and
        // the truncated-PES refusal stay excluded; the held AU is written
        // by the terminal interrupt.
        assert_eq!(
            actual.as_slice(),
            &expected[recovery..expected.len() - 1],
            "chunk={chunk}"
        );
        assert!(ts.dropped_packets() > 0);
        assert_eq!(
            ts.muxer().expect("recovered init").tracks(),
            TrackSet::AudioVideo
        );
        assert!(ts.startup.is_empty());
        assert_eq!(ts.startup_bytes, 0);
    }
}

#[test]
fn one_startup_continuity_gap_recovers_the_exact_remaining_generated_aus() {
    let lost = startup_video_packet(false);
    // Removing one continuation introduces one continuity gap. Every later
    // byte is original; do not mutate one counter and accidentally add a
    // second gap when the original counter sequence resumes.
    let damaged: Vec<_> = FIXTURE
        .chunks_exact(TS_SIZE)
        .enumerate()
        .filter(|(index, _)| *index != lost)
        .flat_map(|(_, packet)| packet.iter().copied())
        .collect();
    recovery_matches_the_generated_suffix(&damaged);
}

#[test]
fn malformed_startup_pes_recovers_the_exact_remaining_generated_aus() {
    let rejected = startup_video_packet(true);
    let mut damaged = FIXTURE.to_vec();
    let packet = &mut damaged[rejected * TS_SIZE..(rejected + 1) * TS_SIZE];
    let payload = 4 + if packet[3] & 0x20 != 0 {
        1 + usize::from(packet[4])
    } else {
        0
    };
    assert_eq!(&packet[payload..payload + 3], &[0, 0, 1]);
    packet[payload] = 0xff; // Reject this PES header, never publish its payload.
    recovery_matches_the_generated_suffix(&damaged);
}

#[test]
fn missing_aac_terminal_input_and_owner_drop_release_startup() {
    let mut ts = declared();
    frame(&mut ts, 0, NOW).expect("IDR");
    assert!(retained(&ts) > 0);
    assert_eq!(ts.finish(NOW), Err(IngestError::InvalidTracks));
    released(&ts);
    assert_eq!(ts.finish(NOW), Ok(Update::default()));
    assert_eq!(ts.push(&[], NOW), Err(IngestError::InputFinished));

    let mut dropped = declared();
    frame(&mut dropped, 0, NOW).expect("IDR");
    let private_parser_owner = Arc::downgrade(&dropped.input);
    drop(dropped);
    assert!(
        private_parser_owner.upgrade().is_none(),
        "no private reader owner cycle"
    );
}

fn av_tables() -> Vec<u8> {
    use mpeg2ts::ts::{TsPacketWriter, WriteTsPacket};
    let mut reader = TsPacketReader::new(FIXTURE);
    let mut wire = Vec::new();
    while let Some(packet) = reader.read_ts_packet().expect("fixture TS") {
        let table = matches!(packet.payload, Some(TsPayload::Pat(_) | TsPayload::Pmt(_)));
        let pmt = matches!(packet.payload, Some(TsPayload::Pmt(_)));
        if table {
            TsPacketWriter::new(&mut wire)
                .write_ts_packet(&packet)
                .expect("table");
        }
        if pmt {
            break;
        }
    }
    wire
}

#[test]
fn authoritative_av_tables_alone_do_not_finish_as_a_valid_startup() {
    let mut ts = TsIngest::new(MuxerConfig::default());
    ts.push(&av_tables(), NOW).expect("authoritative tables");
    assert_eq!(ts.finish(NOW), Err(IngestError::InvalidTracks));
    released(&ts);
}

#[test]
fn av_tables_do_not_mask_the_existing_resource_failed_finish_contract() {
    let mut ts = TsIngest::new(MuxerConfig::default());
    ts.push(&av_tables(), NOW).expect("authoritative tables");
    // The existing PES-limit tests exercise real oversized allocations. Here
    // inject their exact terminal failure state to isolate the new A/V
    // readiness guard without another multi-megabyte test allocation.
    {
        let mut input = ts.input.lock().expect("private input");
        input.limit_exceeded = true;
        input.dropped += 1;
    }
    ts.release_failed_input();
    assert!(
        ts.finish(NOW)
            .expect("resource-failed prefix still seals")
            .media_loss
    );
    assert_eq!(ts.finish(NOW), Ok(Update::default()));
    assert_eq!(ts.push(&[], NOW), Err(IngestError::InputFinished));
    assert!(ts.muxer().is_none());
}

// Additive v5 regressions. These compile against v4 for independent red proof.
fn v5_audio_block(frames: usize) -> Vec<u8> {
    let fixture = include_bytes!("../tests/fixtures/transport-loss-6s.ts");
    let mut reader = PesPacketReader::new(TsPacketReader::new(&fixture[..]));
    let mut output = Vec::new();
    let mut count = 0;
    while let Some(pes) = reader.read_pes_packet().expect("generated PES") {
        if !(0xc0..=0xdf).contains(&pes.header.stream_id.as_u8()) {
            continue;
        }
        let mut data = pes.data.as_slice();
        while !data.is_empty() {
            let header = adts_reader::AdtsHeader::from_bytes(data).expect("generated ADTS");
            let bytes = usize::from(header.frame_length());
            output.extend_from_slice(&data[..bytes]);
            count += 1;
            if count == frames {
                return output;
            }
            data = &data[bytes..];
        }
    }
    panic!("fixture contains the requested generated audio prefix");
}

fn v5_budget_recovery(kind: &str) {
    let source = frames();
    let mut ts = declared();
    frame(&mut ts, 0, NOW).expect("first held IDR");
    match kind {
        "count" => ts.startup_limits.aus = 1,
        "bytes" => {
            ts.startup_limits.bytes =
                retained(&ts) + codec::access_unit(&source[1].2).data.capacity() - 1;
        }
        "span" => ts.startup_limits.ticks = source[1].0 - source[0].0 - 1,
        _ => panic!("unknown injected budget"),
    }
    frame(&mut ts, 1, NOW).expect("late AAC budget discards only the optional held GOP");
    assert!(ts.startup.is_empty() && ts.waiting_keyframe);
    assert_eq!(ts.startup_bytes, 0);
    assert!(retained(&ts) <= ts.startup_limits.bytes);
    assert!(ts.pending.media_loss && ts.startup_error.is_none());
    assert!(!ts.input.lock().expect("private input").limit_exceeded);
    ts.push(&[], NOW).expect("transport input remains open");

    // Repeating a complete generated IDR at a later timestamp is a valid
    // encoder restart; the injected budget still applies unchanged.
    let dts = source[0].0 + 90_000;
    ts.on_video(
        (source[0].1 + 90_000) as u64,
        Some(dts as u64),
        &source[0].2,
        NOW,
    )
    .expect("fresh IDR is recoverable");
    assert_eq!(ts.startup.len(), 1);
    assert!(retained(&ts) <= ts.startup_limits.bytes);
    ts.on_audio(dts as u64, &v5_audio_block(16), NOW)
        .expect("late valid AAC starts the authoritative A/V presentation");
    assert_eq!(ts.es.origin, Some(dts));
    assert!(ts.startup.is_empty() && ts.startup_error.is_none());
    for (at, pts, data) in source.iter().skip(1) {
        ts.on_video(
            (*pts + 90_000) as u64,
            Some((*at + 90_000) as u64),
            data,
            NOW,
        )
        .expect("remaining valid generated AUs");
    }
    assert!(ts.muxer().expect("recovered A/V init").has_content());
    assert_eq!(ts.muxer().expect("A/V").tracks(), TrackSet::AudioVideo);
    assert_eq!(
        video_samples(&ts).first(),
        Some(&codec::access_unit(&source[0].2).data)
    );
}

#[test]
fn v5_startup_count_budget_overflow_recovers_without_disconnect() {
    v5_budget_recovery("count");
}

#[test]
fn v5_startup_byte_budget_overflow_recovers_without_disconnect() {
    v5_budget_recovery("bytes");
}

#[test]
fn v5_startup_span_budget_overflow_recovers_without_disconnect() {
    v5_budget_recovery("span");
}

#[test]
fn v5_parameter_capacity_budget_releases_and_recovers() {
    let mut ts = declared();
    ts.startup_limits.bytes = 8;
    let metadata = codec::AccessUnit {
        sps: Some(Vec::with_capacity(9)),
        ..Default::default()
    };
    ts.startup_video(0, 0, metadata, NOW)
        .expect("oversized optional metadata is discarded");
    assert!(ts.startup.is_empty() && ts.es.sps.is_none() && ts.es.pps.is_none());
    assert!(ts.pending.media_loss && ts.startup_error.is_none());
    assert!(ts.pes.is_some());
    ts.push(&[], NOW).expect("transport remains open");
    ts.startup_limits = StartupLimits::default();
    frame(&mut ts, 0, NOW).expect("new bounded IDR/config");
    let at = frames()[0].0;
    ts.on_audio(at as u64, &v5_audio_block(16), NOW)
        .expect("new supported A/V config");
    assert!(ts.muxer().is_some() && ts.startup.is_empty());
}

fn v5_fragment_samples(ts: &TsIngest, track_id: u32) -> Vec<(u64, Vec<u8>)> {
    fragment_samples_with_lead(ts, track_id, 0)
}

fn fragment_samples_with_lead(ts: &TsIngest, track_id: u32, lead: u64) -> Vec<(u64, Vec<u8>)> {
    let muxer = ts.muxer().expect("known A/V muxer");
    let mut samples = Vec::new();
    for id in 0..muxer.next_part_id() {
        let crate::PartLookup::Found(part) = muxer.part(id) else {
            panic!("all generated startup parts retained");
        };
        let moof = mp4_atom::Moof::decode(&mut part.data.as_ref()).expect("actual fragment");
        let video = moof
            .traf
            .iter()
            .find(|t| t.tfhd.track_id == 1)
            .expect("video track");
        let start = video
            .tfdt
            .as_ref()
            .expect("video tfdt")
            .base_media_decode_time;
        let end = start
            + video
                .trun
                .iter()
                .flat_map(|r| r.samples.iter())
                .map(|e| u64::from(e.duration.expect("video duration")))
                .sum::<u64>();
        let track = moof
            .traf
            .iter()
            .find(|t| t.tfhd.track_id == track_id)
            .expect("A/V track");
        let mut at = track
            .tfdt
            .as_ref()
            .expect("track tfdt")
            .base_media_decode_time;
        for run in &track.trun {
            let mut offset = run.data_offset.expect("actual payload offset") as usize;
            for entry in run.samples.iter() {
                let bytes = entry.size.expect("actual payload length") as usize;
                if track_id == 2 {
                    let ticks = at * 90_000 / 48_000;
                    let first = if id == 0 && lead != 0 {
                        assert_eq!(start, lead, "exact video start following the audio lead");
                        0
                    } else {
                        start
                    };
                    assert!(
                        ticks >= first && ticks < end,
                        "audio must belong to its actual video part, part={id} audio={ticks} video={start}..{end}"
                    );
                }
                samples.push((at, part.data[offset..offset + bytes].to_vec()));
                offset += bytes;
                at += u64::from(entry.duration.expect("actual sample duration"));
            }
        }
    }
    samples
}

#[test]
fn v5_exact_bound_late_aac_payloads_keep_their_part_and_timeline() {
    let source = source_frames(include_bytes!("../tests/fixtures/transport-loss-6s.ts"));
    let first_dts = source[0].0;
    let last = source
        .iter()
        .position(|f| f.0 - first_dts == 90_000)
        .expect("one-second generated boundary");
    assert!(codec::access_unit(&source[last].2).idr);
    let audio = v5_audio_block(60);
    let decoded = codec::adts_frames(&audio);
    assert_eq!(decoded.len(), 60);
    assert!(decoded.iter().all(|(c, _)| c.sample_rate == 48_000));
    for offset in [-1920i64, 0, 1920] {
        let mut ts = declared();
        for (dts, pts, data) in &source[..=last] {
            ts.on_video(*pts as u64, Some(*dts as u64), data, NOW)
                .expect("exact-bound video");
        }
        assert_eq!(ts.startup.len(), last + 1);
        assert!(retained(&ts) <= ts.startup_limits.bytes);
        assert!(ts.muxer().is_none(), "AAC before immutable init");
        ts.on_audio((first_dts + offset) as u64, &audio, NOW)
            .expect("late complete AAC batch");
        let muxer = ts.muxer().expect("A/V init");
        assert!(
            muxer.has_content(),
            "only replayed known video durations close a segment"
        );
        assert_eq!(muxer.tracks(), TrackSet::AudioVideo);
        let expected_video: Vec<_> = source[..last]
            .iter()
            .map(|(dts, _, data)| ((*dts - first_dts) as u64, codec::access_unit(data).data))
            .collect();
        assert_eq!(
            v5_fragment_samples(&ts, 1),
            expected_video,
            "original video bytes/DTS"
        );
        let expected_audio: Vec<_> = decoded
            .iter()
            .enumerate()
            .filter_map(|(index, (_, payload))| {
                let ticks = offset + index as i64 * 1920;
                if (0..90_000).contains(&ticks) {
                    Some(((ticks * 48_000 / 90_000) as u64, payload.to_vec()))
                } else {
                    None
                }
            })
            .collect();
        assert!(!expected_audio.is_empty());
        assert_eq!(
            v5_fragment_samples(&ts, 2),
            expected_audio,
            "exact generated AAC payloads/tfdt; before-IDR audio remains dropped, offset={offset}"
        );
    }
}

#[test]
fn v5_aac_before_second_video_au_cannot_publish_unknown_video_duration() {
    let source = frames();
    let mut ts = declared();
    frame(&mut ts, 0, NOW).expect("one real IDR");
    ts.on_audio(source[0].0 as u64, &v5_audio_block(16), NOW)
        .expect("supported AAC");
    let muxer = ts.muxer().expect("known A/V config");
    assert!(!muxer.has_content());
    assert_eq!(muxer.next_part_id(), 0);
    ts.finish(NOW).expect("EOF without a second AU");
    assert!(
        video_samples(&ts).is_empty(),
        "no guessed duration or AAC-only fragment"
    );
    assert_eq!(ts.muxer().expect("A/V config").next_part_id(), 0);
    assert!(!ts.muxer().expect("A/V config").has_content());
}

// Further additive witnesses against the frozen v5 implementation.
fn v6_audio_timeline(ts: &TsIngest) -> Vec<(u64, Vec<u8>)> {
    let muxer = ts.muxer().expect("known A/V presentation");
    let mut samples = Vec::new();
    for id in 0..muxer.next_part_id() {
        let crate::PartLookup::Found(part) = muxer.part(id) else {
            panic!("all generated parts retained");
        };
        let moof = mp4_atom::Moof::decode(&mut part.data.as_ref()).expect("actual fragment");
        let video = moof
            .traf
            .iter()
            .find(|t| t.tfhd.track_id == 1)
            .expect("video track");
        let start = video
            .tfdt
            .as_ref()
            .expect("video tfdt")
            .base_media_decode_time;
        let end = start
            + video
                .trun
                .iter()
                .flat_map(|r| r.samples.iter())
                .map(|e| u64::from(e.duration.expect("video duration")))
                .sum::<u64>();
        let Some(track) = moof.traf.iter().find(|t| t.tfhd.track_id == 2) else {
            continue; // The final exact-payload comparison detects any omission.
        };
        let mut at = track
            .tfdt
            .as_ref()
            .expect("AAC tfdt")
            .base_media_decode_time;
        for run in &track.trun {
            let mut offset = run.data_offset.expect("actual AAC offset") as usize;
            for entry in run.samples.iter() {
                let bytes = entry.size.expect("actual AAC length") as usize;
                let ticks = at * 90_000 / 48_000;
                assert!(
                    ticks >= start && ticks < end,
                    "late AAC is in the wrong actual video part: part={id} audio={ticks} video={start}..{end}"
                );
                samples.push((at, part.data[offset..offset + bytes].to_vec()));
                offset += bytes;
                at += u64::from(entry.duration.expect("actual AAC duration"));
            }
        }
    }
    samples
}

#[test]
fn v6_short_first_aac_then_catchup_never_misplaces_payloads() {
    let source = source_frames(include_bytes!("../tests/fixtures/transport-loss-6s.ts"));
    let initial = source[0].0;
    let last = source
        .iter()
        .position(|f| f.0 - initial == 90_000)
        .expect("generated one-second IDR");
    assert!(codec::access_unit(&source[last].2).idr);
    let first = v5_audio_block(16);
    let full = v5_audio_block(60);
    assert!(full.starts_with(&first));
    let mut ts = declared();
    for (dts, pts, data) in &source[..=last] {
        ts.on_video(*pts as u64, Some(*dts as u64), data, NOW)
            .expect("held valid one-second video");
    }
    ts.on_audio(initial as u64, &first, NOW)
        .expect("first short valid AAC PES");
    let mut discarded = ts.pending.media_loss;
    ts.on_audio((initial + 16 * 1920) as u64, &full[first.len()..], NOW)
        .expect("subsequent catch-up AAC PES");
    discarded |= ts.pending.media_loss;
    for (dts, pts, data) in &source[last + 1..=last + 6] {
        ts.on_video(*pts as u64, Some(*dts as u64), data, NOW)
            .expect("following valid video");
    }
    let origin = if ts.es.origin.is_none() {
        // An explicit bounded GOP-discard/fresh-IDR policy is permitted.
        assert!(discarded && ts.waiting_keyframe && ts.startup.is_empty());
        assert!(ts.startup_error.is_none());
        assert!(
            ts.muxer()
                .is_none_or(|m| !m.has_content() && m.next_part_id() == 0),
            "discard must not leave a servable wrong-timeline prefix"
        );
        let recovery = source
            .iter()
            .enumerate()
            .skip(last + 7)
            .find(|(_, f)| codec::access_unit(&f.2).idr)
            .map(|(i, _)| i)
            .expect("later generated recovery IDR");
        for (dts, pts, data) in &source[recovery..=recovery + 1] {
            ts.on_video(*pts as u64, Some(*dts as u64), data, NOW)
                .expect("fresh IDR plus real lookahead");
        }
        ts.on_audio(source[recovery].0 as u64, &full, NOW)
            .expect("new aligned AAC prefix");
        for (dts, pts, data) in &source[recovery + 2..=recovery + last + 6] {
            ts.on_video(*pts as u64, Some(*dts as u64), data, NOW)
                .expect("useful recovered source video");
        }
        recovery
    } else {
        0
    };
    let end = origin + last + 6;
    let expected_video: Vec<_> = source[origin..end]
        .iter()
        .map(|(dts, _, data)| {
            (
                (*dts - source[origin].0) as u64,
                codec::access_unit(data).data,
            )
        })
        .collect();
    assert_eq!(
        v5_fragment_samples(&ts, 1),
        expected_video,
        "exact useful video bytes/DTS"
    );
    let stop = source[end].0 - source[origin].0;
    let decoded = codec::adts_frames(&full);
    let expected_audio: Vec<_> = decoded
        .iter()
        .enumerate()
        .filter_map(|(i, (_, payload))| {
            let ticks = i as i64 * 1920;
            if ticks < stop {
                Some(((ticks * 48_000 / 90_000) as u64, payload.to_vec()))
            } else {
                None
            }
        })
        .collect();
    assert!(!expected_audio.is_empty());
    assert_eq!(
        v6_audio_timeline(&ts),
        expected_audio,
        "all known generated AAC payloads belong to their video parts/timestamps"
    );
    assert_eq!(
        ts.muxer().expect("recovered A/V").tracks(),
        TrackSet::AudioVideo
    );
}

#[test]
fn v6_one_idr_continuing_aac_cannot_escape_the_startup_bound() {
    let source = frames();
    let mut ts = declared();
    frame(&mut ts, 0, NOW).expect("one real complete IDR");
    // Exercise fixed audio defaults without a new v5-incompatible field.
    let audio = v5_audio_block(16);
    for batch in 0..64 {
        let pts = source[0].0 + i64::from(batch) * 16 * 1920;
        ts.on_audio(pts as u64, &audio, NOW)
            .expect("valid ongoing AAC without another video AU");
        let (bytes, count, span) = ts
            .muxer()
            .map_or((0, 0, None), Muxer::staged_audio_for_test);
        assert!(
            bytes <= 64 * 1024,
            "unserved startup AAC owns {bytes} logical payload bytes"
        );
        assert!(count <= 64, "unserved startup AAC retains {count} frames");
        assert!(
            span.is_none_or(|ticks| ticks <= 90_000),
            "unserved startup AAC span {span:?} exceeds one second"
        );
        assert!(ts.startup_error.is_none());
        assert!(!ts.input.lock().expect("private input").limit_exceeded);
        assert!(
            ts.muxer()
                .is_none_or(|m| !m.has_content() && m.next_part_id() == 0)
        );
    }
    ts.finish(NOW)
        .expect("terminal release without guessed video duration");
    assert!(
        ts.muxer()
            .is_none_or(|m| !m.has_content() && m.next_part_id() == 0)
    );
}

#[test]
fn v6_backwards_successor_keeps_audio_bounded() {
    let source = frames();
    let mut ts = declared();
    frame(&mut ts, 0, NOW).expect("first generated IDR");
    ts.on_audio(source[0].0 as u64, &v5_audio_block(1), NOW)
        .expect("one real AAC frame establishes the pending frontier");
    assert!(ts.startup_replaying);
    // A complete second AU can still be unusable as duration lookahead.
    // Muxer::push_video returns Ok without accepting a negative relative DTS;
    // that must not silently turn off the bounded one-IDR startup phase.
    ts.on_video(
        (source[0].1 - 3000) as u64,
        Some((source[0].0 - 3000) as u64),
        &source[1].2,
        NOW,
    )
    .expect("out-of-order successor remains bounded");
    let audio = v5_audio_block(16);
    for batch in 0..64 {
        let pts = source[0].0 + 1920 + i64::from(batch) * 16 * 1920;
        ts.on_audio(pts as u64, &audio, NOW)
            .expect("ongoing valid AAC");
        let (bytes, count, span) = ts
            .muxer()
            .map_or((0, 0, None), Muxer::staged_audio_for_test);
        assert!(
            bytes <= 64 * 1024,
            "rejected successor left {bytes} unserved AAC bytes"
        );
        assert!(
            count <= 64,
            "rejected successor left {count} unserved AAC frames"
        );
        assert!(
            span.is_none_or(|ticks| ticks <= 90_000),
            "rejected successor escaped the effective startup span: {span:?}"
        );
        assert!(
            ts.muxer()
                .is_none_or(|m| !m.has_content() && m.next_part_id() == 0)
        );
    }
    ts.finish(NOW)
        .expect("terminal release without invented duration");
}

// Resource enforcement only: valid generated ADTS envelopes with opaque
// hostile AAC payloads. These tests make no codec/decode-validity claim.
fn v6_resource_adts(payload_bytes: usize) -> Vec<u8> {
    let generated = v5_audio_block(1);
    assert_eq!(generated[1] & 1, 1, "no CRC in generated ADTS header");
    let length = 7 + payload_bytes;
    assert!(length <= 8191);
    let mut wire = generated[..7].to_vec();
    wire[3] = (wire[3] & 0xfc) | ((length >> 11) as u8 & 3);
    wire[4] = (length >> 3) as u8;
    wire[5] = (wire[5] & 0x1f) | ((length as u8 & 7) << 5);
    wire.resize(length, 0x5a);
    let parsed = codec::adts_frames(&wire);
    assert_eq!(parsed.len(), 1);
    assert_eq!(parsed[0].1.len(), payload_bytes);
    wire
}

fn v6_audio_refusal_keeps_input_open(ts: &mut TsIngest) {
    assert!(ts.pending.media_loss && ts.waiting_keyframe);
    assert!(!ts.startup_replaying && ts.startup_error.is_none());
    assert!(ts.startup.is_empty() && ts.muxer().is_none());
    assert!(!ts.input.lock().expect("private input").limit_exceeded);
    ts.push(&[], NOW)
        .expect("optional audio refusal is not a transport failure");
}

#[test]
fn v6_hard_aac_byte_refusal_runs_with_count_and_span_below_limits() {
    let source = frames();
    let mut ts = declared();
    frame(&mut ts, 0, NOW).expect("one generated IDR");
    let wire = v6_resource_adts(8184); // Maximum parse-valid ADTS frame payload.
    for count in 1..=8 {
        ts.on_audio(source[0].0 as u64, &wire, NOW)
            .expect("hard byte boundary prefix");
        let (bytes, frames, span) = ts
            .muxer()
            .expect("bounded prepared state")
            .staged_audio_for_test();
        assert_eq!(bytes, count * 8184);
        assert_eq!(frames, count);
        assert_eq!(span, Some(0), "repeated effective timestamp isolates bytes");
    }
    let projection = ts
        .muxer()
        .expect("eight retained frames")
        .startup_audio_projection(0, 8184);
    assert_eq!(projection, (9 * 8184, 9));
    assert!(projection.0 > 64 * 1024 && projection.1 < 64);
    ts.on_audio(source[0].0 as u64, &wire, NOW)
        .expect("byte overflow discards before copying");
    v6_audio_refusal_keeps_input_open(&mut ts);
}

#[test]
fn v6_hard_aac_frame_refusal_runs_with_bytes_and_span_below_limits() {
    let source = frames();
    let mut ts = declared();
    frame(&mut ts, 0, NOW).expect("one generated IDR");
    let wire = v6_resource_adts(1);
    for count in 1..=64 {
        ts.on_audio(source[0].0 as u64, &wire, NOW)
            .expect("hard frame-count boundary prefix");
        let (bytes, frames, span) = ts
            .muxer()
            .expect("bounded prepared state")
            .staged_audio_for_test();
        assert_eq!((bytes, frames, span), (count, count, Some(0)));
    }
    let projection = ts
        .muxer()
        .expect("64 retained frames")
        .startup_audio_projection(0, 1);
    assert_eq!(projection, (65, 65));
    assert!(projection.0 < 64 * 1024 && projection.1 > 64);
    ts.on_audio(source[0].0 as u64, &wire, NOW)
        .expect("frame overflow discards before copying");
    v6_audio_refusal_keeps_input_open(&mut ts);
}

#[test]
fn aac_before_the_first_video_pes_survives_in_wire_order() {
    let source = source_frames(include_bytes!("../tests/fixtures/transport-loss-6s.ts"));
    let base = source[0].0;
    let mut ts = declared().with_audio_lead();
    let audio = v5_audio_block(60);
    let decoded = codec::adts_frames(&audio);
    let first = v5_audio_block(16);
    ts.on_audio((base - 1920) as u64, &first, NOW)
        .expect("AAC first");
    assert!(ts.muxer().is_none());
    for (index, (dts, pts, data)) in source.iter().take(31).enumerate() {
        ts.on_video(*pts as u64, Some(*dts as u64), data, NOW)
            .expect("video");
        if index == 6 {
            ts.on_audio((base + 15 * 1920) as u64, &audio[first.len()..], NOW)
                .expect("remaining AAC");
        }
    }
    let actual = fragment_samples_with_lead(&ts, 2, 1920);
    assert_eq!(actual.len(), 48);
    assert!(!ts.pending.media_loss);
    for (index, (time, bytes)) in actual.iter().enumerate() {
        assert_eq!(*time, index as u64 * 1024);
        assert_eq!(bytes, decoded[index].1);
    }
    assert_eq!(v5_fragment_samples(&ts, 1)[0].0, 1920);
}

#[test]
fn first_aac_is_not_lost_when_the_pes_completes_after_the_idr() {
    let source = source_frames(include_bytes!("../tests/fixtures/transport-loss-6s.ts"));
    let base = source[0].0;
    let mut ts = declared().with_audio_lead();
    for (dts, pts, data) in source.iter().take(12) {
        ts.on_video(*pts as u64, Some(*dts as u64), data, NOW)
            .expect("delayed AAC");
    }
    let audio = v5_audio_block(60);
    ts.on_audio((base - 1920) as u64, &audio, NOW)
        .expect("complete PES");
    for (dts, pts, data) in source.iter().skip(12).take(19) {
        ts.on_video(*pts as u64, Some(*dts as u64), data, NOW)
            .expect("remaining video");
    }
    let actual = fragment_samples_with_lead(&ts, 2, 1920);
    let expected: Vec<_> = codec::adts_frames(&audio)
        .into_iter()
        .take(48)
        .enumerate()
        .map(|(index, (_, p))| (index as u64 * 1024, p.to_vec()))
        .collect();
    assert_eq!(actual, expected);
    assert_eq!(v5_fragment_samples(&ts, 1)[0].0, 1920);
    assert!(!ts.pending.media_loss);
}

#[test]
fn concert_mode_waits_for_a_contiguous_aac_successor_before_admitting_pre_gap_sound() {
    let wire = v5_audio_block(3);
    let source = source_frames(include_bytes!("../tests/fixtures/transport-loss-6s.ts"));
    let base = source[0].0 as u64;
    for missing in [false, true] {
        let mut ts = declared().with_concert_audio(true);
        ts.on_audio(base - 3 * 1920, &wire, NOW)
            .expect("initial lead");
        ts.transport_gap(NOW);
        assert!(ts.lead_needs_successor);
        let (dts, pts, data) = &source[0];
        ts.on_video(*pts as u64, Some(*dts as u64), data, NOW)
            .expect("recovered IDR");
        ts.on_audio(base + u64::from(missing) * 1920, &wire, NOW)
            .expect("positive audio");
        let muxer = ts.muxer().expect("A/V");
        assert_eq!(muxer.audio_units(), (0, if missing { 3 } else { 6 }));
        assert_eq!(ts.startup_displaced.packets, if missing { 3 } else { 0 });
    }
}

#[test]
fn concert_prelude_starts_before_byte_limit_and_rejects_format_change() {
    let mut ts = declared().with_concert_audio(true);
    ts.transport_gap(NOW);
    let mut wire = v6_resource_adts(8184);
    for i in 0..8 {
        ts.on_audio(i * 1920, &wire, NOW).expect("AAC");
    }
    assert!(ts.early_audio.is_empty() && ts.prelude.is_some());
    assert_eq!(ts.muxer().expect("AAC").tracks(), TrackSet::AudioOnly);
    assert_eq!(ts.es.declared, Some(TrackSet::AudioVideo));
    wire[2] = (wire[2] & 0xc3) | (4 << 2);
    assert_eq!(
        ts.on_audio(8 * 1920, &wire, NOW),
        Err(IngestError::InvalidAudio)
    );
    ts.finish(NOW).expect("seal only the old programme");
    assert_eq!(ts.muxer().expect("AAC").audio_units(), (8, 0));
}

#[test]
fn concert_no_idr_retains_even_a_short_programme_without_guessing_video() {
    for count in [1, 7, 64, 100] {
        let quota = Arc::new(sapflow_core::fragment::FragmentQuota::new(1024 * 1024));
        let mut ts = TsIngest::with_fragment_quota(MuxerConfig::default(), quota.clone())
            .with_concert_audio(true);
        ts.es
            .declare_tracks(TrackSet::AudioVideo, NOW)
            .expect("A/V");
        ts.on_audio(0, &v5_audio_block(count), NOW).expect("AAC");
        ts.finish(NOW).expect("AAC without an IDR");
        let m = ts.muxer().expect("sealed prelude");
        assert_eq!(m.tracks(), TrackSet::AudioOnly);
        assert_eq!(m.audio_units(), (count as u64, 0));
        assert_eq!(ts.startup_displaced.packets, 0);
        assert!(quota.used() > 0);
        drop(ts);
        assert_eq!(quota.used(), 0);
    }
}

#[test]
fn uncommitted_aac_displacement_reports_exact_source_bounds() {
    let wire = v6_resource_adts(2048);
    let mut ts = declared().with_audio_lead();
    for i in 0..49 {
        ts.on_audio(i * 1920, &wire, NOW).expect("AAC");
    }
    assert_eq!(ts.early_audio.len(), 32);
    assert_eq!(
        ts.startup_displaced,
        StartupAac {
            packets: 17,
            bytes: 17 * 2048,
            first: 0,
            last: 16 * 1920
        }
    );
    ts.finish(NOW).expect("no available IDR");
    assert_eq!(
        ts.startup_displaced,
        StartupAac {
            packets: 49,
            bytes: 49 * 2048,
            first: 0,
            last: 48 * 1920
        }
    );
}

#[test]
fn concert_three_lost_initial_idrs_keep_every_complete_aac_frame() {
    let fixture = include_bytes!("../tests/fixtures/transport-loss-6s.ts");
    let mut original = Vec::new();
    tests_support::elementary(fixture, |item| {
        if let tests_support::Es::Audio { payload, .. } = item {
            original.push(payload);
        }
    });
    let quota = Arc::new(sapflow_core::fragment::FragmentQuota::new(8 * 1024 * 1024));
    let mut ts = TsIngest::with_fragment_quota(MuxerConfig::default(), quota.clone())
        .with_concert_audio(true);
    let mut drop_next = false;
    let mut lost = 0;
    for packet in fixture.chunks_exact(TS_SIZE) {
        let pid = (u16::from(packet[1] & 0x1f) << 8) | u16::from(packet[2]);
        if drop_next {
            assert_eq!(pid, 256);
            assert_eq!(packet[1] & 0x40, 0);
            ts.transport_gap(NOW);
            lost += 1;
            drop_next = false;
            continue;
        }
        drop_next = lost < 3
            && pid == 256
            && packet[1] & 0x40 != 0
            && packet[3] & 0x20 != 0
            && packet[4] > 0
            && packet[5] & 0x40 != 0;
        ts.push(packet, NOW).expect("generated TS");
    }
    assert_eq!(lost, 3);
    assert!(ts.finish(NOW).expect("end").media_loss);
    let m = ts.muxer().expect("A/V");
    assert_eq!(m.current_initialization_id(), 1);
    assert_eq!(m.tracks(), TrackSet::AudioVideo);
    crate::playlist::RuleCheck::default()
        .check(&crate::playlist::media(m, "p"))
        .expect("legal transition");
    let mut actual = Vec::new();
    for id in 0..m.next_part_id() {
        let crate::PartLookup::Found(part) = m.part(id) else {
            panic!("part")
        };
        let moof = mp4_atom::Moof::decode(&mut part.data.as_ref()).expect("moof");
        for track in moof.traf.into_iter().filter(|t| t.tfhd.track_id == 2) {
            for run in track.trun {
                let mut offset = run.data_offset.expect("offset") as usize;
                for entry in &run.samples {
                    let size = entry.size.expect("AAC size") as usize;
                    actual.push(part.data[offset..offset + size].to_vec());
                    offset += size;
                }
            }
        }
    }
    assert_eq!(actual.len(), original.len());
    assert!(actual == original);
    assert_eq!(ts.startup_displaced.packets, 0);
    // A recording and a player can share encoded media. Once the last
    // external part is released no pre-roll or fragment permits survive.
    let crate::PartLookup::Found(part) = m.part(0) else {
        panic!("part")
    };
    let recording = part.data.clone();
    let player = part.data.clone();
    drop(part);
    drop(ts);
    let held = quota.used();
    assert!(held >= recording.len());
    drop(recording);
    assert_eq!(quota.used(), held);
    drop(player);
    assert_eq!(quota.used(), 0);
}

#[test]
fn lost_initial_picture_keeps_its_bounded_contiguous_aac_before_the_real_idr() {
    let source = source_frames(include_bytes!("../tests/fixtures/transport-loss-6s.ts"));
    let base = source[0].0;
    let lead = 40 * 1920;
    let mut ts = declared().with_audio_lead();
    ts.transport_gap(NOW);
    let audio = v5_audio_block(100);
    let split = v5_audio_block(40).len();
    ts.on_audio((base - lead) as u64, &audio[..split], NOW)
        .expect("lead");
    assert!(ts.muxer().is_none(), "no invented video epoch");
    for (i, (dts, pts, data)) in source.iter().take(31).enumerate() {
        ts.on_video(*pts as u64, Some(*dts as u64), data, NOW)
            .expect("video");
        if i == 1 {
            ts.on_audio(base as u64, &audio[split..], NOW).expect("AAC");
        }
    }
    let m = ts.muxer().expect("initialised A/V programme");
    crate::playlist::RuleCheck::default()
        .check(&crate::playlist::media(m, "p"))
        .expect("legal parts");
    let mut video_start = None;
    let mut packets = codec::adts_frames(&audio).into_iter();
    let mut count = 0;
    for id in 0..m.next_part_id() {
        let crate::PartLookup::Found(part) = m.part(id) else {
            panic!("missing startup part")
        };
        let moof = mp4_atom::Moof::decode(&mut part.data.as_ref()).expect("fragment");
        if video_start.is_none() {
            assert!(
                part.independent,
                "initial AAC and first IDR decode independently"
            );
        }
        for track in moof.traf {
            let at = track.tfdt.expect("start").base_media_decode_time;
            if track.tfhd.track_id == 1 {
                video_start.get_or_insert(at);
                continue;
            }
            assert_eq!(at, count * 1024);
            for run in track.trun {
                let mut offset = run.data_offset.expect("payload") as usize;
                for entry in &run.samples {
                    let size = entry.size.expect("sample size") as usize;
                    let (_, expected) = packets.next().expect("input audio");
                    assert_eq!(&part.data[offset..offset + size], expected);
                    offset += size;
                    count += 1;
                }
            }
        }
    }
    assert_eq!(video_start, Some(lead as u64));
    assert_eq!(count, 87);
    assert!(ts.finish(NOW).expect("terminal").media_loss);
}

#[test]
fn stale_or_evicted_lead_cannot_swallow_the_first_post_idr_aac() {
    let source = source_frames(include_bytes!("../tests/fixtures/transport-loss-6s.ts"));
    let base = source[0].0;
    let wire = v5_audio_block(8);
    for age in [90_001, 3840] {
        let mut ts = declared().with_audio_lead();
        ts.on_audio((base - age) as u64, &v5_audio_block(1), NOW)
            .expect("old lead");
        let (dts, pts, data) = &source[0];
        ts.on_video(*pts as u64, Some(*dts as u64), data, NOW)
            .expect("IDR");
        ts.on_audio(base as u64, &wire, NOW)
            .expect("first positive PES");
        assert!(ts.pending.media_loss);
        assert!(ts.startup_replaying && ts.early_audio.is_empty());
        let m = ts.muxer().expect("real A/V");
        assert_eq!(m.audio_units(), (0, 8));
        assert_eq!(m.startup_audio_span(), Some(7 * 1920));
    }
}

#[test]
fn rejected_successor_does_not_reenter_the_next_prefix() {
    let mut ts = declared().with_audio_lead();
    ts.transport_gap(NOW);
    let base = frames()[0].0 as u64;
    let wire = v6_resource_adts(8184);
    for n in (1..=8).rev() {
        ts.on_audio(base - n * 1920, &wire, NOW)
            .expect("bounded prefix");
    }
    frame(&mut ts, 0, NOW).expect("IDR");
    ts.on_audio(base, &[wire, v5_audio_block(1)].concat(), NOW)
        .expect("over budget successor and a fresh frame");
    v6_audio_refusal_keeps_input_open(&mut ts);
    assert_eq!(ts.early_audio.len(), 1);
    assert_eq!(ts.early_audio[0].0, base as i64 + 1920);
}

#[test]
fn bounded_audio_first_startup_reports_overflow_and_abandoned_prefixes() {
    let mut ts = declared().with_audio_lead();
    let audio = v5_audio_block(60);
    ts.on_audio(0, &audio, NOW).expect("AAC without pictures");
    assert!(ts.pending.media_loss);
    assert_eq!(ts.early_audio.len(), 47);
    ts.transport_gap(NOW);
    assert!(ts.early_audio.is_empty());
    let mut ts = declared().with_audio_lead();
    ts.on_audio(0, &v5_audio_block(3), NOW).expect("AAC prefix");
    assert!(ts.finish(NOW).expect("terminal").media_loss);
    assert!(ts.early_audio.is_empty());
}

#[test]
fn full_gop_before_aac_keeps_all_in_window_audio_and_reports_missing_lead() {
    let source = source_frames(include_bytes!("../tests/fixtures/transport-loss-6s.ts"));
    let base = source[0].0;
    let mut ts = declared().with_audio_lead();
    for (dts, pts, data) in source.iter().take(31) {
        ts.on_video(*pts as u64, Some(*dts as u64), data, NOW)
            .expect("video");
    }
    let audio = v5_audio_block(60);
    ts.on_audio((base - 1920) as u64, &audio, NOW)
        .expect("late AAC");
    assert!(ts.pending.media_loss);
    assert_eq!(v5_fragment_samples(&ts, 1).len(), 30);
    let expected: Vec<_> = codec::adts_frames(&audio)
        .into_iter()
        .skip(1)
        .take(47)
        .enumerate()
        .map(|(index, (_, p))| (index as u64 * 1024, p.to_vec()))
        .collect();
    assert_eq!(v5_fragment_samples(&ts, 2), expected);
}

#[test]
fn startup_delayed_pes_keeps_contiguous_lead_across_interleaved_video() {
    let source = source_frames(include_bytes!("../tests/fixtures/transport-loss-6s.ts"));
    let base = source[0].0;
    let audio = v5_audio_block(60);
    let first = v5_audio_block(1).len();
    let second = v5_audio_block(2).len();
    let third = v5_audio_block(3).len();
    let split = [
        (-5760, &audio[..first]),
        (-3840, &audio[first..second]),
        (-1920, &audio[second..third]),
        (0, &audio[third..]),
    ];
    let whole = [(-5760, audio.as_slice())];
    for (before, blocks) in [(0, &split[..]), (1, &split), (12, &split), (12, &whole)] {
        let mut ts = declared().with_audio_lead();
        for (index, (dts, pts, data)) in source.iter().take(31).enumerate() {
            if index >= before
                && let Some(&(delta, payload)) = blocks.get(index - before)
            {
                ts.on_audio((base + delta) as u64, payload, NOW)
                    .expect("AAC block");
            }
            ts.on_video(*pts as u64, Some(*dts as u64), data, NOW)
                .expect("video");
        }
        assert!(!ts.pending.media_loss, "{before} pictures before AAC");
        let actual = fragment_samples_with_lead(&ts, 2, 5760);
        assert_eq!(actual.len(), 50);
        for (index, (_, payload)) in codec::adts_frames(&audio).into_iter().take(50).enumerate() {
            assert_eq!(actual[index].0, index as u64 * 1024);
            assert_eq!(actual[index].1, payload);
        }
    }
}

#[test]
fn startup_pes_tick_rounding_preserves_real_stamps_but_refuses_a_missing_frame() {
    let source = source_frames(include_bytes!("../tests/fixtures/transport-loss-6s.ts"));
    let base = source[0].0;
    let audio = v5_audio_block(60);
    let first = v5_audio_block(1).len();
    let second = v5_audio_block(2).len();
    for delta in [-1, 1, 1920] {
        let mut ts = declared().with_audio_lead();
        ts.on_audio((base - 3840) as u64, &audio[..first], NOW)
            .expect("first lead");
        ts.on_audio((base - 1920 + delta) as u64, &audio[first..second], NOW)
            .expect("second lead");
        for (index, (dts, pts, data)) in source.iter().take(31).enumerate() {
            ts.on_video(*pts as u64, Some(*dts as u64), data, NOW)
                .expect("video");
            if index == 6 {
                ts.on_audio((base + delta) as u64, &audio[second..], NOW)
                    .expect("remaining AAC");
            }
        }
        assert_eq!(ts.pending.media_loss, delta == 1920, "clock delta {delta}");
        let skip = usize::from(delta == 1920);
        let lead = if skip == 1 { 0 } else { 3840 };
        let actual = fragment_samples_with_lead(&ts, 2, lead);
        assert_eq!(actual.len(), 49 - skip * 2);
        for (index, (_, payload)) in codec::adts_frames(&audio)
            .into_iter()
            .skip(skip)
            .take(actual.len())
            .enumerate()
        {
            let at = if index == 0 || skip == 1 {
                index as i64 * 1920
            } else {
                index as i64 * 1920 + delta
            };
            assert_eq!(actual[index].0, at as u64 * 48_000 / 90_000);
            assert_eq!(actual[index].1, payload);
        }
    }
}

#[test]
fn startup_refuses_changed_adts_before_first_idr() {
    let mut ts = declared().with_audio_lead();
    let mut frame = v5_audio_block(1);
    ts.on_audio(0, &frame, NOW).expect("48 kHz");
    frame[2] = (frame[2] & 0xc3) | (4 << 2); // 44.1 kHz
    assert_eq!(
        ts.on_audio(1920, &frame, NOW),
        Err(IngestError::InvalidAudio)
    );
    assert!(ts.early_audio.is_empty());
    assert!(ts.muxer().is_none());
    assert_eq!(ts.finish(NOW), Err(IngestError::InvalidAudio));
}

#[test]
fn startup_missing_aac_across_idr_is_reported() {
    let mut ts = declared().with_audio_lead();
    let at = frames()[0].0 as u64;
    frame(&mut ts, 0, NOW).expect("IDR");
    let wire = v5_audio_block(1);
    ts.on_audio(at - 1920, &wire, NOW).expect("lead");
    assert!(!ts.pending.media_loss);
    ts.on_audio(at + 1920, &wire, NOW)
        .expect("first positive frame");
    assert!(ts.pending.media_loss, "missing AAC at the IDR timestamp");
}

#[test]
fn startup_delayed_lead_and_successor_share_one_byte_budget() {
    let mut ts = declared().with_audio_lead();
    let at = frames()[0].0 as u64;
    frame(&mut ts, 0, NOW).expect("IDR");
    let wire = v6_resource_adts(8184);
    for n in (1..=6).rev() {
        ts.on_audio(at - n * 1920, &wire, NOW)
            .expect("bounded pre-roll");
    }
    assert_eq!(ts.early_audio.len(), 6);
    for n in 0..2 {
        ts.on_audio(at + n * 1920, &wire, NOW)
            .expect("fitting successor");
    }
    assert!(ts.early_audio.is_empty());
    assert_eq!(
        ts.muxer().expect("staged AAC").staged_audio_for_test(),
        (8 * 8184, 8, Some(7 * 1920))
    );
    ts.on_audio(at + 3840, &wire, NOW)
        .expect("optional catch-up refused");
    v6_audio_refusal_keeps_input_open(&mut ts);
    assert!(ts.early_audio.is_empty());
}

#[test]
fn startup_terminal_drain_retains_resumed_lead_without_positive_successor() {
    let fixture = include_bytes!("../tests/fixtures/transport-loss-6s.ts");
    let cfg = MuxerConfig::default();
    let mut first = TsIngest::new(cfg).with_audio_lead();
    first.push(fixture, NOW).expect("generated fixture");
    first.finish(NOW).expect("end");
    let muxer = first.take_muxer().expect("established timeline");
    let (accepted, staged) = muxer.audio_units();
    assert!(accepted > 0 && staged == 0);
    let mut retry = TsIngest::resume(cfg, muxer).with_audio_lead();
    retry
        .es
        .declare_tracks(TrackSet::AudioVideo, NOW)
        .expect("A/V");
    let source = source_frames(fixture);
    let (dts, pts, data) = &source[0];
    retry
        .on_video(*pts as u64, Some(*dts as u64), data, NOW)
        .expect("resumed IDR");
    retry
        .on_audio((*dts - 3840) as u64, &v5_audio_block(2), NOW)
        .expect("resumed AAC");
    assert!(!retry.finish(NOW).expect("final lead").media_loss);
    assert_eq!(
        retry.muxer().expect("retained").audio_units(),
        (accepted + 2, 0)
    );
}

#[test]
fn resumed_prefix_admitted_before_a_positive_aac_packet_or_second_picture() {
    let fixture = include_bytes!("../tests/fixtures/transport-loss-6s.ts");
    let source = source_frames(fixture);
    let (dts, pts, data) = &source[0];
    let cfg = MuxerConfig::default();
    for concert in [true, false] {
        let mut first = TsIngest::new(cfg)
            .with_audio_lead()
            .with_concert_audio(concert);
        first.push(fixture, NOW).expect("first");
        first.finish(NOW).expect("end");
        let muxer = first.take_muxer().expect("established");
        let accepted = muxer.audio_units().0;
        let mut retry = TsIngest::resume(cfg, muxer)
            .with_audio_lead()
            .with_concert_audio(concert);
        retry
            .es
            .declare_tracks(TrackSet::AudioVideo, NOW)
            .expect("A/V");
        retry
            .on_audio((*dts - 3840) as u64, &v5_audio_block(2), NOW)
            .expect("prefix");
        retry
            .on_video(*pts as u64, Some(*dts as u64), data, NOW)
            .expect("IDR");
        retry
            .on_audio(*dts as u64, &v5_audio_block(5), NOW)
            .expect("positive AAC");
        assert!(retry.early_audio.is_empty());
        assert!(!retry.finish(NOW).expect("seal").media_loss);
        assert_eq!(
            retry.muxer().expect("retained").audio_units(),
            (accepted + 7, 0)
        );
    }
}

#[test]
fn concert_startup_transfers_accepted_aac_before_video_and_audio_budget_boundaries() {
    let idr = frames()[0].clone();
    for (count, size, video_limit) in [(55, 8, false), (12, 7000, false), (3, 8, true)] {
        let mut ts = declared().with_concert_audio(true);
        ts.on_video(idr.1 as u64, Some(idr.0 as u64), &idr.2, NOW)
            .expect("IDR");
        for i in 0..count {
            ts.on_audio(idr.0 as u64 + i * 1920, &v6_resource_adts(size), NOW)
                .expect("AAC");
        }
        if video_limit {
            ts.startup_limits.aus = 0;
            frame(&mut ts, 1, NOW).expect("video queue pressure");
        }
        assert!(ts.prelude.is_some(), "count {count}");
        ts.finish(NOW).expect("seal");
        assert_eq!(ts.muxer().expect("retained").audio_units(), (count, 0));
        assert_eq!(ts.startup_displaced.packets, 0);
    }
}

#[test]
fn concert_preserves_negative_only_aac_on_eof_pressure_or_a_verified_successor() {
    let source = frames();
    let start = 100_000;
    for (mode, expected) in [("eof", 3), ("gap", 4), ("unverified", 1), ("budget", 10)] {
        let mut ts = declared().with_concert_audio(true);
        ts.on_video(start, Some(start), &source[0].2, NOW)
            .expect("IDR");
        let (count, size) = if mode == "budget" { (9, 7000) } else { (3, 8) };
        for n in (1..=count).rev() {
            ts.on_audio(start - n * 1920, &v6_resource_adts(size), NOW)
                .expect("negative lead");
        }
        assert_eq!(ts.early_audio.len(), count as usize);
        if matches!(mode, "gap" | "unverified") {
            ts.transport_gap(NOW);
            assert!(ts.lead_needs_successor);
        }
        if mode != "eof" {
            let at = if mode == "unverified" {
                start + 1920
            } else {
                start
            };
            ts.on_audio(at, &v6_resource_adts(size), NOW)
                .expect("positive AAC");
        }
        ts.finish(NOW).expect("finish");
        let m = ts.muxer().expect("retained sound");
        assert_eq!(m.tracks(), TrackSet::AudioOnly);
        assert_eq!(m.audio_units(), (expected, 0), "{mode}");
        assert_eq!(
            ts.startup_displaced.packets,
            if mode == "unverified" { 3 } else { 0 }
        );
    }
}

#[test]
fn concert_idr_alone_cannot_release_unverified_pre_gap_aac_at_eof() {
    let source = frames();
    let start = 100_000;
    let mut ts = declared().with_concert_audio(true);
    ts.on_audio(start - 3 * 1920, &v5_audio_block(3), NOW)
        .expect("early");
    ts.transport_gap(NOW);
    ts.on_video(start, Some(start), &source[0].2, NOW)
        .expect("post-gap IDR");
    assert!(ts.lead_needs_successor);
    assert!(ts.finish(NOW).expect("seal").media_loss);
    assert_eq!(ts.startup_displaced.packets, 3);
    assert!(ts.muxer().is_none_or(|m| m.audio_units() == (0, 0)));
}

#[test]
fn concert_complete_quarantine_eviction_never_blocks_verified_later_sound() {
    let source = frames();
    let replacement = source_frames(include_bytes!("../tests/fixtures/transport-loss-6s.ts"));
    // The IDR makes every old packet stale. Only the post-gap run is
    // eligible, whether it ends at EOF, changes codec, or fills the budget.
    for (count, changed) in [(20, false), (20, true), (48, false), (60, false)] {
        let mut ts = declared().with_concert_audio(true);
        ts.on_audio(0, &v5_audio_block(3), NOW).expect("old prefix");
        ts.transport_gap(NOW);
        ts.on_video(200_000, Some(200_000), &source[0].2, NOW)
            .expect("IDR");
        assert!(ts.early_audio.is_empty());
        if changed {
            ts.on_video(230_000, Some(230_000), &replacement[0].2, NOW)
                .expect("queued new codec");
        }
        ts.on_audio(200_000, &v5_audio_block(count), NOW)
            .expect("post-gap AAC");
        ts.finish(NOW).expect("seal");
        assert_eq!(
            ts.muxer().expect("new sound").audio_units(),
            (count as u64, 0)
        );
        assert_eq!(ts.startup_displaced.packets, 3);
    }
}

#[test]
fn concert_partial_eviction_still_requires_verification_of_the_remaining_prefix() {
    let source = frames();
    for (next, kept, lost) in [(None, 0, 3), (Some(5760), 2, 2), (Some(5762), 1, 3)] {
        let mut ts = declared().with_concert_audio(true);
        ts.on_audio(0, &v5_audio_block(3), NOW).expect("old prefix");
        ts.transport_gap(NOW);
        ts.on_video(93_840, Some(93_840), &source[0].2, NOW)
            .expect("IDR");
        assert_eq!(ts.early_audio.len(), 1);
        assert!(ts.lead_needs_successor);
        if let Some(at) = next {
            ts.on_audio(at, &v5_audio_block(1), NOW).expect("next AAC");
        }
        ts.finish(NOW).expect("seal");
        assert_eq!(ts.muxer().map_or((0, 0), Muxer::audio_units), (kept, 0));
        assert_eq!(ts.startup_displaced.packets, lost);
    }
}

#[test]
fn concert_repeated_picture_loss_never_authorises_the_held_prefix() {
    let source = frames();
    let first = FIXTURE
        .chunks_exact(TS_SIZE)
        .position(|p| p[2] == 0 && p[1] & 0x1f == 1 && p[1] & 0x40 != 0)
        .expect("first video PES");
    for internal_loss in [true, false] {
        for (successor, kept, lost) in
            [(None, 0, 3), (Some(100_000), 13, 0), (Some(101_920), 10, 3)]
        {
            let mut ts = declared().with_concert_audio(true);
            ts.on_audio(94_240, &v5_audio_block(3), NOW)
                .expect("prefix");
            ts.transport_gap(NOW);
            ts.on_video(100_000, Some(100_000), &source[0].2, NOW)
                .expect("IDR");
            assert!(ts.lead_needs_successor);
            if internal_loss {
                ts.push(&FIXTURE[..(first + 1) * TS_SIZE], NOW)
                    .expect("first packet");
                ts.push(&FIXTURE[(first + 2) * TS_SIZE..(first + 3) * TS_SIZE], NOW)
                    .expect("second loss");
            } else {
                ts.transport_gap(NOW);
            }
            assert!(ts.lead_needs_successor && ts.prelude.is_none());
            if let Some(at) = successor {
                ts.on_audio(at, &v5_audio_block(10), NOW).expect("AAC");
            }
            assert!(ts.finish(NOW).expect("seal").media_loss);
            let retained = ts.muxer().map_or((0, 0), Muxer::audio_units);
            assert_eq!(retained, (kept, 0));
            assert_eq!(ts.startup_displaced.packets, lost);
        }
    }
}

#[test]
fn concert_configuration_change_queued_before_the_first_post_gap_aac_preserves_sound() {
    let source = frames();
    let replacement = source_frames(include_bytes!("../tests/fixtures/transport-loss-6s.ts"));
    for (count, separate) in [(17, false), (25, true), (25, false)] {
        let mut ts = declared().with_concert_audio(true);
        ts.on_audio(94_240, &v5_audio_block(3), NOW)
            .expect("prefix");
        ts.transport_gap(NOW);
        ts.on_video(100_000, Some(100_000), &source[0].2, NOW)
            .expect("first IDR");
        let first = ts.es.sps.clone();
        if separate {
            let mut idr = codec::access_unit(&replacement[0].2);
            let sets = codec::AccessUnit {
                sps: idr.sps.take(),
                pps: idr.pps.take(),
                ..Default::default()
            };
            ts.startup_video(127_000, 127_000, sets, NOW)
                .expect("queued sets");
            ts.startup_video(130_000, 130_000, idr, NOW)
                .expect("bare IDR");
        } else {
            ts.on_video(130_000, Some(130_000), &replacement[0].2, NOW)
                .expect("new IDR");
        }
        ts.on_video(133_000, Some(133_000), &replacement[1].2, NOW)
            .expect("new successor");
        assert!(ts.lead_needs_successor);
        assert_eq!(ts.es.sps, first, "the old IDR keeps its own parameters");
        assert_eq!(
            ts.startup_bytes,
            ts.startup
                .iter()
                .map(|f| {
                    f.au.data.capacity()
                        + f.au.sps.as_ref().map_or(0, Vec::capacity)
                        + f.au.pps.as_ref().map_or(0, Vec::capacity)
                })
                .sum::<usize>()
        );
        assert!(retained(&ts) <= ts.startup_limits.bytes);
        ts.on_audio(100_000, &v5_audio_block(count), NOW)
            .expect("verified successor");
        ts.finish(NOW).expect("seal");
        let m = ts.muxer().expect("AAC");
        assert_eq!(m.audio_units(), (count as u64 + 3, 0));
        assert_eq!(ts.startup_displaced.packets, 0);
        if count == 25 {
            assert_ne!(ts.es.sps, first);
            assert_eq!(m.tracks(), TrackSet::AudioVideo);
        }
    }
}

#[test]
fn concert_future_parameter_capacity_cannot_bypass_startup_memory_limits() {
    let source = frames();
    for over in [0, 1] {
        let mut ts = declared().with_concert_audio(true);
        ts.on_video(0, Some(0), &source[0].2, NOW).expect("IDR");
        ts.on_audio(0, &v5_audio_block(3), NOW).expect("AAC");
        assert!(ts.startup_replaying);
        ts.startup_limits.bytes = retained(&ts) + 128;
        let sets = codec::AccessUnit {
            sps: Some(Vec::with_capacity(128 + over)),
            ..Default::default()
        };
        ts.startup_video(30_000, 30_000, sets, NOW)
            .expect("future parameters");
        assert!(retained(&ts) <= ts.startup_limits.bytes);
        assert_eq!(ts.startup_bytes, if over == 0 { 128 } else { 0 });
        ts.finish(NOW).expect("seal");
        assert_eq!(ts.muxer().expect("AAC").audio_units(), (3, 0));
    }
}

#[test]
fn concert_recovers_unpublished_sound_when_a_new_idr_changes_video_config() {
    let source = frames();
    let replacement = source_frames(include_bytes!("../tests/fixtures/transport-loss-6s.ts"));
    let new_idr = codec::access_unit(&replacement[0].2);
    let config = H264Config::new(
        new_idr.sps.as_ref().expect("SPS"),
        new_idr.pps.as_ref().expect("PPS"),
    )
    .expect("supported replacement config");
    for successor in [true, false] {
        let mut ts = declared().with_concert_audio(true);
        ts.on_video(0, Some(0), &source[0].2, NOW).expect("IDR");
        ts.on_audio(0, &v5_audio_block(15), NOW).expect("AAC");
        if successor {
            ts.on_video(3000, Some(3000), &source[1].2, NOW)
                .expect("successor");
        }
        let m = ts.muxer().expect("initial video");
        assert_ne!(m.video(), Some(&config));
        assert!(m.can_recover_concert_startup());
        ts.on_video(30_000, Some(30_000), &replacement[0].2, NOW)
            .expect("new IDR");
        ts.on_audio(15 * 1920, &v5_audio_block(10), NOW)
            .expect("continuous AAC");
        ts.on_video(33_000, Some(33_000), &replacement[1].2, NOW)
            .expect("new picture");
        ts.finish(NOW).expect("seal");
        let m = ts.muxer().expect("retained audio");
        assert_eq!(m.audio_units(), (25, 0), "successor={successor}");
        assert_eq!(m.video(), Some(&config));
        assert_eq!(ts.startup_displaced.packets, 0);
    }
}

#[test]
fn concert_requires_a_contiguous_successor_after_losing_the_first_ts_picture() {
    let first = FIXTURE
        .chunks_exact(TS_SIZE)
        .position(|p| p[2] == 0 && p[1] & 0x1f == 1 && p[1] & 0x40 != 0)
        .expect("first video PES");
    for (malformed, contiguous) in [(false, true), (false, false), (true, true), (true, false)] {
        let mut ts = declared().with_concert_audio(true);
        let prefix = first + usize::from(!malformed);
        ts.push(&FIXTURE[..prefix * TS_SIZE], NOW).expect("PMT");
        ts.on_audio(0, &v5_audio_block(5), NOW).expect("prefix");
        assert_eq!(ts.early_audio.len(), 5);
        // Neither failure comes with an external transport notification.
        if malformed {
            let mut packet = FIXTURE[first * TS_SIZE..(first + 1) * TS_SIZE].to_vec();
            let payload = 5 + usize::from(packet[4]);
            assert_eq!(&packet[payload..payload + 3], &[0, 0, 1]);
            packet[payload] = 0xff;
            ts.push(&packet, NOW).expect("malformed first PES");
        } else {
            // Drop one continuation of the IDR.
            ts.push(&FIXTURE[(first + 2) * TS_SIZE..(first + 3) * TS_SIZE], NOW)
                .expect("continuity gap");
        }
        assert_ne!(ts.dropped_packets(), 0);
        assert!(ts.lead_needs_successor);
        assert_eq!(ts.startup_displaced.packets, 0);
        let next = if contiguous { 5 } else { 6 };
        ts.on_audio(next * 1920, &v5_audio_block(10), NOW)
            .expect("successor");
        assert!(ts.finish(NOW).expect("seal").media_loss);
        let m = ts.muxer().expect("accepted audio");
        assert_eq!(m.audio_units(), (if contiguous { 15 } else { 10 }, 0));
        assert_eq!(ts.startup_displaced.packets, if contiguous { 0 } else { 5 });
    }
}

#[test]
fn concert_recovers_the_first_gop_before_an_unpublished_video_break() {
    let source = frames();
    let mut ts = declared().with_concert_audio(true);
    ts.on_video(0, Some(0), &source[0].2, NOW).expect("IDR");
    ts.on_audio(0, &v5_audio_block(10), NOW).expect("AAC");
    ts.on_video(3000, Some(3000), &source[1].2, NOW)
        .expect("successor");
    ts.on_video(100_000, Some(100_000), &source[1].2, NOW)
        .expect("jump");
    ts.finish(NOW).expect("seal");
    assert_eq!(ts.muxer().expect("AAC").audio_units(), (10, 0));
    assert_eq!(ts.startup_displaced.packets, 0);
}

#[test]
fn explicit_ts_cut_can_end_an_established_programme_without_more_aac() {
    let packet = FIXTURE
        .chunks_exact(TS_SIZE)
        .find(|p| p[2] == 0 && p[1] & 0x1f == 1 && p[3] & 0x20 != 0 && p[4] > 0)
        .expect("video adaptation flags");
    let mut cut = packet.to_vec();
    cut[5] |= 0x80;
    for concert in [false, true] {
        let mut ts = TsIngest::new(MuxerConfig::default())
            .with_audio_lead()
            .with_concert_audio(concert);
        ts.push(FIXTURE, NOW).expect("first run");
        assert!(ts.muxer().expect("live").has_content());
        assert!(ts.push(&cut, NOW).expect("cut").media_loss);
        assert!(ts.es.origin.is_none());
        ts.finish(NOW).expect("previous run stays valid");
    }
}

#[test]
fn concert_retains_accepted_sound_when_the_first_gop_is_interrupted() {
    let idr = frames()[0].clone();
    for gap in [false, true] {
        let mut ts = declared().with_concert_audio(true);
        ts.on_video(idr.1 as u64, Some(idr.0 as u64), &idr.2, NOW)
            .expect("IDR");
        ts.on_audio(idr.0 as u64 - 1920, &v5_audio_block(14), NOW)
            .expect("AAC");
        let held = ts.muxer().expect("unpublished");
        assert!(held.can_recover_concert_startup());
        assert!(!held.has_content());
        if gap {
            ts.transport_gap(NOW);
            ts.push(&[], NOW).expect("republish only verified sound");
            assert_eq!(ts.prelude.as_ref().expect("AAC-only").origin, idr.0 - 1920);
        }
        ts.finish(NOW).expect("seal AAC");
        let muxer = ts.muxer().expect("AAC");
        assert_eq!(muxer.tracks(), TrackSet::AudioOnly);
        assert_eq!(muxer.audio_units(), (14, 0));
        assert_eq!(ts.startup_displaced.packets, 0);
    }
}

#[test]
fn explicit_ts_cut_after_packet_loss_revokes_held_aac_and_parameters() {
    let mut ts = declared().with_concert_audio(true);
    let first = FIXTURE
        .chunks_exact(TS_SIZE)
        .position(|p| p[2] == 0 && p[1] & 0x1f == 1 && p[3] & 0x20 != 0 && p[4] > 0)
        .expect("video packet with adaptation flags");
    ts.push(&FIXTURE[..first * TS_SIZE], NOW)
        .expect("PAT and PMT");
    ts.on_audio(0, &v5_audio_block(4), NOW).expect("prefix");
    ts.es.parameter_sets(Some(vec![1]), Some(vec![2]));
    ts.transport_gap(NOW);
    assert!(ts.lead_needs_successor);
    let mut after = FIXTURE[first * TS_SIZE..(first + 1) * TS_SIZE].to_vec();
    after[5] |= 0x80;
    let update = ts.push(&after, NOW).expect("clock cut");
    assert!(update.media_loss && ts.waiting_keyframe);
    assert!(ts.early_audio.is_empty() && !ts.lead_needs_successor);
    assert!(ts.es.sps.is_none() && ts.es.pps.is_none() && ts.es.origin.is_none());
    assert_eq!(ts.startup_displaced.packets, 4);
    let idr = frames()[0].clone();
    ts.on_video(idr.1 as u64, Some(idr.0 as u64), &idr.2, NOW)
        .expect("post-cut IDR");
    ts.on_audio(idr.0 as u64, &v5_audio_block(6), NOW)
        .expect("post-cut AAC");
    ts.finish(NOW).expect("post-cut finish");
    assert_eq!(ts.muxer().expect("only new audio").audio_units(), (6, 0));
}

#[test]
fn concert_master_uses_only_measured_video_until_real_promotion() {
    let mut ts = declared().with_concert_audio(true);
    ts.on_audio(0, &v5_audio_block(55), NOW)
        .expect("AAC prelude");
    let m = ts.es.muxer_mut().expect("AAC");
    let (peak, average) = m.bandwidth();
    assert!(peak > 1);
    m.observe_concert_picture(0, 10_000);
    m.observe_concert_picture(22_500, 10_000);
    assert_eq!(m.variant_bandwidth(), (peak, average));
    m.observe_concert_picture(45_000, 10_000);
    let estimate = peak + 320_000;
    assert!(crate::playlist::multivariant(m).contains(&format!("BANDWIDTH={estimate},")));
    assert_eq!(m.bandwidth(), (peak, average));
    let idr = codec::access_unit(&frames()[0].2);
    let video =
        H264Config::new(&idr.sps.expect("SPS"), &idr.pps.expect("PPS")).expect("fixture H264");
    m.reconfigure_tracks(Some(video), m.audio().copied(), NOW)
        .expect("promote");
    assert_eq!(m.variant_bandwidth(), m.bandwidth());
}

#[test]
fn concert_promotion_keeps_its_clock_across_an_early_gap_or_missing_second_picture() {
    let idr = &frames()[0].2;
    for offset in [0, 2, 5] {
        for transport in [true, false] {
            let mut ts = declared().with_concert_audio(true);
            ts.on_audio(0, &v5_audio_block(60), NOW).expect("prelude");
            let at = (60 - offset) * 1920;
            ts.on_video(at, Some(at), idr, NOW).expect("initial IDR");
            ts.on_audio(60 * 1920, &v5_audio_block(1), NOW)
                .expect("AAC");
            assert!(ts.startup_replaying);
            assert_eq!(ts.es.origin, Some(at as i64));
            assert_eq!(ts.muxer().expect("mixed").tracks(), TrackSet::AudioVideo);
            if transport {
                ts.transport_gap(NOW);
            }
            ts.on_audio(61 * 1920, &v5_audio_block(100), NOW)
                .expect("more AAC");
            assert!(ts.waiting_keyframe);
            ts.finish(NOW).expect("seal mixed");
            let m = ts.muxer().expect("live programme");
            assert_eq!(
                m.audio_units(),
                (161, 0),
                "offset {offset} transport {transport}"
            );
            assert_eq!(ts.startup_displaced.packets, 0);
            crate::playlist::RuleCheck::default()
                .check(&crate::playlist::media(m, "p"))
                .expect("valid hold");
        }
    }
}

#[test]
fn concert_resume_and_clock_reset_reuse_existing_programme_without_losing_complete_aac() {
    let mut first = declared().with_concert_audio(true);
    first
        .on_audio(0, &v5_audio_block(60), NOW)
        .expect("prelude");
    first.finish(NOW).expect("seal");
    let old = first.take_muxer().expect("first connection");
    let mut ts = TsIngest::resume(MuxerConfig::default(), old).with_concert_audio(true);
    ts.es
        .declare_tracks(TrackSet::AudioVideo, NOW)
        .expect("PMT");
    ts.on_audio(800_000, &v5_audio_block(70), NOW)
        .expect("reconnected AAC");
    ts.on_audio(100, &v5_audio_block(20), NOW)
        .expect("reset clock");
    ts.on_audio(100 + 20 * 1920, &v6_resource_adts(0), NOW)
        .expect("skip empty ADTS");
    ts.finish(NOW).expect("seal second connection");
    let m = ts.muxer().expect("existing AAC");
    assert_eq!(m.audio_units(), (150, 0));
    assert_eq!(m.current_initialization_id(), 0);
    assert!(m.breaks() >= 2);
    crate::playlist::RuleCheck::default()
        .check(&crate::playlist::media(m, "p"))
        .expect("valid discontinuities");
}

#[test]
fn concert_reconnect_reserves_the_fallback_roll_before_the_new_prelude() {
    let mut first = declared().with_concert_audio(true);
    first.on_audio(0, &v5_audio_block(60), NOW).expect("AAC");
    first.finish(NOW).expect("seal");
    let old = first.take_muxer().expect("AAC recording");
    let mut ts = TsIngest::resume(MuxerConfig::default(), old).with_concert_audio(true);
    ts.es
        .declare_tracks(TrackSet::AudioVideo, NOW)
        .expect("PMT");
    let idr = &frames()[0].2;
    ts.defer_concert_picture(true);
    assert!(ts.prelude.is_none());
    ts.on_video(0, Some(0), idr, NOW).expect("early IDR");
    ts.on_audio(0, &v5_audio_block(60), NOW)
        .expect("reconnected AAC");
    assert_eq!(
        ts.muxer().expect("unchanged").current_initialization_id(),
        0
    );
    assert!(ts.prelude.is_some() && ts.startup.is_empty());
    let at = 60 * 1920;
    ts.defer_concert_picture(false);
    ts.on_video(at, Some(at), idr, NOW).expect("queued IDR");
    assert_eq!(ts.startup.len(), 1);
    ts.defer_concert_picture(true);
    ts.on_audio(at, &v5_audio_block(1), NOW).expect("no credit");
    assert_eq!(ts.muxer().expect("still AAC").tracks(), TrackSet::AudioOnly);
    ts.defer_concert_picture(false);
    let at = at + 1920;
    ts.on_video(at, Some(at), idr, NOW).expect("fresh IDR");
    ts.on_audio(at, &v5_audio_block(1), NOW)
        .expect("new credit");
    ts.finish(NOW).expect("seal");
    let m = ts.muxer().expect("promotion");
    assert_eq!(m.tracks(), TrackSet::AudioVideo);
    assert_eq!(m.current_initialization_id(), 1);
    assert_eq!(m.audio_units(), (122, 0));
}

#[test]
fn concert_new_gap_revokes_a_queued_return_and_backwards_pts_resets_cooldown() {
    let mut ts = declared().with_concert_audio(true);
    ts.on_audio(0, &v5_audio_block(60), NOW).expect("AAC");
    let at = 60 * 1920;
    ts.last_concert_fallback = Some(1000);
    ts.concert_resume_after = Some(at as i64);
    ts.on_video(at, Some(at), &frames()[0].2, NOW)
        .expect("queued IDR");
    assert_eq!(ts.startup.len(), 1);
    ts.pending = Update::default();
    ts.on_audio(at + 1920, &v5_audio_block(1), NOW)
        .expect("lost frame");
    assert!(ts.pending.media_loss);
    assert_eq!(ts.muxer().expect("AAC").tracks(), TrackSet::AudioOnly);
    assert!(ts.startup.is_empty());
    assert_eq!(
        ts.concert_resume_after,
        Some(at as i64 + 1920 + CONCERT_STEADY_TICKS)
    );
    ts.on_audio(100, &v5_audio_block(1), NOW)
        .expect("reset clock");
    assert_eq!(ts.concert_resume_after, None);
    assert_eq!(ts.last_concert_fallback, None);
}

#[test]
fn concert_recording_credit_expires_at_a_fallback_inside_the_same_batch() {
    let mut ts = declared().with_concert_audio(true);
    let idr = &frames()[0].2;
    let mut at = 60 * 1920;
    ts.on_audio(0, &v5_audio_block(60), NOW).expect("AAC");
    ts.on_video(at, Some(at), idr, NOW).expect("initial IDR");
    ts.on_audio(at, &v5_audio_block(1), NOW).expect("promotion");
    ts.transport_gap(NOW);
    ts.defer_concert_picture(false);
    at += 1920;
    ts.on_audio(at, &v5_audio_block(16), NOW)
        .expect("mixed AAC");
    at += 17 * 1920;
    ts.on_audio(at, &v5_audio_block(16), NOW).expect("fallback");
    at += 16 * 1920;
    ts.on_video(at, Some(at), idr, NOW).expect("same batch IDR");
    ts.on_audio(at, &v5_audio_block(1), NOW)
        .expect("no return credit yet");
    assert_eq!(ts.muxer().expect("AAC").tracks(), TrackSet::AudioOnly);
    ts.defer_concert_picture(false);
    at += 1920;
    ts.on_video(at, Some(at), idr, NOW).expect("next batch IDR");
    ts.on_audio(at, &v5_audio_block(1), NOW)
        .expect("refreshed credit");
    ts.finish(NOW).expect("seal");
    let m = ts.muxer().expect("AV");
    assert_eq!(m.tracks(), TrackSet::AudioVideo);
    assert_eq!(m.audio_units(), (95, 0));
}

#[test]
fn concert_queued_video_burst_waits_for_each_corresponding_aac_timestamp() {
    let source = frames();
    for changed in [false, true] {
        let mut ts = declared().with_concert_audio(true);
        let start = 60 * 1920;
        ts.on_audio(0, &v5_audio_block(60), NOW).expect("AAC");
        ts.on_video(start, Some(start), &source[0].2, NOW)
            .expect("promote");
        ts.on_audio(start, &v5_audio_block(1), NOW)
            .expect("mixed AU");
        ts.transport_gap(NOW);
        ts.on_audio(start + 1920, &v5_audio_block(63), NOW)
            .expect("pause");
        let resume = start + 75 * 1920;
        ts.on_video(resume, Some(resume), &source[0].2, NOW)
            .expect("returning IDR");
        assert!(ts.waiting_for_concert_audio());
        for n in 1..=7 {
            let at = resume + n * 3000;
            let mut picture = if changed && n == 1 {
                vec![0, 0, 1, 0x68, 0xaa]
            } else {
                Vec::new()
            };
            picture.extend_from_slice(&source[1].2);
            ts.on_video(at, Some(at), &picture, NOW)
                .expect("queued successor");
        }
        ts.on_audio(start + 64 * 1920, &v5_audio_block(12), NOW)
            .expect("catch up to IDR");
        if changed {
            assert!(
                ts.waiting_keyframe && ts.startup.is_empty(),
                "invalidated IDR"
            );
        } else {
            assert!(ts.startup_replaying);
            assert_eq!(ts.startup.len(), 7, "no future picture may cut AAC yet");
        }
        let before = ts.muxer().expect("hold").next_part_id();
        ts.on_audio(resume + 1920, &v5_audio_block(35), NOW)
            .expect("catch up");
        assert!(ts.muxer().expect("progress").next_part_id() > before);
        assert!(ts.startup.is_empty());
        ts.finish(NOW).expect("seal");
        assert_eq!(ts.muxer().expect("kept").audio_units(), (171, 0));
    }
}

#[test]
fn concert_holds_an_early_idr_until_in_flight_audio_reaches_it() {
    let idr = &frames()[0].2;
    let audio = v5_audio_block(1);
    for lead in [10, 15] {
        for before in [65, 201] {
            let mut ts = declared().with_concert_audio(true);
            ts.on_audio(0, &v5_audio_block(60), NOW).expect("AAC");
            let start = 60 * 1920;
            ts.on_video(start, Some(start), idr, NOW).expect("promote");
            ts.on_audio(start, &audio, NOW).expect("first mixed AU");
            ts.transport_gap(NOW);
            for i in 1..before {
                ts.on_audio(start + i * 1920, &audio, NOW).expect("hold");
            }
            let return_at = start + (before + lead) * 1920;
            ts.on_video(return_at, Some(return_at), idr, NOW)
                .expect("offered IDR");
            assert!(
                ts.waiting_for_concert_audio(),
                "before {before} lead {lead}"
            );
            let after = before + lead + 4;
            for i in before..after {
                ts.on_audio(start + i * 1920, &audio, NOW)
                    .expect("in flight");
            }
            assert!(!ts.waiting_for_concert_audio());
            let m = ts.muxer().expect("active");
            if before == 65 {
                assert_eq!(m.tracks(), TrackSet::AudioVideo);
                assert!(!ts.waiting_keyframe);
            } else {
                assert_eq!(m.tracks(), TrackSet::AudioOnly, "crossed deadline");
            }
            ts.finish(NOW).expect("seal");
            let m = ts.muxer().expect("recorded");
            assert_eq!(
                m.audio_units(),
                (60 + after, 0),
                "before {before} lead {lead}"
            );
            crate::playlist::RuleCheck::default()
                .check(&crate::playlist::media(m, "p"))
                .expect("valid transition");
        }
    }
}

#[test]
fn concert_skips_an_idr_behind_the_sealed_edge_without_moving_sound() {
    let mut ts = declared().with_concert_audio(true);
    let idr = &frames()[0].2;
    let audio = v5_audio_block(1);
    ts.on_audio(0, &v5_audio_block(60), NOW).expect("AAC");
    let start = 60 * 1920;
    ts.on_video(start, Some(start), idr, NOW).expect("promote");
    ts.on_audio(start, &audio, NOW).expect("first mixed AU");
    ts.transport_gap(NOW);
    let mut index = 1;
    loop {
        ts.on_audio(start + index * 1920, &audio, NOW)
            .expect("hold");
        if index > 30
            && ts
                .muxer()
                .expect("mixed")
                .stale_concert_idr(((index - 20) * 1920) as i64)
        {
            break;
        }
        index += 1;
        assert!(index < 60, "expected a sealed part in the first second");
    }
    let breaks = ts.muxer().expect("mixed").breaks();
    let late = start + (index - 20) * 1920;
    ts.on_video(late, Some(late), idr, NOW).expect("late IDR");
    assert!(ts.waiting_keyframe && ts.startup.is_empty());
    for i in index + 1..=index + 47 {
        ts.on_audio(start + i * 1920, &audio, NOW)
            .expect("continuing AAC");
    }
    let fresh = start + (index + 47) * 1920;
    ts.on_video(fresh, Some(fresh), idr, NOW)
        .expect("valid IDR");
    assert!(!ts.waiting_keyframe);
    assert_eq!(ts.muxer().expect("same clock").breaks(), breaks);
    ts.finish(NOW).expect("seal");
    assert_eq!(
        ts.muxer().expect("all AAC").audio_units(),
        (60 + index + 48, 0)
    );
}

#[test]
fn concert_break_without_a_sync_picture_restarts_audio_on_the_retained_muxer() {
    let mut ts = declared().with_concert_audio(true);
    let source = frames();
    ts.on_audio(0, &v5_audio_block(60), NOW).expect("AAC");
    let start = 60 * 1920;
    ts.on_video(start, Some(start), &source[0].2, NOW)
        .expect("promote");
    ts.on_audio(start, &v5_audio_block(4), NOW)
        .expect("mixed AAC");
    ts.on_video(start + 3000, Some(start + 3000), &source[1].2, NOW)
        .expect("next picture");
    ts.on_video(start + 180_000, Some(start + 180_000), &source[1].2, NOW)
        .expect("jump");
    assert!(ts.waiting_keyframe && ts.es.origin.is_none());
    ts.on_audio(start + 4 * 1920, &v5_audio_block(70), NOW)
        .expect("new audio");
    ts.finish(NOW).expect("seal");
    let m = ts.muxer().expect("resume audio");
    assert_eq!(m.tracks(), TrackSet::AudioOnly);
    assert_eq!(m.audio_units(), (134, 0));
}

#[test]
fn concert_repeated_outage_defers_video_until_stable_and_capacity_returns() {
    let idr = &frames()[0].2;
    let audio = v5_audio_block(1);
    let mut ts = declared().with_concert_audio(true);
    ts.on_audio(0, &v5_audio_block(60), NOW).expect("AAC");
    let mut index = 60u64;
    for n in 0..2 {
        let at = index * 1920;
        ts.on_video(at, Some(at), idr, NOW).expect("IDR");
        ts.on_audio(at, &audio, NOW).expect("promote");
        index += 1;
        assert_eq!(ts.muxer().expect("AV").tracks(), TrackSet::AudioVideo);
        ts.transport_gap(NOW);
        for _ in 0..50 {
            ts.on_audio(index * 1920, &audio, NOW)
                .expect("AAC during hold");
            index += 1;
        }
        index += 5;
        ts.pending = Update::default();
        ts.on_audio(index * 1920, &audio, NOW)
            .expect("damaged audio");
        assert!(ts.pending.media_loss, "report the hole to the recorder");
        index += 1;
        assert_eq!(ts.muxer().expect("fallback").tracks(), TrackSet::AudioOnly);
        assert_eq!(ts.concert_resume_after.is_some(), n == 1);
        for _ in 0..50 {
            ts.on_audio(index * 1920, &audio, NOW).expect("steady AAC");
            index += 1;
        }
    }
    ts.transport_gap(NOW);
    let until = ts.concert_resume_after.expect("repeat");
    let mut blocked = false;
    ts.defer_concert_picture(true);
    while index * 1920 < until as u64 + 90_000 {
        if index.is_multiple_of(20) {
            ts.defer_concert_picture(index * 1920 >= until as u64);
            ts.on_video(index * 1920, Some(index * 1920), idr, NOW)
                .expect("deferred IDR");
            blocked |= index * 1920 >= until as u64;
        }
        ts.on_audio(index * 1920, &audio, NOW)
            .expect("AAC continues");
        index += 1;
        assert_eq!(ts.muxer().expect("fallback").tracks(), TrackSet::AudioOnly);
    }
    assert!(blocked);
    ts.defer_concert_picture(false);
    ts.on_video(index * 1920, Some(index * 1920), idr, NOW)
        .expect("settled IDR");
    ts.on_audio(index * 1920, &audio, NOW)
        .expect("resume video");
    ts.finish(NOW).expect("finish");
    let m = ts.muxer().expect("recovered");
    assert_eq!(m.tracks(), TrackSet::AudioVideo);
    assert_eq!(m.audio_units(), (index + 1 - 10, 0));
    crate::playlist::RuleCheck::default()
        .check(&crate::playlist::media(m, "p"))
        .expect("valid transition");
}

#[test]
fn concert_resume_after_mixed_programme_can_serve_aac_without_another_idr() {
    let mut first = TsIngest::new(MuxerConfig::default()).with_concert_audio(true);
    first.push(FIXTURE, NOW).expect("first programme");
    first.finish(NOW).expect("first EOF");
    let old = first.take_muxer().expect("existing presentation");
    assert_eq!(old.tracks(), TrackSet::AudioVideo);
    let sealed = old.audio_units().0;
    let epoch = old.current_initialization_id();
    let mut next = TsIngest::resume(MuxerConfig::default(), old).with_concert_audio(true);
    next.es
        .declare_tracks(TrackSet::AudioVideo, NOW)
        .expect("mixed PMT");
    next.on_audio(0, &v5_audio_block(80), NOW)
        .expect("AAC after reconnect");
    next.finish(NOW).expect("second EOF");
    let m = next.muxer().expect("programme");
    assert_eq!(m.tracks(), TrackSet::AudioOnly);
    assert_eq!(m.current_initialization_id(), epoch + 1);
    assert_eq!(m.audio_units(), (sealed + 80, 0));
    crate::playlist::RuleCheck::default()
        .check(&crate::playlist::media(m, "p"))
        .expect("valid reconnected playlist");
}
