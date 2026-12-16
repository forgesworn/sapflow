//! Throughput of mixed FLV ingest including segment assembly and eviction.
//! Uses public APIs so the identical harness can run on the previous revision.
//! Run with `[variable|fixed] [seconds] [--cuts]`. The first line gives
//! profile, simulated seconds, sealed parts, closed window bytes, SHA-256
//! of part IDs and payloads, then elapsed nanoseconds. Measure the optional
//! keyframe latency distribution separately from the throughput runs.
use sapflow_hls::{FlvIngest, MuxerConfig, muxer::Entry};
use sha2::{Digest, Sha256};
use std::hint::black_box;
use std::time::{Instant, SystemTime};

const NOW: SystemTime = SystemTime::UNIX_EPOCH;
const WARMUP: u32 = 28;

struct Feed {
    ingest: FlvIngest,
    video: Vec<Vec<u8>>,
    audio: Vec<Vec<u8>>,
    frame: u32,
    packet: u32,
}

impl Feed {
    fn new(variable: bool) -> Self {
        let mut ingest = FlvIngest::new(MuxerConfig::default());
        let config = [
            0x17, 0, 0, 0, 0, 1, 0x4d, 0x40, 0x0d, 0xff, 0xe1, 0, 25, 0x67, 0x4d, 0x40, 0x0d, 0xec,
            0xa0, 0xa0, 0xcf, 0xcf, 0x80, 0x88, 0, 0, 3, 0, 8, 0, 0, 3, 1, 0xe0, 0x78, 0xa1, 0x4c,
            0xb0, 1, 0, 4, 0x68, 0xef, 0xbc, 0x80,
        ];
        ingest.video(0, &config, NOW).expect("AVC config");
        ingest
            .audio_at(0, &[0xaf, 0, 0x11, 0x90], NOW)
            .expect("AAC config");
        let video = (0..120u32)
            .map(|i| {
                let key = i % 30 == 0;
                let len = match (key, variable) {
                    (true, true) => 48_000 + i * 517,
                    (true, false) => 48_000,
                    (false, true) => 3_000 + (i * 3769) % 12_000,
                    (false, false) => 9_000,
                };
                let mut tag = vec![if key { 0x17 } else { 0x27 }, 1, 0, 0, 0];
                tag.extend_from_slice(&len.to_be_bytes());
                tag.push(if key { 0x65 } else { 0x41 });
                tag.resize(9 + len as usize, i as u8);
                tag
            })
            .collect();
        let audio = (0..191)
            .map(|i| {
                let mut tag = vec![0xaf, 1];
                tag.resize(
                    2 + if variable { 200 + (i * 53) % 240 } else { 320 },
                    i as u8,
                );
                tag
            })
            .collect();
        Self {
            ingest,
            video,
            audio,
            frame: 0,
            packet: 0,
        }
    }

    fn advance(&mut self, seconds: u32, mut cuts: Option<&mut Vec<u64>>) {
        for frame in self.frame..self.frame + seconds * 30 {
            let ms = (frame * 1000 + 15) / 30;
            loop {
                let at = (u64::from(self.packet) * 1_024_000 / 48_000) as u32;
                if at > ms {
                    break;
                }
                let tag = &self.audio[self.packet as usize % self.audio.len()];
                black_box(self.ingest.audio_at(at, black_box(tag), NOW).expect("AAC"));
                self.packet += 1;
            }
            let tag = &self.video[frame as usize % self.video.len()];
            let start = (cuts.is_some() && frame % 30 == 0).then(Instant::now);
            let update = black_box(self.ingest.video(ms, black_box(tag), NOW).expect("AVC"));
            if let Some(start) = start {
                let ns = start.elapsed().as_nanos() as u64;
                assert!(update.segment, "keyframe must close a segment");
                cuts.as_mut().expect("collection enabled").push(ns);
            }
        }
        self.frame += seconds * 30;
    }

    fn parts(&self) -> u64 {
        self.ingest.muxer().expect("muxer").next_part_id()
    }

    fn verify(&self) -> (usize, String) {
        let muxer = self.ingest.muxer().expect("muxer");
        let mut digest = Sha256::new();
        let mut len = 0;
        let mut shared = 0;
        for entry in muxer.entries() {
            let Entry::Segment(segment) = entry else {
                panic!("window still warming up")
            };
            let mut chunks = segment.data.chunks().iter();
            for part in &segment.parts {
                digest.update(part.id.to_be_bytes());
                for chunk in part.data.chunks() {
                    assert_eq!(Some(chunk), chunks.next());
                    digest.update(chunk);
                    len += chunk.len();
                }
                shared += usize::from(part.data.chunks().len() > 1);
            }
            assert!(chunks.next().is_none());
        }
        assert!(shared > 0);
        (
            len,
            format!("{:x}", bytes::Bytes::copy_from_slice(&digest.finalize())),
        )
    }
}

fn main() {
    let mut args = std::env::args().skip(1);
    let profile = args.next().unwrap_or_else(|| "variable".into());
    let seconds = args
        .next()
        .map_or(600, |s| s.parse::<u32>().expect("seconds"));
    assert!(matches!(profile.as_str(), "fixed" | "variable") && (1..=86_400).contains(&seconds));
    let mut cuts = args.next().map(|flag| {
        assert_eq!(flag, "--cuts");
        Vec::with_capacity(seconds as usize)
    });
    assert!(args.next().is_none());
    let mut feed = Feed::new(profile == "variable");
    feed.advance(WARMUP, None);
    let start_id = feed.parts();
    let start = Instant::now();
    feed.advance(seconds, cuts.as_mut());
    let elapsed = start.elapsed().as_nanos();
    let parts = feed.parts() - start_id;
    let (bytes, digest) = feed.verify();
    println!("{profile} {seconds} {parts} {bytes} {digest} {elapsed}");
    if let Some(mut cuts) = cuts {
        assert_eq!(cuts.len(), seconds as usize);
        cuts.sort_unstable();
        let percentile = |p: usize| cuts[(p * cuts.len()).div_ceil(100) - 1];
        println!(
            "cut_ns p50={} p95={} p99={}",
            percentile(50),
            percentile(95),
            percentile(99)
        );
    }
}
