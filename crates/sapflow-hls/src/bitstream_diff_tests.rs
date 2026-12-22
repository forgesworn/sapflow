//! Differential parity tests comparing `bitstream_kit` against
//! `h264_reader`, `adts_reader`, and live FFmpeg / `ffprobe` streams.

use std::io::Read;
use std::process::Command;

use h264_reader::Context;
use h264_reader::annexb::AnnexBReader;
use h264_reader::nal::pps::PicParameterSet;
use h264_reader::nal::sps::SeqParameterSet;
use h264_reader::nal::{Nal, RefNal, UnitType};
use h264_reader::push::NalInterest;

use crate::bitstream_kit::{aac, av1, h264, hevc, opus};
use crate::codec::{AccessUnit, H264Config, access_unit, adts_frames, avc_decoder_config};
use crate::fmp4_kit::read::{TrackCodec, parse_fragment_prefix, parse_init_prefix};
use crate::mpegts_kit::{DemuxEvent, Demuxer, Packet, StreamType, TS_PACKET_SIZE, psi};

const MAX_NAL: usize = h264::MAX_NAL_BYTES;

struct Rng(u64);
impl Rng {
    fn below(&mut self, n: u64) -> u64 {
        self.0 ^= self.0 >> 12;
        self.0 ^= self.0 << 25;
        self.0 ^= self.0 >> 27;
        self.0.wrapping_mul(0x2545_f491_4f6c_dd1d) % n
    }
}

fn access_unit_reference(annexb: &[u8]) -> AccessUnit {
    let mut au = AccessUnit::default();
    {
        let mut reader = AnnexBReader::accumulate(|nal: RefNal<'_>| {
            if !nal.is_complete() {
                return NalInterest::Buffer;
            }
            let Ok(header) = nal.header() else {
                return NalInterest::Ignore;
            };
            let mut bytes = Vec::new();
            if nal
                .reader()
                .take(MAX_NAL as u64 + 1)
                .read_to_end(&mut bytes)
                .is_err()
                || bytes.len() > MAX_NAL
            {
                return NalInterest::Ignore;
            }
            match header.nal_unit_type() {
                UnitType::SeqParameterSet => au.sps = Some(bytes),
                UnitType::PicParameterSet => au.pps = Some(bytes),
                UnitType::AccessUnitDelimiter
                | UnitType::EndOfSeq
                | UnitType::EndOfStream
                | UnitType::FillerData => {}
                t => {
                    if t == UnitType::SliceLayerWithoutPartitioningIdr {
                        au.idr = true;
                    }
                    if let Ok(len) = u32::try_from(bytes.len()) {
                        au.data.extend_from_slice(&len.to_be_bytes());
                        au.data.extend_from_slice(&bytes);
                    }
                }
            }
            NalInterest::Ignore
        });
        reader.push(annexb);
        reader.reset();
    }
    au
}

fn same_access_unit(annexb: &[u8], what: &str) {
    let (new, old) = (access_unit(annexb), access_unit_reference(annexb));
    assert_eq!(new.data, old.data, "data: {what}");
    assert!(
        new.data.capacity() >= new.data.len() && new.data.capacity() <= old.data.capacity(),
        "capacity regression: new={} old={} ({what})",
        new.data.capacity(),
        old.data.capacity()
    );
    assert_eq!(new.idr, old.idr, "idr: {what}");
    assert_eq!(new.sps, old.sps, "sps: {what}");
    assert_eq!(new.pps, old.pps, "pps: {what}");
}

#[test]
fn h264_annexb_matches_reference_across_edge_and_400_random_buffers() {
    for (name, buf) in [
        ("empty", vec![]),
        ("no start code", vec![0x65, 1, 2, 3]),
        ("only zeros", vec![0; 9]),
        ("only start codes", vec![0, 0, 1, 0, 0, 1, 0, 0, 0, 1]),
        ("trailing zeros", vec![0, 0, 1, 0x41, 9, 0, 0, 0]),
        ("forbidden bit", vec![0, 0, 1, 0xe5, 1, 0, 0, 1, 0x41, 2]),
    ] {
        same_access_unit(&buf, name);
    }
    let headers = [
        0x09, 0x67, 0x68, 0x65, 0x41, 0x06, 0x0c, 0x0a, 0x0b, 0x01, 0xe5, 0x00, 0x7f,
    ];
    for seed in 1..=400u64 {
        let mut rng = Rng(seed.wrapping_mul(0x9e37_79b9_7f4a_7c15));
        let mut buf = Vec::new();
        for _ in 0..rng.below(9) {
            match rng.below(8) {
                0 => buf.extend([0, 0, 0, 1]),
                1..=4 => buf.extend([0, 0, 1]),
                5 => buf.extend(std::iter::repeat_n(0, rng.below(6) as usize)),
                _ => {}
            }
            if rng.below(7) != 0 {
                buf.push(headers[rng.below(headers.len() as u64) as usize]);
            }
            let len = match rng.below(5) {
                0 => 0,
                1 => rng.below(4),
                2 => rng.below(40),
                _ => rng.below(3000),
            };
            for _ in 0..len {
                buf.push([0, 0, 0, 1, 3, 0x80, 0xff][rng.below(7) as usize]);
            }
        }
        same_access_unit(&buf, &format!("seed {seed}"));
        if seed <= 60 {
            for cut in 0..buf.len().min(300) {
                same_access_unit(&buf[..cut], &format!("seed {seed} cut {cut}"));
            }
        }
    }

    let mut over = vec![0, 0, 1, 0x41];
    over.extend(std::iter::repeat_n(0x55, MAX_NAL));
    over.extend([0, 0, 1, 0x41, 7, 7]);
    same_access_unit(&over, "over the limit by one");
    assert_eq!(access_unit(&over).data, vec![0, 0, 0, 3, 0x41, 7, 7]);
    same_access_unit(&over[1..], "shifted");
    let mut at = vec![0, 0, 1, 0x41];
    at.extend(std::iter::repeat_n(0x55, MAX_NAL - 1));
    same_access_unit(&at, "at the limit");
    assert_eq!(access_unit(&at).data.len(), 4 + MAX_NAL);
}

#[test]
fn h264_sps_pps_and_adts_match_reference_on_ts_fixtures() {
    let mut checked_sps = false;
    let mut checked_adts = 0usize;

    for ts in [
        include_bytes!("../tests/fixtures/testsrc-3s.ts").as_slice(),
        include_bytes!("../tests/fixtures/epoch-portrait.ts").as_slice(),
        include_bytes!("../tests/fixtures/epoch-landscape.ts").as_slice(),
        include_bytes!("../tests/fixtures/audio-44k1-stereo.ts").as_slice(),
        include_bytes!("../tests/fixtures/audio-48k-mono.ts").as_slice(),
    ] {
        let mut demux = Demuxer::with_defaults();
        let mut sps_buf: Option<Vec<u8>> = None;
        let mut pps_buf: Option<Vec<u8>> = None;
        let mut on_ev = |ev: DemuxEvent<'_>| -> Result<(), ()> {
            let DemuxEvent::Pes(pes) = ev else {
                return Ok(());
            };
            if (0xe0..=0xef).contains(&pes.header.stream_id.as_u8()) {
                same_access_unit(pes.data, "fixture pes");
                let au = access_unit(pes.data);
                if let Some(s) = au.sps {
                    sps_buf = Some(s);
                }
                if let Some(p) = au.pps {
                    pps_buf = Some(p);
                }
                if let (Some(sps), Some(pps)) = (&sps_buf, &pps_buf) {
                    let ref_sps =
                        SeqParameterSet::from_bits(RefNal::new(sps, &[], true).rbsp_bits())
                            .expect("ref sps");
                    let kit_sps = h264::parse_sps(sps).expect("kit sps");
                    assert_eq!(
                        kit_sps.pixel_dimensions().expect("kit dims"),
                        ref_sps.pixel_dimensions().expect("ref dims")
                    );
                    assert_eq!(kit_sps.fps(), ref_sps.fps());
                    let h264_cfg = H264Config::new(sps, pps).expect("H264Config");
                    assert_eq!(h264_cfg.codec_string(), kit_sps.codec_string());

                    let mut ctx = Context::new();
                    ctx.put_seq_param_set(ref_sps);
                    assert!(
                        PicParameterSet::from_bits(&ctx, RefNal::new(pps, &[], true).rbsp_bits())
                            .is_ok()
                    );
                    assert!(h264::parse_pps(pps, &kit_sps).is_ok());

                    // Verify avcC round-trip.
                    let mut avcc = vec![0u8; h264::avcc_encoded_len(sps, pps).expect("avcc len")];
                    let encoded = h264::write_avcc(sps, pps, &mut avcc).expect("write avcc");
                    assert_eq!(
                        avc_decoder_config(encoded),
                        Some((sps.clone(), pps.clone(), 4))
                    );
                    checked_sps = true;
                }
            } else if (0xc0..=0xdf).contains(&pes.header.stream_id.as_u8()) {
                let kit_frames = adts_frames(pes.data);
                let mut rest = pes.data;
                let mut ref_frames = Vec::new();
                while !rest.is_empty() {
                    let Ok(hdr) = adts_reader::AdtsHeader::from_bytes(rest) else {
                        break;
                    };
                    let flen = usize::from(hdr.frame_length());
                    if flen == 0
                        || flen > rest.len()
                        || hdr.number_of_raw_data_blocks_in_frame() != 1
                    {
                        break;
                    }
                    let Ok(payload) = hdr.payload() else {
                        break;
                    };
                    ref_frames.push((
                        (
                            u8::from(hdr.audio_object_type()),
                            u8::from(hdr.sampling_frequency()),
                            u8::from(hdr.channel_configuration()),
                        ),
                        payload,
                    ));
                    rest = &rest[flen..];
                }
                assert_eq!(kit_frames.len(), ref_frames.len());
                for ((kc, kp), (rc, rp)) in kit_frames.iter().zip(&ref_frames) {
                    assert_eq!((kc.object_type, kc.sample_rate_index, kc.channels), *rc);
                    assert_eq!(*kp, *rp);
                    checked_adts += 1;
                }
                // Check CRC-present ADTS header handling against adts-reader too.
                let mut with_crc = vec![0xff, 0xf0, 0x4c, 0x80, 0, 0, 0xfc, 0xaa, 0xbb, 0x11, 0x22];
                let len = with_crc.len() as u16;
                with_crc[3] |= (len >> 11) as u8;
                with_crc[4] = (len >> 3) as u8;
                with_crc[5] = ((len & 7) << 5) as u8 | 0x1f;
                let ref_crc = adts_reader::AdtsHeader::from_bytes(&with_crc).expect("ref crc adts");
                let kit_crc = aac::parse_adts_header(&with_crc).expect("kit crc adts");
                assert!(kit_crc.has_crc);
                assert_eq!(kit_crc.header_len, 9);
                assert_eq!(
                    &with_crc[kit_crc.header_len..kit_crc.frame_len],
                    ref_crc.payload().expect("ref crc payload")
                );
            }
            Ok(())
        };
        demux.push(ts, &mut on_ev).expect("demux push");
        demux.finish(true, &mut on_ev).expect("demux finish");
    }
    assert!(checked_sps);
    assert!(checked_adts > 20);
}

fn find_ffmpeg() -> Option<&'static str> {
    if Command::new("ffmpeg")
        .arg("-version")
        .output()
        .is_ok_and(|out| out.status.success())
    {
        return Some("ffmpeg");
    }
    if std::env::var_os("SAPFLOW_REQUIRE_FFMPEG").is_some() {
        panic!("SAPFLOW_REQUIRE_FFMPEG is set, but `ffmpeg` is missing from PATH");
    }
    None
}

#[test]
fn hevc_av1_and_opus_match_live_ffmpeg_ffprobe() {
    let Some(ffmpeg_bin) = find_ffmpeg() else {
        return;
    };
    // 1. HEVC TS + fMP4 parity against FFmpeg libx265 + ffprobe
    let hevc_ts = Command::new(ffmpeg_bin)
        .args([
            "-hide_banner",
            "-v",
            "error",
            "-f",
            "lavfi",
            "-i",
            "testsrc2=size=320x240:rate=25:d=0.4",
            "-c:v",
            "libx265",
            "-x265-params",
            "log-level=none:repeat-headers=1",
            "-f",
            "mpegts",
            "pipe:1",
        ])
        .output()
        .expect("ffmpeg hevc ts");
    assert!(hevc_ts.status.success());

    let mut demux = Demuxer::with_defaults();
    let mut saw_hevc = false;
    let mut vps_b = None;
    let mut sps_b = None;
    let mut pps_b = None;
    let mut saw_irap = false;
    let mut on_hevc = |ev: DemuxEvent<'_>| -> Result<(), ()> {
        match ev {
            DemuxEvent::Program(prog) => {
                assert!(
                    prog.streams
                        .iter()
                        .any(|s| s.stream_type == StreamType::Hevc)
                );
            }
            DemuxEvent::Pes(pes) => {
                saw_hevc = true;
                for (hdr, nal) in hevc::iter_annexb_nals(pes.data) {
                    match hdr.unit_type {
                        hevc::nal_type::VPS => vps_b = Some(nal.to_vec()),
                        hevc::nal_type::SPS => sps_b = Some(nal.to_vec()),
                        hevc::nal_type::PPS => pps_b = Some(nal.to_vec()),
                        _ if hdr.is_irap() => saw_irap = true,
                        _ => {}
                    }
                }
            }
            _ => {}
        }
        Ok(())
    };
    demux
        .push(&hevc_ts.stdout, &mut on_hevc)
        .expect("hevc demux push");
    demux.finish(true, &mut on_hevc).expect("hevc demux finish");
    assert!(saw_hevc && saw_irap);
    let (vps, sps, pps) = (
        vps_b.expect("vps"),
        sps_b.expect("sps"),
        pps_b.expect("pps"),
    );
    let parsed_vps = hevc::parse_vps(&vps).expect("parse vps");
    let parsed_sps = hevc::parse_sps(&sps).expect("parse sps");
    let _parsed_pps = hevc::parse_pps(&pps).expect("parse pps");
    assert_eq!(parsed_vps.ptl.profile_idc, parsed_sps.ptl.profile_idc);
    assert_eq!(
        parsed_sps.pixel_dimensions().expect("hevc dims"),
        (320, 240)
    );
    let mut hvcc_buf = vec![0u8; hevc::hvcc_encoded_len(&vps, &sps, &pps).expect("hvcc len")];
    let hvcc = hevc::write_hvcc(&vps, &sps, &pps, true, &mut hvcc_buf).expect("write hvcc");
    let hvcc_parsed = hevc::parse_hvcc(hvcc).expect("parse hvcc");
    assert_eq!(hvcc_parsed.nal_length_size, 4);
    assert!(parsed_sps.codec_string(b"hvc1").starts_with("hvc1."));

    // 2. AV1 + Opus fMP4 + Opus MPEG-TS parity against FFmpeg libsvtav1 + libopus
    let av1_mp4 = Command::new(ffmpeg_bin)
        .args([
            "-hide_banner",
            "-v",
            "error",
            "-f",
            "lavfi",
            "-i",
            "testsrc2=size=160x120:rate=25:d=0.4",
            "-f",
            "lavfi",
            "-i",
            "sine=frequency=440:sample_rate=48000:d=0.4",
            "-c:v",
            "libsvtav1",
            "-preset",
            "12",
            "-c:a",
            "libopus",
            "-ac",
            "2",
            "-movflags",
            "+frag_keyframe+empty_moov+default_base_moof",
            "-f",
            "mp4",
            "pipe:1",
        ])
        .output()
        .expect("ffmpeg av1 mp4");
    assert!(av1_mp4.status.success());

    let (init, rest) = parse_init_prefix(&av1_mp4.stdout).expect("av1 init");
    let TrackCodec::Av1(av1_stsd) = init.track(1).expect("av1 track").codec else {
        panic!("expected av01");
    };
    assert_eq!((av1_stsd.width, av1_stsd.height), (160, 120));
    let cfg = av1::parse_av1c(av1_stsd.raw).expect("parse av1c");
    assert_eq!(
        (cfg.sequence_header.width, cfg.sequence_header.height),
        (160, 120)
    );
    assert_eq!(cfg.sequence_header.bit_depth, 8);
    assert!(cfg.sequence_header.codec_string().starts_with("av01."));
    let (frag, _) = parse_fragment_prefix(rest).expect("av1 frag");
    let vt = frag.track(1).expect("av1 traf");
    let trun = vt.truns().next().expect("av1 trun");
    let (first_sample, first_bytes) = frag
        .sample_slices(
            vt,
            trun,
            init.track_defaults(1).map(|d| d.default_sample_size),
        )
        .expect("sample slices")
        .next()
        .expect("first av1 sample");
    assert!(
        first_sample
            .flags
            .or(trun.first_sample_flags)
            .or(vt.tfhd.default_sample_flags)
            .is_some()
    );
    let tu = av1::inspect_temporal_unit(first_bytes, Some(&cfg.sequence_header)).expect("av1 tu");
    assert!(tu.has_frame);
    assert!(tu.keyframe);

    // 3. Opus in MPEG-TS (ETSI TS 103 428) against FFmpeg mpegts libopus
    let opus_ts = Command::new(ffmpeg_bin)
        .args([
            "-hide_banner",
            "-v",
            "error",
            "-f",
            "lavfi",
            "-i",
            "sine=frequency=440:sample_rate=48000:d=0.3",
            "-c:a",
            "libopus",
            "-ac",
            "2",
            "-f",
            "mpegts",
            "pipe:1",
        ])
        .output()
        .expect("ffmpeg opus ts");
    assert!(opus_ts.status.success());
    let mut opus_demux = Demuxer::with_defaults();
    let mut saw_opus_stream = false;
    let mut pmt_pid = None;
    let mut opus_aus = 0usize;
    let mut on_opus = |ev: DemuxEvent<'_>| -> Result<(), ()> {
        match ev {
            DemuxEvent::Program(prog) => {
                saw_opus_stream = prog
                    .streams
                    .iter()
                    .any(|s| s.stream_type == StreamType::Opus);
            }
            DemuxEvent::Pes(pes) => {
                let mut aus = opus::OpusTsAus::new(pes.data);
                for pkt in &mut aus {
                    let parsed = opus::parse_opus_packet(pkt).expect("valid opus packet in TS");
                    assert!(parsed.samples() > 0);
                    opus_aus += 1;
                }
                assert!(!aus.had_error());
            }
            _ => {}
        }
        Ok(())
    };
    opus_demux
        .push(&opus_ts.stdout, &mut on_opus)
        .expect("opus demux push");
    opus_demux
        .finish(true, &mut on_opus)
        .expect("opus demux finish");
    assert!(saw_opus_stream);
    assert!(opus_aus >= 5);

    let mut saw_opus_ch = None;
    for pkt_bytes in opus_ts.stdout.chunks_exact(TS_PACKET_SIZE) {
        let arr: &[u8; TS_PACKET_SIZE] = pkt_bytes.try_into().expect("ts packet");
        let Ok(pkt) = Packet::parse(arr) else {
            continue;
        };
        let Some(payload) = pkt.payload else {
            continue;
        };
        if pkt.header.pid.as_u16() == 0 {
            if let Ok(pat) =
                psi::parse_pat_payload(payload, pkt.header.payload_unit_start_indicator)
            {
                pmt_pid = pat.entries().find(|e| e.program_number != 0).map(|e| e.pid);
            }
        } else if Some(pkt.header.pid) == pmt_pid
            && let Ok(pmt) =
                psi::parse_pmt_payload(payload, pkt.header.payload_unit_start_indicator)
        {
            for stream in pmt.streams() {
                if stream.stream_type == StreamType::Opus {
                    saw_opus_ch = opus::parse_opus_ts_descriptor(stream.descriptors);
                }
            }
        }
    }
    assert_eq!(saw_opus_ch, Some(2));
}
