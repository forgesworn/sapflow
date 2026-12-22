//! Paired zero-copy `fmp4-kit::read` vs `mp4-atom` parse benchmark.
//!
//! Compares `sapflow_hls::fmp4_kit::read` against `mp4_atom` on synthetic
//! initialisation segments and fragmented parts with identical field walks
//! and sample-payload checksums. Supports `--only` mode for Linux heap
//! allocation measurement under an external allocator wrapper.

#![forbid(unsafe_code)]

use std::hint::black_box;
use std::time::{Duration, Instant};

use bytes::Bytes;
use mp4_atom::{Codec, Decode, Ftyp, Mdat, Moof, Moov};
use sapflow_hls::codec::{AacConfig, AudioConfig, H264Config, OpusConfig};
use sapflow_hls::fmp4::{
    AUDIO_TRACK, Sample, TrackRun, VIDEO_TRACK, encode_part, init_segment,
    init_segment_for_audio_tracks, init_segment_for_native_recording,
};
use sapflow_hls::fmp4_kit::read::{TrackCodec, parse_fragment, parse_init};
use sapflow_hls::recording_timing::RecordingPresentation;

#[derive(Clone, Copy)]
enum Kind {
    Init,
    Fragment,
}

struct Workload {
    name: &'static str,
    kind: Kind,
    default_batch: usize,
    bytes: Vec<u8>,
}

fn sample_h264() -> H264Config {
    H264Config {
        width: 1280,
        height: 720,
        sps: vec![0x67, 0x4d, 0x40, 0x1f, 0x9a, 0x64, 0x05, 0x01],
        pps: vec![0x68, 0xef, 0xbc, 0x80],
        fps: Some(30.0),
    }
}

fn sample_aac(channels: u8) -> AacConfig {
    AacConfig {
        object_type: 2,
        sample_rate_index: 3,
        sample_rate: 48_000,
        channels,
    }
}

fn synthetic_payload(len: usize, seed: u8) -> Bytes {
    let mut buf = vec![0u8; len];
    if len >= 4 {
        let n = (len - 4) as u32;
        buf[0..4].copy_from_slice(&n.to_be_bytes());
    }
    for (i, b) in buf.iter_mut().enumerate().skip(4) {
        *b = seed.wrapping_add((i as u8).wrapping_mul(31));
    }
    Bytes::from(buf)
}

fn build_workloads() -> Vec<Workload> {
    let video = sample_h264();
    let aac_stereo = sample_aac(2);
    let aac_mono = sample_aac(1);
    let opus = OpusConfig::new(2).expect("stereo opus");
    let pres = RecordingPresentation {
        audio_start: 1024,
        audio_frames: 1024 * 250,
        leading_frames: 2112,
        trailing_frames: 307,
        video_start: Some(90_000),
        video_end: Some(90_000 * 6),
    };

    let init_h264_aac = init_segment(&video, Some(&aac_stereo)).to_vec();
    let init_h264_opus = init_segment_for_audio_tracks(
        Some(&video),
        Some(&AudioConfig::Opus(opus)),
        Duration::from_secs(10),
    )
    .expect("h264+opus init")
    .to_vec();
    let init_edited = init_segment_for_native_recording(Some(&video), &aac_mono, &pres)
        .expect("edited init")
        .to_vec();

    let aac_200: Vec<Sample> = (0..10)
        .map(|i| Sample {
            duration: 1024,
            cts: 0,
            sync: true,
            data: synthetic_payload(200, 0x10 + i),
        })
        .collect();
    let aac_256: Vec<Sample> = (0..10)
        .map(|i| Sample {
            duration: 1024,
            cts: 0,
            sync: true,
            data: synthetic_payload(256, 0x20 + i),
        })
        .collect();

    let frag_audio_only = encode_part(
        1,
        &[TrackRun {
            track_id: AUDIO_TRACK,
            base_time: 48_000,
            samples: &aac_200,
        }],
    )
    .to_vec();

    let mut v_720p = Vec::with_capacity(6);
    v_720p.push(Sample {
        duration: 3000,
        cts: 0,
        sync: true,
        data: synthetic_payload(32 * 1024, 0x65),
    });
    for i in 1..6 {
        v_720p.push(Sample {
            duration: 3000,
            cts: (i as i32) * 500,
            sync: false,
            data: synthetic_payload(8 * 1024, 0x41 + i),
        });
    }
    let frag_mixed_720p = encode_part(
        2,
        &[
            TrackRun {
                track_id: VIDEO_TRACK,
                base_time: 90_000,
                samples: &v_720p,
            },
            TrackRun {
                track_id: AUDIO_TRACK,
                base_time: 48_000,
                samples: &aac_256,
            },
        ],
    )
    .to_vec();

    let mut v_large = Vec::with_capacity(6);
    v_large.push(Sample {
        duration: 3000,
        cts: 0,
        sync: true,
        data: synthetic_payload(512 * 1024, 0x77),
    });
    for i in 1..6 {
        v_large.push(Sample {
            duration: 3000,
            cts: (i as i32) * 500,
            sync: false,
            data: synthetic_payload(16 * 1024, 0x51 + i),
        });
    }
    let frag_large_idr = encode_part(
        3,
        &[
            TrackRun {
                track_id: VIDEO_TRACK,
                base_time: 108_000,
                samples: &v_large,
            },
            TrackRun {
                track_id: AUDIO_TRACK,
                base_time: 58_240,
                samples: &aac_256,
            },
        ],
    )
    .to_vec();

    vec![
        Workload {
            name: "init_h264_aac",
            kind: Kind::Init,
            default_batch: 5000,
            bytes: init_h264_aac,
        },
        Workload {
            name: "init_h264_opus",
            kind: Kind::Init,
            default_batch: 5000,
            bytes: init_h264_opus,
        },
        Workload {
            name: "init_edited",
            kind: Kind::Init,
            default_batch: 5000,
            bytes: init_edited,
        },
        Workload {
            name: "frag_audio_only",
            kind: Kind::Fragment,
            default_batch: 5000,
            bytes: frag_audio_only,
        },
        Workload {
            name: "frag_mixed_720p",
            kind: Kind::Fragment,
            default_batch: 1000,
            bytes: frag_mixed_720p,
        },
        Workload {
            name: "frag_large_idr",
            kind: Kind::Fragment,
            default_batch: 200,
            bytes: frag_large_idr,
        },
    ]
}

#[inline(never)]
fn digest_bytes(acc: u64, bytes: &[u8]) -> u64 {
    let mut h = acc.wrapping_add(bytes.len() as u64);
    if let (Some(&first), Some(&last)) = (bytes.first(), bytes.last()) {
        h = h
            .wrapping_mul(0x9e37_79b9_7f4a_7c15)
            .wrapping_add(u64::from(first))
            ^ (u64::from(last) << 8);
    }
    h
}

#[inline(never)]
fn parse_kit_init(bytes: &[u8]) -> u64 {
    let init = parse_init(bytes).expect("kit init");
    let mut acc = init.timescale as u64 ^ init.duration ^ init.mehd_duration.unwrap_or(0);
    for t in init.tracks() {
        acc = acc
            .wrapping_mul(31)
            .wrapping_add(t.track_id as u64)
            .wrapping_add(t.timescale as u64)
            .wrapping_add(t.width as u64)
            .wrapping_add(t.height as u64);
        match t.codec {
            TrackCodec::Avc(c) => {
                acc = digest_bytes(acc, c.sps);
                acc = digest_bytes(acc, c.pps);
            }
            TrackCodec::Hevc(c) => {
                acc = digest_bytes(acc, c.vps);
                acc = digest_bytes(acc, c.sps);
                acc = digest_bytes(acc, c.pps);
            }
            TrackCodec::Av1(c) => {
                acc = digest_bytes(acc, c.config_obus);
            }
            TrackCodec::Aac(c) => {
                acc = acc.wrapping_add(c.channels as u64);
                acc = digest_bytes(acc, c.audio_specific_config);
            }
            TrackCodec::Opus(c) => {
                acc = acc
                    .wrapping_add(c.channels as u64)
                    .wrapping_add(c.input_sample_rate as u64);
            }
            TrackCodec::Unknown(k) => {
                acc = acc.wrapping_add(u32::from_be_bytes(k) as u64);
            }
        }
    }
    acc
}

#[inline(never)]
fn parse_atom_init(bytes: &[u8]) -> u64 {
    let mut cur = bytes;
    let _ftyp = Ftyp::decode(&mut cur).expect("atom ftyp");
    let moov = Moov::decode(&mut cur).expect("atom moov");
    let mehd = moov
        .mvex
        .as_ref()
        .and_then(|m| m.mehd.as_ref())
        .map(|m| m.fragment_duration)
        .unwrap_or(0);
    let mut acc = moov.mvhd.timescale as u64 ^ moov.mvhd.duration ^ mehd;
    for t in &moov.trak {
        acc = acc
            .wrapping_mul(31)
            .wrapping_add(t.tkhd.track_id as u64)
            .wrapping_add(t.mdia.mdhd.timescale as u64)
            .wrapping_add(t.tkhd.width.integer() as u64)
            .wrapping_add(t.tkhd.height.integer() as u64);
        if let Some(codec) = t.mdia.minf.stbl.stsd.codecs.first() {
            match codec {
                Codec::Avc1(c) => {
                    if let Some(sps) = c.avcc.sequence_parameter_sets.first() {
                        acc = digest_bytes(acc, sps);
                    }
                    if let Some(pps) = c.avcc.picture_parameter_sets.first() {
                        acc = digest_bytes(acc, pps);
                    }
                }
                Codec::Mp4a(c) => {
                    acc = acc.wrapping_add(c.audio.channel_count as u64);
                    if let Some(spec) = &c.esds.es_desc.dec_config.dec_specific {
                        acc = digest_bytes(acc, &spec.raw);
                    }
                }
                Codec::Opus(c) => {
                    acc = acc
                        .wrapping_add(c.dops.output_channel_count as u64)
                        .wrapping_add(c.dops.input_sample_rate as u64);
                }
                _ => {}
            }
        }
    }
    acc
}

#[inline(never)]
fn parse_kit_frag(bytes: &[u8]) -> u64 {
    let frag = parse_fragment(bytes).expect("kit frag");
    let mut acc = frag.sequence_number as u64;
    for traf in frag.tracks() {
        acc = acc
            .wrapping_mul(31)
            .wrapping_add(traf.tfhd.track_id as u64)
            .wrapping_add(traf.base_media_decode_time.unwrap_or(0));
        for trun in traf.truns() {
            let slices = frag.sample_slices(traf, trun, None).expect("slices");
            for (sample, payload) in slices {
                acc = acc
                    .wrapping_add(sample.duration.unwrap_or(0) as u64)
                    .wrapping_add(sample.cts.unwrap_or(0) as u64);
                acc = digest_bytes(acc, payload);
            }
        }
    }
    acc
}

#[inline(never)]
fn parse_atom_frag(bytes: &[u8]) -> u64 {
    let mut cur = bytes;
    let moof = Moof::decode(&mut cur).expect("atom moof");
    let moof_len = bytes.len() - cur.len();
    let mdat_header_len = 8usize;
    let mdat_offset = moof_len + mdat_header_len;
    let mdat = Mdat::decode(&mut cur).expect("atom mdat");
    let mut acc = moof.mfhd.sequence_number as u64;
    for traf in &moof.traf {
        acc = acc
            .wrapping_mul(31)
            .wrapping_add(traf.tfhd.track_id as u64)
            .wrapping_add(
                traf.tfdt
                    .as_ref()
                    .map(|t| t.base_media_decode_time)
                    .unwrap_or(0),
            );
        for trun in &traf.trun {
            let mut offset = usize::try_from(trun.data_offset.unwrap_or(mdat_offset as i32))
                .expect("offset")
                - mdat_offset;
            for sample in &trun.samples {
                let sz = sample.size.or(traf.tfhd.default_sample_size).expect("size") as usize;
                let payload = &mdat.data[offset..offset + sz];
                offset += sz;
                acc = acc
                    .wrapping_add(sample.duration.unwrap_or(0) as u64)
                    .wrapping_add(sample.cts.unwrap_or(0) as u64);
                acc = digest_bytes(acc, payload);
            }
        }
    }
    acc
}

fn run_once(kind: Kind, use_kit: bool, bytes: &[u8]) -> u64 {
    match (kind, use_kit) {
        (Kind::Init, true) => parse_kit_init(black_box(bytes)),
        (Kind::Init, false) => parse_atom_init(black_box(bytes)),
        (Kind::Fragment, true) => parse_kit_frag(black_box(bytes)),
        (Kind::Fragment, false) => parse_atom_frag(black_box(bytes)),
    }
}

fn measure_batch(kind: Kind, use_kit: bool, bytes: &[u8], batch: usize) -> f64 {
    let start = Instant::now();
    let mut sink = 0u64;
    for _ in 0..batch {
        sink ^= run_once(kind, use_kit, bytes);
    }
    black_box(sink);
    start.elapsed().as_nanos() as f64 / batch as f64
}

fn percentile(sorted: &[f64], num: usize, den: usize) -> f64 {
    if sorted.is_empty() {
        return 0.0;
    }
    let idx = ((sorted.len() - 1) * num) / den;
    sorted[idx]
}

fn main() {
    let mut pairs = 24usize;
    let mut only: Option<String> = None;
    let mut workload_filter: Option<String> = None;
    let mut iters: Option<usize> = None;

    let mut args = std::env::args().skip(1);
    while let Some(arg) = args.next() {
        match arg.as_str() {
            "--pairs" => {
                pairs = args.next().expect("--pairs value").parse().expect("u64");
            }
            "--only" => {
                only = Some(args.next().expect("--only value"));
            }
            "--workload" => {
                workload_filter = Some(args.next().expect("--workload value"));
            }
            "--iters" => {
                iters = Some(args.next().expect("--iters value").parse().expect("usize"));
            }
            other => panic!("unknown argument {other}"),
        }
    }

    let workloads = build_workloads();
    for w in &workloads {
        let k = run_once(w.kind, true, &w.bytes);
        let a = run_once(w.kind, false, &w.bytes);
        assert_eq!(k, a, "checksum mismatch on {}", w.name);
    }

    if let Some(engine) = only {
        let use_kit = match engine.as_str() {
            "kit" => true,
            "mp4-atom" => false,
            other => panic!("--only must be kit or mp4-atom, got {other}"),
        };
        let target_name = workload_filter.as_deref().unwrap_or("init_h264_aac");
        let w = workloads
            .iter()
            .find(|w| w.name == target_name)
            .unwrap_or_else(|| panic!("unknown workload {target_name}"));
        let count = iters.unwrap_or(w.default_batch);
        let t0 = Instant::now();
        let mut acc = 0u64;
        for _ in 0..count {
            acc ^= run_once(w.kind, use_kit, &w.bytes);
        }
        let elapsed_ns = t0.elapsed().as_nanos();
        black_box(acc);
        println!(
            "{{\"engine\":\"{engine}\",\"workload\":\"{}\",\"iters\":{count},\"ns_per_call\":{:.2}}}",
            w.name,
            elapsed_ns as f64 / count as f64
        );
        return;
    }

    println!("{{");
    println!("  \"pairs\": {pairs},");
    println!("  \"workloads\": [");
    for (idx, w) in workloads.iter().enumerate() {
        let cold_kit = measure_batch(w.kind, true, &w.bytes, 1);
        let cold_atom = measure_batch(w.kind, false, &w.bytes, 1);

        // Short warm-up
        let _ = measure_batch(w.kind, true, &w.bytes, 32);
        let _ = measure_batch(w.kind, false, &w.bytes, 32);

        let mut kit_samples = Vec::with_capacity(pairs);
        let mut atom_samples = Vec::with_capacity(pairs);
        let mut kit_wins = 0usize;
        for p in 0..pairs {
            let (k_ns, a_ns) = if p % 2 == 0 {
                let k = measure_batch(w.kind, true, &w.bytes, w.default_batch);
                let a = measure_batch(w.kind, false, &w.bytes, w.default_batch);
                (k, a)
            } else {
                let a = measure_batch(w.kind, false, &w.bytes, w.default_batch);
                let k = measure_batch(w.kind, true, &w.bytes, w.default_batch);
                (k, a)
            };
            if k_ns < a_ns {
                kit_wins += 1;
            }
            kit_samples.push(k_ns);
            atom_samples.push(a_ns);
        }
        kit_samples.sort_by(|a, b| a.total_cmp(b));
        atom_samples.sort_by(|a, b| a.total_cmp(b));
        let k_p50 = percentile(&kit_samples, 1, 2);
        let k_p99 = percentile(&kit_samples, 99, 100);
        let a_p50 = percentile(&atom_samples, 1, 2);
        let a_p99 = percentile(&atom_samples, 99, 100);
        let speedup = a_p50 / k_p50;
        let comma = if idx + 1 == workloads.len() { "" } else { "," };
        println!(
            "    {{\"name\":\"{}\",\"bytes\":{},\"batch\":{},\"cold_kit_ns\":{:.1},\"cold_atom_ns\":{:.1},\"kit_p50_ns\":{:.2},\"kit_p99_ns\":{:.2},\"atom_p50_ns\":{:.2},\"atom_p99_ns\":{:.2},\"speedup\":{:.2},\"kit_wins\":{}}}{}",
            w.name,
            w.bytes.len(),
            w.default_batch,
            cold_kit,
            cold_atom,
            k_p50,
            k_p99,
            a_p50,
            a_p99,
            speedup,
            kit_wins,
            comma
        );
    }
    println!("  ]");
    println!("}}");
}
