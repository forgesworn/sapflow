//! Hardware-first zero-copy live ABR transcoding benchmark binary.
//!
//! Reads a generated H.264 fragmented MP4 source file, decodes and scales in GPU
//! memory (`VideoToolbox` + `IOSurface` + `Metal`-compatible buffers on macOS),
//! encodes a 2-rung H.264 ladder (`720p` + `480p`), packages both into LL-HLS
//! fragmented MP4 via `sapflow-hls`, and prints scalar metrics as JSON.

use std::env;
use std::fs;
use std::path::PathBuf;
use std::process;
use std::time::{Duration, Instant, SystemTime};

use sapflow_hls::codec::{H264Config, access_unit_avcc};
use sapflow_hls::fmp4_kit::read::{TrackCodec, parse_fragment_prefix, parse_init_prefix};
use sapflow_hls::{EsIngest, MuxerConfig, PartLookup};
use sapflow_transcode_ffi::{CodecKind, RenditionSpec, TranscodeSession, TranscodedSample};

fn arg_value(args: &[String], flag: &str) -> Option<String> {
    args.windows(2).find(|w| w[0] == flag).map(|w| w[1].clone())
}

fn arg_u32(args: &[String], flag: &str, default: u32) -> u32 {
    arg_value(args, flag)
        .and_then(|v| v.parse().ok())
        .unwrap_or(default)
}

fn collect_fmp4(muxer: &sapflow_hls::Muxer) -> Vec<u8> {
    let mut out = muxer.init().to_vec();
    for id in muxer.epoch_first_part_id()..muxer.next_part_id() {
        if let PartLookup::Found(p) = muxer.part(id) {
            out.extend_from_slice(&p.data);
        }
    }
    out
}

fn main() {
    let args: Vec<String> = env::args().collect();
    let Some(input_path) = arg_value(&args, "--input").map(PathBuf::from) else {
        eprintln!(
            "usage: hw-transcode-bench --input <fmp4> --out-720 <fmp4> --out-480 <fmp4> [--fps 30] [--kf 30] [--bitrate-720 2500000] [--bitrate-480 1200000]"
        );
        process::exit(2);
    };
    let out_720 = arg_value(&args, "--out-720")
        .map(PathBuf::from)
        .unwrap_or_else(|| PathBuf::from("/tmp/out_720.mp4"));
    let out_480 = arg_value(&args, "--out-480")
        .map(PathBuf::from)
        .unwrap_or_else(|| PathBuf::from("/tmp/out_480.mp4"));
    let fps = arg_u32(&args, "--fps", 30) as u16;
    let kf = arg_u32(&args, "--kf", 30) as u16;
    let bitrate_720 = arg_u32(&args, "--bitrate-720", 2_500_000);
    let bitrate_480 = arg_u32(&args, "--bitrate-480", 1_200_000);

    let total_start = Instant::now();
    let mp4 = fs::read(&input_path).expect("read input fmp4");
    let (init, mut rest) = parse_init_prefix(&mp4).expect("parse init segment");
    let track = init.tracks().next().expect("video track in init");
    let TrackCodec::Avc(avc) = track.codec else {
        panic!("expected H.264 avc1 source track");
    };
    let fallback_duration = init
        .track_defaults(track.track_id)
        .map(|d| d.default_sample_duration)
        .unwrap_or(3_000);
    let fallback_size = init
        .track_defaults(track.track_id)
        .map(|d| d.default_sample_size);

    let renditions = [
        RenditionSpec {
            id: 0,
            codec: CodecKind::H264,
            width: 1280,
            height: 720,
            bitrate_bps: bitrate_720,
            fps,
            keyframe_interval_frames: kf,
            allow_b_frames: false,
        },
        RenditionSpec {
            id: 1,
            codec: CodecKind::H264,
            width: 854,
            height: 480,
            bitrate_bps: bitrate_480,
            fps,
            keyframe_interval_frames: kf,
            allow_b_frames: false,
        },
    ];

    let transcode_start = Instant::now();
    let mut session = TranscodeSession::new(CodecKind::H264, avc.raw, &renditions)
        .expect("create hardware transcode session");

    let cfg = MuxerConfig {
        part_min: Duration::from_millis(200),
        segment_min: Duration::from_secs(1),
        ..MuxerConfig::default()
    };
    let mut ingests = [EsIngest::new(cfg), EsIngest::new(cfg)];
    for ing in &mut ingests {
        ing.set_expect_audio(false);
    }

    let now = SystemTime::UNIX_EPOCH;
    let timescale = u64::from(track.timescale.max(1));
    let mut input_frames = 0u64;
    let mut encoded_packets = 0u64;

    let mut feed_packet = |pkt: TranscodedSample| {
        let idx = usize::from(pkt.rendition_index);
        let mut au = access_unit_avcc(&pkt.sample_data, 4);
        au.idr = au.idr || pkt.keyframe;
        if let Some(ref cfg_bytes) = pkt.config_record {
            let h264 = sapflow_hls::codec::avc_decoder_config(cfg_bytes)
                .and_then(|(s, p, _)| H264Config::new(&s, &p).map(|_| (s, p)))
                .expect("valid output avcC");
            au.sps = Some(h264.0);
            au.pps = Some(h264.1);
        }
        ingests[idx]
            .video(pkt.dts_90khz, pkt.pts_90khz, au, now)
            .expect("mux output sample");
        encoded_packets += 1;
    };

    while !rest.is_empty() {
        if rest.len() >= 8 && &rest[4..8] == b"mfra" {
            break;
        }
        let (frag, next) = parse_fragment_prefix(rest).expect("parse fragment");
        rest = next;
        let Some(traf) = frag.track(track.track_id) else {
            continue;
        };
        let mut cursor = traf.base_media_decode_time.unwrap_or(0);
        for trun in traf.truns() {
            let slices = frag
                .sample_slices(traf, trun, fallback_size)
                .expect("sample slices");
            for (sample, payload) in slices {
                let dur = u64::from(
                    sample
                        .duration
                        .or(traf.tfhd.default_sample_duration)
                        .unwrap_or(fallback_duration),
                );
                let dts_90k = ((u128::from(cursor) * 90_000) / u128::from(timescale)) as i64;
                let pts_ticks =
                    (i128::from(cursor) + i128::from(sample.cts.unwrap_or(0))).max(0) as u128;
                let pts_90k = ((pts_ticks * 90_000) / u128::from(timescale)) as i64;
                let batch = session
                    .submit_frame(payload, pts_90k, dts_90k, input_frames == 0)
                    .expect("submit frame");
                for pkt in batch {
                    feed_packet(pkt);
                }
                cursor = cursor.saturating_add(dur);
                input_frames += 1;
            }
        }
    }

    for pkt in session.flush().expect("flush session") {
        feed_packet(pkt);
    }
    let transcode_wall_ms = transcode_start.elapsed().as_secs_f64() * 1000.0;

    let bytes_720 = collect_fmp4(ingests[0].muxer().expect("720p muxer"));
    let bytes_480 = collect_fmp4(ingests[1].muxer().expect("480p muxer"));
    fs::write(&out_720, &bytes_720).expect("write 720p output");
    fs::write(&out_480, &bytes_480).expect("write 480p output");

    let telemetry = session.telemetry();
    let total_wall_ms = total_start.elapsed().as_secs_f64() * 1000.0;
    let secs = (transcode_wall_ms / 1000.0).max(1e-6);

    println!(
        "{{\"input_frames\":{},\"encoded_packets\":{},\"frames_decoded\":{},\"frames_encoded\":{},\"hardware_accelerated\":{},\"zero_copy_surface\":{},\"metal_compatible_surfaces\":{},\"gpu_surface_transfers\":{},\"transcode_wall_ms\":{:.3},\"total_wall_ms\":{:.3},\"fps_in\":{:.2},\"fps_out_total\":{:.2},\"out_720_bytes\":{},\"out_480_bytes\":{}}}",
        input_frames,
        encoded_packets,
        telemetry.frames_decoded,
        telemetry.frames_encoded,
        telemetry.hardware_accelerated,
        telemetry.zero_copy_surface,
        telemetry.metal_compatible_surfaces,
        telemetry.gpu_surface_transfers,
        transcode_wall_ms,
        total_wall_ms,
        input_frames as f64 / secs,
        telemetry.frames_encoded as f64 / secs,
        bytes_720.len(),
        bytes_480.len(),
    );
}
