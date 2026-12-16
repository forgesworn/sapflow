//! Timed ownership transfer into a bounded batch of ready-to-serve bodies.

use super::{Workload, checksum, reference};
use bytes::Bytes;
use sapflow_hls::fmp4::{self, AUDIO_TRACK, Sample, TrackRun, VIDEO_TRACK};
use sapflow_hls::muxer::SegmentData;
use std::{hint::black_box, time::Instant};

#[derive(Clone, Copy, Debug)]
enum Path {
    Original,
    Contiguous,
    Shared,
    Joined,
}

impl Path {
    fn seal(self, sequence: u32, video: Vec<Sample>, audio: Vec<Sample>) -> SegmentData {
        let runs = [
            TrackRun {
                track_id: VIDEO_TRACK,
                base_time: 900_000,
                samples: &video,
            },
            TrackRun {
                track_id: AUDIO_TRACK,
                base_time: 480_000,
                samples: &audio,
            },
        ];
        match self {
            Self::Original => reference::before_kit(sequence, &runs).into(),
            Self::Contiguous => fmp4::encode_part(sequence, &runs).into(),
            Self::Shared | Self::Joined => {
                let body = fmp4::encode_live_part(sequence, 900_000, video, 480_000, audio);
                if matches!(self, Self::Joined) {
                    body.to_bytes().into()
                } else {
                    body
                }
            }
        }
    }
}

// Supply fresh, independently owned payload allocations, as in real ingest.
// Prepare each identical set before the timer. Bound the largest batch to
// 16 parts (about 11 MiB of generated media for the large keyframe case).
fn owned(samples: &[Sample]) -> Vec<Sample> {
    samples
        .iter()
        .map(|s| Sample {
            duration: s.duration,
            cts: s.cts,
            sync: s.sync,
            data: Bytes::copy_from_slice(&s.data),
        })
        .collect()
}

#[derive(Clone, Copy, Debug)]
pub(super) enum Inputs {
    Fresh,
    Reused,
}

// Hot control. Move the same number of owning handles into each writer,
// keeping the underlying media warm. Drop each output immediately, as in
// the original contiguous benchmark. Keep just the last for byte comparison.
fn hot(path: Path, workload: &Workload, iterations: u32, round: u32, position: usize) {
    const BATCH: u32 = 128;
    let mut inputs = Vec::with_capacity(BATCH as usize);
    let mut elapsed = 0;
    let mut bytes = 0u64;
    let mut last = None;
    for start in (0..iterations).step_by(BATCH as usize) {
        let end = iterations.min(start + BATCH);
        inputs
            .extend((start..end).map(|seq| (seq, workload.video.clone(), workload.audio.clone())));
        let clock = Instant::now();
        for (seq, video, audio) in inputs.drain(..) {
            let body = black_box(path.seal(black_box(seq), video, audio));
            bytes += body.len() as u64;
            if seq + 1 == iterations {
                last = Some(body);
            }
        }
        elapsed += clock.elapsed().as_nanos();
    }
    let expected = reference::before_kit(iterations - 1, &workload.runs());
    assert_eq!(bytes, expected.len() as u64 * u64::from(iterations));
    assert_eq!(last.expect("final part").to_bytes(), expected);
    println!(
        r#"{{"workload":"{}","round":{},"position":{},"variant":"{:?}","iterations":{},"including_release_ns":{:.3},"output_bytes":{},"last_fnv1a64":"{:016x}"}}"#,
        workload.name,
        round,
        position,
        path,
        iterations,
        elapsed as f64 / f64::from(iterations),
        bytes,
        checksum(&expected),
    );
}

fn fresh(path: Path, workload: &Workload, iterations: u32, round: u32, position: usize) {
    const BATCH: u32 = 16;
    let mut inputs = Vec::with_capacity(BATCH as usize);
    let mut ready = Vec::with_capacity(BATCH as usize);
    let mut ready_ns = 0;
    let mut total_ns = 0;
    let mut bytes = 0u64;
    let expected = reference::before_kit(iterations - 1, &workload.runs());
    for start in (0..iterations).step_by(BATCH as usize) {
        let end = iterations.min(start + BATCH);
        inputs
            .extend((start..end).map(|seq| (seq, owned(&workload.video), owned(&workload.audio))));
        let clock = Instant::now();
        for (seq, video, audio) in inputs.drain(..) {
            let body = path.seal(black_box(seq), video, audio);
            bytes += body.len() as u64;
            ready.push(black_box(body));
        }
        let sealed = clock.elapsed();
        ready_ns += sealed.as_nanos();
        // Check a complete retained result outside both timed intervals.
        if end == iterations {
            assert_eq!(ready.last().expect("nonempty batch").to_bytes(), expected);
        }
        let release = Instant::now();
        ready.clear();
        total_ns += sealed.as_nanos() + release.elapsed().as_nanos();
    }
    assert_eq!(bytes, expected.len() as u64 * u64::from(iterations));
    let n = f64::from(iterations);
    println!(
        r#"{{"workload":"{}","round":{},"position":{},"variant":"{:?}","iterations":{},"ready_ns":{:.3},"including_release_ns":{:.3},"output_bytes":{},"last_fnv1a64":"{:016x}"}}"#,
        workload.name,
        round,
        position,
        path,
        iterations,
        ready_ns as f64 / n,
        total_ns as f64 / n,
        bytes,
        checksum(&expected),
    );
}

pub(super) fn run(
    workloads: &[Workload],
    iterations: u32,
    rounds: u32,
    inputs: Inputs,
    mixed_only: bool,
) {
    let mut paths = [Path::Original, Path::Contiguous, Path::Shared, Path::Joined];
    let (workloads, paths) = if mixed_only {
        (&workloads[..1], &mut paths[2..3])
    } else {
        (workloads, &mut paths[..])
    };
    for workload in workloads {
        for sequence in 0..16 {
            let expected = reference::before_kit(sequence, &workload.runs());
            for &path in paths.iter() {
                let body = path.seal(sequence, owned(&workload.video), owned(&workload.audio));
                assert_eq!(body.to_bytes(), expected);
            }
        }
    }
    println!(
        r#"{{"kind":"method","reference":"3e751a1 direct mdat","inputs":"{:?}","mixed_only":{},"timing":"Fresh retains batches of 16 before release. Reused releases immediately.","synthetic_payloads":true}}"#,
        inputs, mixed_only
    );
    let measure = match inputs {
        Inputs::Fresh => fresh,
        Inputs::Reused => hot,
    };
    for round in 1..=rounds {
        for workload in workloads {
            for (position, path) in paths.iter().copied().enumerate() {
                measure(path, workload, iterations, round, position + 1);
            }
        }
        paths.rotate_left(1);
    }
}
