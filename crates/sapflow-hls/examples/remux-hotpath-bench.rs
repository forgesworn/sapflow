//! Isolated remux hot-path micro-benchmark for Milestone 1.
//!
//! Measures each stage of Sapflow's live remux pipeline on generated TS, FLV
//! and H.264+Opus fixtures so bottlenecks across `mpeg2ts`, `h264-reader`,
//! `adts-reader`, AVCC framing, `fmp4-kit`, and full `TsIngest`/`FlvIngest`
//! can be ranked by time and (under Linux LD_PRELOAD) exact heap allocations.

use std::error::Error;
use std::fs;
use std::hint::black_box;
use std::path::PathBuf;
use std::time::{Duration, Instant, SystemTime};

use bytes::Bytes;
use h264_reader::annexb::AnnexBReader;
use h264_reader::nal::sps::SeqParameterSet as LegacySps;
use h264_reader::nal::{
    Nal as LegacyNal, NalHeader as LegacyNalHeader, RefNal as LegacyRefNal,
    UnitType as LegacyUnitType,
};
use h264_reader::push::NalFragmentHandler;
use mpeg2ts::pes::{PesPacketReader, ReadPesPacket};
use mpeg2ts::ts::TsPacketReader;
use sapflow_hls::bitstream_kit::{av1, hevc};
use sapflow_hls::codec::{
    self, AAC_FRAME_SAMPLES, AacConfig, AccessUnit, H264Config, OPUS_SAMPLE_RATE, OpusConfig,
    opus_packet,
};
use sapflow_hls::fmp4::{self, AUDIO_TRACK, Sample, TrackRun, VIDEO_TRACK};
use sapflow_hls::muxer::Muxer;
use sapflow_hls::time::{Unwrapper, signed_delta};
use sapflow_hls::{EsIngest, FlvIngest, MuxerConfig, PartLookup, TsIngest};
use sha2::{Digest, Sha256};

const NOW: SystemTime = SystemTime::UNIX_EPOCH;
const TS_CHUNK: usize = 7 * 188;

#[derive(Clone, Copy, PartialEq, Eq)]
enum Stage {
    All,
    TsDemux,
    TsDemuxMpeg2ts,
    H264Annexb,
    H264AnnexbLegacy,
    Adts,
    AdtsLegacy,
    Avcc,
    Fmp4Write,
    TsFull,
    FlvFull,
    OpusFmp4,
    HevcAnnexb,
    Av1Obu,
}

impl Stage {
    fn parse(s: &str) -> Result<Self, Box<dyn Error>> {
        match s {
            "all" => Ok(Self::All),
            "ts-demux" => Ok(Self::TsDemux),
            "ts-demux-mpeg2ts" => Ok(Self::TsDemuxMpeg2ts),
            "h264-annexb" => Ok(Self::H264Annexb),
            "h264-annexb-legacy" => Ok(Self::H264AnnexbLegacy),
            "adts" => Ok(Self::Adts),
            "adts-legacy" => Ok(Self::AdtsLegacy),
            "avcc" => Ok(Self::Avcc),
            "fmp4-write" => Ok(Self::Fmp4Write),
            "ts-full" => Ok(Self::TsFull),
            "flv-full" => Ok(Self::FlvFull),
            "opus-fmp4" => Ok(Self::OpusFmp4),
            "hevc-annexb" => Ok(Self::HevcAnnexb),
            "av1-obu" => Ok(Self::Av1Obu),
            _ => Err(format!("unknown stage: {s}").into()),
        }
    }
}

struct Args {
    ts: Option<PathBuf>,
    flv: Option<PathBuf>,
    opus_raw: Option<PathBuf>,
    hevc_ts: Option<PathBuf>,
    av1_flv: Option<PathBuf>,
    stage: Stage,
    warmup: u32,
    rounds: u32,
    dump_ts_fmp4: Option<PathBuf>,
    dump_flv_fmp4: Option<PathBuf>,
    dump_opus_fmp4: Option<PathBuf>,
}

fn parse_args() -> Result<Args, Box<dyn Error>> {
    let mut out = Args {
        ts: None,
        flv: None,
        opus_raw: None,
        hevc_ts: None,
        av1_flv: None,
        stage: Stage::All,
        warmup: 2,
        rounds: 20,
        dump_ts_fmp4: None,
        dump_flv_fmp4: None,
        dump_opus_fmp4: None,
    };
    let mut args = std::env::args().skip(1);
    while let Some(arg) = args.next() {
        match arg.as_str() {
            "--ts" => out.ts = Some(PathBuf::from(args.next().ok_or("missing --ts")?)),
            "--flv" => out.flv = Some(PathBuf::from(args.next().ok_or("missing --flv")?)),
            "--opus-raw" => {
                out.opus_raw = Some(PathBuf::from(args.next().ok_or("missing --opus-raw")?))
            }
            "--hevc-ts" => {
                out.hevc_ts = Some(PathBuf::from(args.next().ok_or("missing --hevc-ts")?))
            }
            "--av1-flv" => {
                out.av1_flv = Some(PathBuf::from(args.next().ok_or("missing --av1-flv")?))
            }
            "--stage" => out.stage = Stage::parse(&args.next().ok_or("missing --stage")?)?,
            "--warmup" => out.warmup = args.next().ok_or("missing --warmup")?.parse()?,
            "--rounds" => out.rounds = args.next().ok_or("missing --rounds")?.parse()?,
            "--dump-ts-fmp4" => {
                out.dump_ts_fmp4 = Some(PathBuf::from(args.next().ok_or("missing --dump-ts-fmp4")?))
            }
            "--dump-flv-fmp4" => {
                out.dump_flv_fmp4 =
                    Some(PathBuf::from(args.next().ok_or("missing --dump-flv-fmp4")?))
            }
            "--dump-opus-fmp4" => {
                out.dump_opus_fmp4 = Some(PathBuf::from(
                    args.next().ok_or("missing --dump-opus-fmp4")?,
                ))
            }
            "--help" => {
                println!(
                    "remux-hotpath-bench [--ts PATH] [--flv PATH] [--opus-raw PATH] [--hevc-ts PATH] [--av1-flv PATH] [--stage all|ts-demux|ts-demux-mpeg2ts|h264-annexb|h264-annexb-legacy|adts|adts-legacy|avcc|fmp4-write|ts-full|flv-full|opus-fmp4|hevc-annexb|av1-obu] [--warmup 2] [--rounds 20] [--dump-ts-fmp4 PATH] [--dump-flv-fmp4 PATH] [--dump-opus-fmp4 PATH]"
                );
                std::process::exit(0);
            }
            other => return Err(format!("unknown argument: {other}").into()),
        }
    }
    if !(1..=10_000).contains(&out.rounds) || out.warmup > 1000 {
        return Err("rounds must be 1..=10000 and warmup <= 1000".into());
    }
    Ok(out)
}

struct FlvTag {
    kind: u8,
    ms: u32,
    body: Vec<u8>,
}

fn parse_flv(bytes: &[u8]) -> Result<Vec<FlvTag>, Box<dyn Error>> {
    if bytes.len() < 13 || &bytes[..3] != b"FLV" {
        return Err("invalid FLV header".into());
    }
    let header_len = u32::from_be_bytes([bytes[5], bytes[6], bytes[7], bytes[8]]) as usize;
    let mut pos = header_len.checked_add(4).ok_or("FLV offset overflow")?;
    if pos > bytes.len() {
        return Err("truncated FLV header".into());
    }
    let mut tags = Vec::new();
    while pos < bytes.len() {
        if bytes.len() - pos < 11 {
            return Err("truncated FLV tag header".into());
        }
        let kind = bytes[pos] & 0x1f;
        let size = ((bytes[pos + 1] as usize) << 16)
            | ((bytes[pos + 2] as usize) << 8)
            | (bytes[pos + 3] as usize);
        let ts_low = ((bytes[pos + 4] as u32) << 16)
            | ((bytes[pos + 5] as u32) << 8)
            | (bytes[pos + 6] as u32);
        let ms = ((bytes[pos + 7] as u32) << 24) | ts_low;
        pos += 11;
        if bytes.len() - pos < size + 4 {
            return Err("truncated FLV tag body".into());
        }
        if kind == 8 || kind == 9 {
            tags.push(FlvTag {
                kind,
                ms,
                body: bytes[pos..pos + size].to_vec(),
            });
        }
        pos += size + 4;
    }
    Ok(tags)
}

enum OpusRecord {
    Video {
        dts_90k: i64,
        pts_90k: i64,
        annexb: Vec<u8>,
    },
    Audio {
        pts_90k: i64,
        packet: Vec<u8>,
    },
}

struct OpusFixture {
    channels: u8,
    records: Vec<OpusRecord>,
}

fn read_be_u32(src: &mut &[u8]) -> Result<u32, Box<dyn Error>> {
    let (h, t) = src.split_first_chunk::<4>().ok_or("truncated u32")?;
    *src = t;
    Ok(u32::from_be_bytes(*h))
}

fn read_be_i64(src: &mut &[u8]) -> Result<i64, Box<dyn Error>> {
    let (h, t) = src.split_first_chunk::<8>().ok_or("truncated i64")?;
    *src = t;
    Ok(i64::from_be_bytes(*h))
}

fn parse_opus_raw(mut bytes: &[u8]) -> Result<OpusFixture, Box<dyn Error>> {
    let (magic, rest) = bytes.split_first_chunk::<8>().ok_or("truncated magic")?;
    if magic != b"SFOPRAW1" {
        return Err("invalid SFOPRAW1 magic".into());
    }
    bytes = rest;
    let channels = *bytes.first().ok_or("missing channels")?;
    bytes = &bytes[1..];
    let count = read_be_u32(&mut bytes)? as usize;
    let mut records = Vec::with_capacity(count.min(65536));
    while !bytes.is_empty() {
        let kind = *bytes.first().ok_or("missing record kind")?;
        bytes = &bytes[1..];
        let dts_90k = read_be_i64(&mut bytes)?;
        let pts_90k = read_be_i64(&mut bytes)?;
        let len = read_be_u32(&mut bytes)? as usize;
        if bytes.len() < len {
            return Err("truncated opus fixture payload".into());
        }
        let (payload, tail) = bytes.split_at(len);
        bytes = tail;
        match kind {
            0 => records.push(OpusRecord::Video {
                dts_90k,
                pts_90k,
                annexb: payload.to_vec(),
            }),
            1 => records.push(OpusRecord::Audio {
                pts_90k,
                packet: payload.to_vec(),
            }),
            _ => return Err("unknown SFOPRAW1 record kind".into()),
        }
    }
    if records.len() != count {
        return Err("SFOPRAW1 count mismatch".into());
    }
    Ok(OpusFixture { channels, records })
}

struct Collector {
    init: Option<Bytes>,
    parts: Vec<Bytes>,
    next_part_id: u64,
}

impl Collector {
    fn new() -> Self {
        Self {
            init: None,
            parts: Vec::new(),
            next_part_id: 0,
        }
    }

    fn drain(&mut self, muxer: &Muxer) {
        if self.init.is_none() && muxer.has_content() {
            self.init = Some(muxer.init().clone());
        }
        while self.next_part_id < muxer.next_part_id() {
            if let PartLookup::Found(part) = muxer.part(self.next_part_id) {
                self.parts.push(part.data.clone());
            }
            self.next_part_id += 1;
        }
    }

    fn write_mp4(&self, path: &PathBuf) -> Result<(), Box<dyn Error>> {
        let init = self.init.as_ref().ok_or("no init segment collected")?;
        let mut total = init.len();
        for p in &self.parts {
            total += p.len();
        }
        let mut out = Vec::with_capacity(total);
        out.extend_from_slice(init);
        for p in &self.parts {
            out.extend_from_slice(p);
        }
        fs::write(path, &out)?;
        Ok(())
    }
}

struct ExtractedTs {
    video_pes: Vec<(i64, i64, Vec<u8>)>,
    audio_pes: Vec<(i64, Vec<u8>)>,
}

fn extract_ts(ts: &[u8]) -> Result<ExtractedTs, Box<dyn Error>> {
    let mut demux = sapflow_hls::mpegts_kit::Demuxer::with_defaults();
    let mut clock = Unwrapper::default();
    let mut video_pes = Vec::new();
    let mut audio_pes = Vec::new();
    let mut push_pes = |pes: sapflow_hls::mpegts_kit::PesPacket<'_>| {
        let Some(pts_raw) = pes.header.pts.map(|t| t.as_u64()) else {
            return;
        };
        match pes.header.stream_id.as_u8() {
            0xe0..=0xef => {
                let dts_raw = pes.header.dts.map_or(pts_raw, |t| t.as_u64());
                let dts = clock.unwrap(dts_raw);
                let pts = dts + signed_delta(pts_raw, dts_raw);
                video_pes.push((dts, pts, pes.data.to_vec()));
            }
            0xc0..=0xdf => {
                let pts = clock.unwrap(pts_raw);
                audio_pes.push((pts, pes.data.to_vec()));
            }
            _ => {}
        }
    };
    for chunk in ts.chunks(TS_CHUNK) {
        demux
            .push(chunk, |ev| -> Result<(), Box<dyn Error>> {
                if let sapflow_hls::mpegts_kit::DemuxEvent::Pes(pes) = ev {
                    push_pes(pes);
                }
                Ok(())
            })
            .map_err(|e| format!("demux push failed: {e:?}"))?;
    }
    demux
        .finish(true, |ev| -> Result<(), Box<dyn Error>> {
            if let sapflow_hls::mpegts_kit::DemuxEvent::Pes(pes) = ev {
                push_pes(pes);
            }
            Ok(())
        })
        .map_err(|e| format!("demux finish failed: {e:?}"))?;
    Ok(ExtractedTs {
        video_pes,
        audio_pes,
    })
}

struct OwnedPartInputs {
    sequence: u32,
    video_base: u64,
    video: Vec<Sample>,
    audio_base: u64,
    audio: Vec<Sample>,
}

fn build_fmp4_part_inputs(
    ts: &[u8],
) -> Result<(H264Config, AacConfig, Vec<OwnedPartInputs>), Box<dyn Error>> {
    let extracted = extract_ts(ts)?;
    let mut h264: Option<H264Config> = None;
    let mut aac: Option<AacConfig> = None;
    let mut video_samples = Vec::new();
    let mut audio_samples = Vec::new();

    for i in 0..extracted.video_pes.len() {
        let (dts, pts, ref data) = extracted.video_pes[i];
        let next_dts = extracted.video_pes.get(i + 1).map_or(dts + 3000, |v| v.0);
        let au: AccessUnit = codec::access_unit(data);
        if let (Some(sps), Some(pps)) = (&au.sps, &au.pps)
            && h264.is_none()
        {
            h264 = H264Config::new(sps, pps);
        }
        if !au.data.is_empty() {
            video_samples.push((
                dts,
                Sample {
                    duration: (next_dts - dts).clamp(1, 90_000) as u32,
                    cts: (pts - dts) as i32,
                    sync: au.idr,
                    data: Bytes::from(au.data),
                },
            ));
        }
    }

    for (pts, data) in &extracted.audio_pes {
        let frames = codec::adts_frames(data);
        for (idx, (cfg, payload)) in frames.into_iter().enumerate() {
            aac.get_or_insert(cfg);
            let step = i64::from(AAC_FRAME_SAMPLES) * 90_000 / i64::from(cfg.sample_rate);
            audio_samples.push((
                *pts + step * idx as i64,
                Sample {
                    duration: AAC_FRAME_SAMPLES,
                    cts: 0,
                    sync: true,
                    data: Bytes::copy_from_slice(payload),
                },
            ));
        }
    }

    let h264 = h264.ok_or("no H.264 config in TS")?;
    let aac = aac.ok_or("no AAC config in TS")?;
    if video_samples.is_empty() {
        return Err("no video samples in TS".into());
    }

    // Group into ~200ms parts (6 video frames at 30 fps) to mirror LL-HLS parts.
    let mut parts = Vec::new();
    let v_origin = video_samples[0].0;
    let mut a_cursor = 0usize;
    let mut a_sample_clock = 0u64;
    for (seq, chunk) in video_samples.chunks(6).enumerate() {
        let v_start = chunk[0].0;
        let v_end = chunk
            .last()
            .map_or(v_start, |s| s.0 + i64::from(s.1.duration));
        while a_cursor < audio_samples.len() && audio_samples[a_cursor].0 < v_start {
            a_cursor += 1;
        }
        let a_begin = a_cursor;
        while a_cursor < audio_samples.len() && audio_samples[a_cursor].0 < v_end {
            a_cursor += 1;
        }
        let a_slice: Vec<Sample> = audio_samples[a_begin..a_cursor]
            .iter()
            .map(|(_, s)| s.clone())
            .collect();
        let v_slice: Vec<Sample> = chunk.iter().map(|(_, s)| s.clone()).collect();
        let a_base = a_sample_clock;
        a_sample_clock += a_slice.len() as u64 * u64::from(AAC_FRAME_SAMPLES);
        parts.push(OwnedPartInputs {
            sequence: seq as u32 + 1,
            video_base: (v_start - v_origin).max(0) as u64,
            video: v_slice,
            audio_base: a_base,
            audio: a_slice,
        });
    }
    Ok((h264, aac, parts))
}

fn percentile_sorted(sorted: &[u128], num: usize, den: usize) -> f64 {
    if sorted.is_empty() {
        return 0.0;
    }
    let idx = (sorted.len() * num).div_ceil(den).saturating_sub(1);
    sorted[idx.min(sorted.len() - 1)] as f64 / 1_000.0
}

fn report_stage(
    name: &str,
    warmup: u32,
    rounds: u32,
    parts_per_round: u64,
    mut run_round: impl FnMut(bool) -> Result<(u64, [u8; 32]), Box<dyn Error>>,
) -> Result<(), Box<dyn Error>> {
    let mut expected: Option<(u64, [u8; 32])> = None;
    for w in 0..warmup {
        let res = run_round(w == 0)?;
        if let Some(prev) = expected {
            if prev != res {
                return Err(format!("{name}: warmup determinism mismatch").into());
            }
        } else {
            expected = Some(res);
        }
    }

    let mut per_round_ns = Vec::with_capacity(rounds as usize);
    let total_start = Instant::now();
    for _ in 0..rounds {
        let t = Instant::now();
        let res = run_round(false)?;
        let ns = t.elapsed().as_nanos();
        if let Some(prev) = expected {
            if prev != res {
                return Err(format!("{name}: output digest mismatch across rounds").into());
            }
        } else {
            expected = Some(res);
        }
        per_round_ns.push(ns);
    }
    let total_ns = total_start.elapsed().as_nanos();
    per_round_ns.sort_unstable();
    let p50_round_us = percentile_sorted(&per_round_ns, 50, 100);
    let p99_round_us = percentile_sorted(&per_round_ns, 99, 100);
    let median_us_per_part = if parts_per_round > 0 {
        p50_round_us / parts_per_round as f64
    } else {
        0.0
    };
    let (output_bytes, digest) = expected.unwrap_or((0, [0u8; 32]));
    let hex: String = digest.iter().map(|b| format!("{b:02x}")).collect();
    println!(
        "{{\"stage\":\"{name}\",\"rounds\":{rounds},\"warmup\":{warmup},\"parts_per_round\":{parts_per_round},\"median_us_per_part\":{median_us_per_part:.3},\"p50_us_per_round\":{p50_round_us:.3},\"p99_us_per_round\":{p99_round_us:.3},\"total_ns\":{total_ns},\"output_bytes\":{output_bytes},\"sha256\":\"{hex}\"}}"
    );
    Ok(())
}

fn run_ts_stages(
    ts: &[u8],
    stage: Stage,
    warmup: u32,
    rounds: u32,
    dump_ts: Option<&PathBuf>,
) -> Result<(), Box<dyn Error>> {
    // Establish part count via one reference pass so all TS-derived stages share
    // the same parts_per_round denominator when ranking bottlenecks.
    let mut ref_ingest = TsIngest::new(MuxerConfig::default());
    let mut collector = Collector::new();
    for chunk in ts.chunks(TS_CHUNK) {
        ref_ingest.push(chunk, NOW)?;
        if let Some(m) = ref_ingest.muxer() {
            collector.drain(m);
        }
    }
    let _ = ref_ingest.finish_after_clean_close(NOW);
    if let Some(m) = ref_ingest.muxer() {
        collector.drain(m);
    }
    if let Some(path) = dump_ts {
        collector.write_mp4(path)?;
    }
    let ts_parts = collector.parts.len() as u64;
    if ts_parts == 0 {
        return Err("TS fixture produced zero parts".into());
    }

    if matches!(stage, Stage::All | Stage::TsDemux) {
        report_stage("ts-demux", warmup, rounds, ts_parts, |_| {
            let mut demux = sapflow_hls::mpegts_kit::Demuxer::with_defaults();
            let mut bytes = 0u64;
            let mut packets = 0u64;
            let mut hasher = Sha256::new();
            let mut on_event = |ev: sapflow_hls::mpegts_kit::DemuxEvent<'_>| -> Result<(), ()> {
                if let sapflow_hls::mpegts_kit::DemuxEvent::Pes(pes) = ev {
                    let d = black_box(pes.data);
                    bytes += d.len() as u64;
                    packets += 1;
                    hasher.update((d.len() as u32).to_be_bytes());
                    if let Some(&first) = d.first() {
                        hasher.update([first]);
                    }
                }
                Ok(())
            };
            for chunk in ts.chunks(TS_CHUNK) {
                demux
                    .push(chunk, &mut on_event)
                    .map_err(|_| "mpegts-kit push error")?;
            }
            demux
                .finish(true, &mut on_event)
                .map_err(|_| "mpegts-kit finish error")?;
            hasher.update(packets.to_be_bytes());
            Ok((bytes, hasher.finalize().into()))
        })?;
    }

    if matches!(stage, Stage::TsDemuxMpeg2ts) {
        report_stage("ts-demux-mpeg2ts", warmup, rounds, ts_parts, |_| {
            let mut reader = PesPacketReader::new(TsPacketReader::new(ts));
            let mut bytes = 0u64;
            let mut packets = 0u64;
            let mut hasher = Sha256::new();
            while let Some(pes) = reader.read_pes_packet()? {
                let d = black_box(pes.data);
                bytes += d.len() as u64;
                packets += 1;
                hasher.update((d.len() as u32).to_be_bytes());
                if let Some(&first) = d.first() {
                    hasher.update([first]);
                }
            }
            hasher.update(packets.to_be_bytes());
            Ok((bytes, hasher.finalize().into()))
        })?;
    }

    let extracted = extract_ts(ts)?;

    if matches!(stage, Stage::All | Stage::H264Annexb) {
        report_stage("h264-annexb", warmup, rounds, ts_parts, |_| {
            let mut bytes = 0u64;
            let mut hasher = Sha256::new();
            let mut cfg_once = false;
            for (_, _, payload) in &extracted.video_pes {
                let au = black_box(codec::access_unit(black_box(payload)));
                if !cfg_once && let (Some(sps), Some(pps)) = (&au.sps, &au.pps) {
                    let cfg = black_box(H264Config::new(sps, pps));
                    if let Some(c) = cfg {
                        hasher.update(c.width.to_be_bytes());
                        hasher.update(c.height.to_be_bytes());
                        cfg_once = true;
                    }
                }
                bytes += au.data.len() as u64;
                hasher.update([u8::from(au.idr)]);
                hasher.update((au.data.len() as u32).to_be_bytes());
            }
            Ok((bytes, hasher.finalize().into()))
        })?;
    }

    if matches!(stage, Stage::H264AnnexbLegacy) {
        struct LegacyUnits<'a> {
            au: &'a mut AccessUnit,
            pending: Vec<u8>,
        }
        impl LegacyUnits<'_> {
            fn file(au: &mut AccessUnit, nal: &[u8]) {
                let Some(&first) = nal.first() else {
                    return;
                };
                let Ok(header) = LegacyNalHeader::new(first) else {
                    return;
                };
                if nal.len() > 4 * 1024 * 1024 {
                    return;
                }
                match header.nal_unit_type() {
                    LegacyUnitType::SeqParameterSet => au.sps = Some(nal.to_vec()),
                    LegacyUnitType::PicParameterSet => au.pps = Some(nal.to_vec()),
                    LegacyUnitType::AccessUnitDelimiter
                    | LegacyUnitType::EndOfSeq
                    | LegacyUnitType::EndOfStream
                    | LegacyUnitType::FillerData => {}
                    t => {
                        if t == LegacyUnitType::SliceLayerWithoutPartitioningIdr {
                            au.idr = true;
                        }
                        if let Ok(len) = u32::try_from(nal.len()) {
                            au.data.extend_from_slice(&len.to_be_bytes());
                            au.data.extend_from_slice(nal);
                        }
                    }
                }
            }
        }
        impl NalFragmentHandler for LegacyUnits<'_> {
            fn nal_fragment(&mut self, bufs: &[&[u8]], end: bool) {
                if end
                    && self.pending.is_empty()
                    && let [whole] = bufs
                {
                    Self::file(self.au, whole);
                    return;
                }
                for buf in bufs {
                    self.pending.extend_from_slice(buf);
                }
                if end {
                    Self::file(self.au, &self.pending);
                    self.pending.clear();
                }
            }
        }
        report_stage("h264-annexb-legacy", warmup, rounds, ts_parts, |_| {
            let mut bytes = 0u64;
            let mut hasher = Sha256::new();
            let mut cfg_once = false;
            for (_, _, payload) in &extracted.video_pes {
                let mut au = AccessUnit::default();
                let mut reader = AnnexBReader::for_fragment_handler(LegacyUnits {
                    au: &mut au,
                    pending: Vec::with_capacity(payload.len()),
                });
                reader.push(black_box(payload));
                reader.reset();
                if !cfg_once && let (Some(sps), Some(pps)) = (&au.sps, &au.pps) {
                    let nal = LegacyRefNal::new(sps, &[], true);
                    if let Ok(parsed) = LegacySps::from_bits(nal.rbsp_bits())
                        && let Ok((w, h)) = parsed.pixel_dimensions()
                        && let (Some(w), Some(h)) = (u16::try_from(w).ok(), u16::try_from(h).ok())
                    {
                        let _ = pps;
                        hasher.update(w.to_be_bytes());
                        hasher.update(h.to_be_bytes());
                        cfg_once = true;
                    }
                }
                bytes += au.data.len() as u64;
                hasher.update([u8::from(au.idr)]);
                hasher.update((au.data.len() as u32).to_be_bytes());
            }
            Ok((bytes, hasher.finalize().into()))
        })?;
    }

    if matches!(stage, Stage::All | Stage::Adts) {
        report_stage("adts", warmup, rounds, ts_parts, |_| {
            let mut bytes = 0u64;
            let mut hasher = Sha256::new();
            for (_, payload) in &extracted.audio_pes {
                for (cfg, frame) in codec::adts_frames_iter(black_box(payload)) {
                    bytes += frame.len() as u64;
                    hasher.update(cfg.audio_specific_config());
                    hasher.update((frame.len() as u16).to_be_bytes());
                }
            }
            Ok((bytes, hasher.finalize().into()))
        })?;
    }

    if matches!(stage, Stage::AdtsLegacy) {
        report_stage("adts-legacy", warmup, rounds, ts_parts, |_| {
            let mut bytes = 0u64;
            let mut hasher = Sha256::new();
            for (_, payload) in &extracted.audio_pes {
                let mut rest = black_box(payload.as_slice());
                let mut out = Vec::new();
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
                    let Ok(frame) = hdr.payload() else {
                        break;
                    };
                    let sri = u8::from(hdr.sampling_frequency());
                    let asc = ((u16::from(u8::from(hdr.audio_object_type())) << 11)
                        | (u16::from(sri) << 7)
                        | (u16::from(u8::from(hdr.channel_configuration())) << 3))
                        .to_be_bytes();
                    out.push((asc, frame));
                    rest = &rest[flen..];
                }
                for (asc, frame) in black_box(out) {
                    bytes += frame.len() as u64;
                    hasher.update(asc);
                    hasher.update((frame.len() as u16).to_be_bytes());
                }
            }
            Ok((bytes, hasher.finalize().into()))
        })?;
    }

    if matches!(stage, Stage::All | Stage::Fmp4Write) {
        let (h264, aac, parts) = build_fmp4_part_inputs(ts)?;
        let fmp4_parts = parts.len() as u64;
        report_stage("fmp4-write", warmup, rounds, fmp4_parts, |_| {
            let init = black_box(fmp4::init_segment(&h264, Some(&aac)));
            let mut bytes = init.len() as u64;
            let mut hasher = Sha256::new();
            hasher.update(&init);
            for p in &parts {
                let mut runs = Vec::with_capacity(2);
                runs.push(TrackRun {
                    track_id: VIDEO_TRACK,
                    base_time: p.video_base,
                    samples: &p.video,
                });
                if !p.audio.is_empty() {
                    runs.push(TrackRun {
                        track_id: AUDIO_TRACK,
                        base_time: p.audio_base,
                        samples: &p.audio,
                    });
                }
                let frag = black_box(fmp4::encode_part(p.sequence, black_box(&runs)));
                bytes += frag.len() as u64;
                hasher.update((frag.len() as u32).to_be_bytes());
                hasher.update(&frag[..frag.len().min(64)]);
            }
            Ok((bytes, hasher.finalize().into()))
        })?;
    }

    if matches!(stage, Stage::All | Stage::TsFull) {
        report_stage("ts-full", warmup, rounds, ts_parts, |collect| {
            let mut ingest = TsIngest::new(MuxerConfig::default());
            let mut col = collect.then(Collector::new);
            for chunk in ts.chunks(TS_CHUNK) {
                black_box(ingest.push(black_box(chunk), NOW)?);
                if let (Some(c), Some(m)) = (col.as_mut(), ingest.muxer()) {
                    c.drain(m);
                }
            }
            let _ = ingest.finish_after_clean_close(NOW);
            let m = ingest.muxer().ok_or("no muxer after ts-full")?;
            if let Some(c) = col.as_mut() {
                c.drain(m);
            }
            let total_parts = m.next_part_id();
            let mut h = Sha256::new();
            h.update(total_parts.to_be_bytes());
            let bytes = m
                .open_parts()
                .iter()
                .map(|p| p.data.len() as u64)
                .sum::<u64>()
                + m.held_window_bytes() as u64;
            h.update(m.init());
            Ok((bytes, h.finalize().into()))
        })?;
    }

    Ok(())
}

fn run_flv_stages(
    flv: &[u8],
    stage: Stage,
    warmup: u32,
    rounds: u32,
    dump_flv: Option<&PathBuf>,
) -> Result<(), Box<dyn Error>> {
    let tags = parse_flv(flv)?;
    if tags.is_empty() {
        return Err("FLV fixture produced zero tags".into());
    }
    let mut ref_ingest = FlvIngest::new(MuxerConfig::default());
    let mut collector = Collector::new();
    for tag in &tags {
        match tag.kind {
            9 => {
                ref_ingest.video_owned(tag.ms, tag.body.clone(), NOW)?;
            }
            8 => {
                ref_ingest.audio_at(tag.ms, &tag.body, NOW)?;
            }
            _ => {}
        }
        if let Some(m) = ref_ingest.muxer() {
            collector.drain(m);
        }
    }
    if let Some(path) = dump_flv {
        collector.write_mp4(path)?;
    }
    let flv_parts = collector.parts.len() as u64;
    if flv_parts == 0 {
        return Err("FLV fixture produced zero parts".into());
    }

    if matches!(stage, Stage::All | Stage::Avcc) {
        report_stage("avcc", warmup, rounds, flv_parts, |_| {
            let mut bytes = 0u64;
            let mut hasher = Sha256::new();
            let mut len_size = 4usize;
            for tag in &tags {
                if tag.kind != 9 || tag.body.len() < 5 {
                    continue;
                }
                let packet_type = tag.body[1];
                let body = &tag.body[5..];
                if packet_type == 0 {
                    if let Some((sps, pps, ls)) = black_box(codec::avc_decoder_config(body)) {
                        len_size = ls;
                        let cfg = black_box(H264Config::new(&sps, &pps));
                        if let Some(c) = cfg {
                            hasher.update(c.width.to_be_bytes());
                            hasher.update(c.height.to_be_bytes());
                        }
                    }
                } else if packet_type == 1 {
                    let au = black_box(codec::access_unit_avcc(black_box(body), len_size));
                    bytes += au.data.len() as u64;
                    hasher.update([u8::from(au.idr)]);
                    hasher.update((au.data.len() as u32).to_be_bytes());
                }
            }
            Ok((bytes, hasher.finalize().into()))
        })?;
    }

    if matches!(stage, Stage::All | Stage::FlvFull) {
        report_stage("flv-full", warmup, rounds, flv_parts, |_| {
            let mut ingest = FlvIngest::new(MuxerConfig::default());
            for tag in &tags {
                match tag.kind {
                    9 => {
                        black_box(ingest.video_owned(tag.ms, black_box(tag.body.clone()), NOW)?);
                    }
                    8 => {
                        black_box(ingest.audio_at(tag.ms, black_box(&tag.body), NOW)?);
                    }
                    _ => {}
                }
            }
            let m = ingest.muxer().ok_or("no muxer after flv-full")?;
            let mut h = Sha256::new();
            h.update(m.next_part_id().to_be_bytes());
            h.update(m.init());
            let bytes = m
                .open_parts()
                .iter()
                .map(|p| p.data.len() as u64)
                .sum::<u64>()
                + m.held_window_bytes() as u64;
            Ok((bytes, h.finalize().into()))
        })?;
    }

    Ok(())
}

fn run_opus_stage(
    opus_raw: &[u8],
    warmup: u32,
    rounds: u32,
    dump_opus: Option<&PathBuf>,
) -> Result<(), Box<dyn Error>> {
    let fixture = parse_opus_raw(opus_raw)?;
    let opus_cfg = OpusConfig::new(fixture.channels).ok_or("unsupported Opus channels")?;

    type OpusRunResult = Result<(Option<Collector>, u64, [u8; 32]), Box<dyn Error>>;
    let run_once = |collect: bool| -> OpusRunResult {
        let mut ingest = EsIngest::new(MuxerConfig::default());
        ingest.opus_config(opus_cfg)?;
        ingest.set_expect_audio(true);
        let mut col = collect.then(Collector::new);
        for rec in &fixture.records {
            match rec {
                OpusRecord::Video {
                    dts_90k,
                    pts_90k,
                    annexb,
                } => {
                    let au = codec::access_unit(annexb);
                    let _ = black_box(ingest.video(*dts_90k, *pts_90k, au, NOW)?);
                }
                OpusRecord::Audio { pts_90k, packet } => {
                    let _ = black_box(ingest.opus_at(*pts_90k, packet, NOW)?);
                }
            }
            if let (Some(c), Some(m)) = (col.as_mut(), ingest.muxer()) {
                c.drain(m);
            }
        }
        let m = ingest.muxer().ok_or("no muxer after opus-fmp4")?;
        if let Some(c) = col.as_mut() {
            c.drain(m);
        }
        let mut h = Sha256::new();
        h.update(m.next_part_id().to_be_bytes());
        h.update(m.init());
        let bytes = m
            .open_parts()
            .iter()
            .map(|p| p.data.len() as u64)
            .sum::<u64>()
            + m.held_window_bytes() as u64;
        Ok((col, bytes, h.finalize().into()))
    };

    let (col, _, _) = run_once(true)?;
    let col = col.ok_or("collector missing")?;
    if let Some(path) = dump_opus {
        col.write_mp4(path)?;
    }
    let opus_parts = col.parts.len() as u64;
    if opus_parts == 0 {
        return Err("Opus fixture produced zero parts".into());
    }

    // Also validate every Opus packet TOC is valid before timing.
    for rec in &fixture.records {
        if let OpusRecord::Audio { packet, .. } = rec {
            let info = opus_packet(packet).ok_or("invalid Opus packet in fixture")?;
            let _ = Duration::from_nanos(
                u64::from(info.samples()) * 1_000_000_000 / u64::from(OPUS_SAMPLE_RATE),
            );
        }
    }

    report_stage("opus-fmp4", warmup, rounds, opus_parts, |_| {
        let (_, bytes, digest) = run_once(false)?;
        Ok((bytes, digest))
    })?;
    Ok(())
}

fn main() -> Result<(), Box<dyn Error>> {
    let args = parse_args()?;
    if let Some(ts_path) = &args.ts
        && matches!(
            args.stage,
            Stage::All
                | Stage::TsDemux
                | Stage::TsDemuxMpeg2ts
                | Stage::H264Annexb
                | Stage::H264AnnexbLegacy
                | Stage::Adts
                | Stage::AdtsLegacy
                | Stage::Fmp4Write
                | Stage::TsFull
        )
    {
        let ts = fs::read(ts_path)?;
        run_ts_stages(
            &ts,
            args.stage,
            args.warmup,
            args.rounds,
            args.dump_ts_fmp4.as_ref(),
        )?;
    }
    if let Some(flv_path) = &args.flv
        && matches!(args.stage, Stage::All | Stage::Avcc | Stage::FlvFull)
    {
        let flv = fs::read(flv_path)?;
        run_flv_stages(
            &flv,
            args.stage,
            args.warmup,
            args.rounds,
            args.dump_flv_fmp4.as_ref(),
        )?;
    }
    if let Some(opus_path) = &args.opus_raw
        && matches!(args.stage, Stage::All | Stage::OpusFmp4)
    {
        let raw = fs::read(opus_path)?;
        run_opus_stage(&raw, args.warmup, args.rounds, args.dump_opus_fmp4.as_ref())?;
    }
    if let Some(hevc_ts_path) = &args.hevc_ts
        && matches!(args.stage, Stage::HevcAnnexb)
    {
        let ts = fs::read(hevc_ts_path)?;
        let extracted = extract_ts(&ts)?;
        report_stage(
            "hevc-annexb",
            args.warmup,
            args.rounds,
            extracted.video_pes.len() as u64,
            |_| {
                let mut bytes = 0u64;
                let mut hasher = Sha256::new();
                for (_, _, payload) in &extracted.video_pes {
                    let mut irap = false;
                    let mut unit_bytes = 0u64;
                    for (hdr, nal) in hevc::iter_annexb_nals(black_box(payload)) {
                        if hdr.is_irap() {
                            irap = true;
                        }
                        if hdr.unit_type == hevc::nal_type::SPS
                            && let Ok(sps) = hevc::parse_sps(nal)
                            && let Ok((w, h)) = sps.pixel_dimensions()
                        {
                            hasher.update(w.to_be_bytes());
                            hasher.update(h.to_be_bytes());
                        }
                        if hdr.is_vcl()
                            || hdr.unit_type == hevc::nal_type::PREFIX_SEI
                            || hdr.unit_type == hevc::nal_type::SUFFIX_SEI
                        {
                            unit_bytes += 4 + nal.len() as u64;
                        }
                    }
                    bytes += unit_bytes;
                    hasher.update([u8::from(irap)]);
                    hasher.update(unit_bytes.to_be_bytes());
                }
                Ok((bytes, hasher.finalize().into()))
            },
        )?;
    }

    if let Some(av1_flv_path) = &args.av1_flv
        && matches!(args.stage, Stage::Av1Obu)
    {
        let flv = fs::read(av1_flv_path)?;
        let tags = parse_flv(&flv)?;
        let video_tags: Vec<_> = tags
            .into_iter()
            .filter(|t| t.kind == 9 && t.body.len() > 5)
            .collect();
        report_stage(
            "av1-obu",
            args.warmup,
            args.rounds,
            video_tags.len() as u64,
            |_| {
                let mut bytes = 0u64;
                let mut hasher = Sha256::new();
                let mut seq = None;
                for tag in &video_tags {
                    let hdr = tag.body[0];
                    if hdr & 0x80 == 0 {
                        continue;
                    }
                    let ptype = hdr & 0x0f;
                    let body = &tag.body[5..];
                    if ptype == 0 {
                        if let Ok(cfg) = av1::parse_av1c(body) {
                            seq = Some(cfg.sequence_header);
                            hasher.update(cfg.sequence_header.width.to_be_bytes());
                            hasher.update(cfg.sequence_header.height.to_be_bytes());
                        }
                    } else if (ptype == 1 || ptype == 3)
                        && let Ok(info) = av1::inspect_temporal_unit(black_box(body), seq.as_ref())
                    {
                        bytes += body.len() as u64;
                        hasher.update([u8::from(info.keyframe)]);
                        hasher.update((body.len() as u32).to_be_bytes());
                    }
                }
                Ok((bytes, hasher.finalize().into()))
            },
        )?;
    }

    Ok(())
}
