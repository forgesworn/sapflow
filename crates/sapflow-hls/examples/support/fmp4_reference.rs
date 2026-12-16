// Two reference writers share the identical mp4-atom moof and probe.
// Original mdat from d730c893c4fa138da0f23802963c299ae8524ff8.
// Direct mdat from 3e751a1530081ea6004f40fda3eb64b64933dd00.
// Used only by regression tests and the generated-input benchmark example.
use crate::fmp4::{AUDIO_TRACK, TrackRun};
use bytes::Bytes;
use mp4_atom::{BufMut, Encode, Mdat, Mfhd, Moof, Tfdt, Tfhd, Traf, Trun, TrunEntry};

const FLAGS_SYNC: u32 = 0x0200_0000;
const FLAGS_NON_SYNC: u32 = 0x0101_0000;

// Frozen pre-optimisation writer: retain its separate owned mdat payload
// and complete box encoder as a byte oracle, independent of the new path.
pub(crate) fn before_direct_mdat(
    sequence_number: u32,
    runs: &[TrackRun<'_>],
    native_recording: bool,
    final_audio_duration: Option<u32>,
) -> Bytes {
    reference::<false>(
        sequence_number,
        runs,
        native_recording,
        final_audio_duration,
    )
}

pub(crate) fn before_kit(sequence_number: u32, runs: &[TrackRun<'_>]) -> Bytes {
    reference::<true>(sequence_number, runs, false, None)
}

fn reference<const DIRECT: bool>(
    sequence_number: u32,
    runs: &[TrackRun<'_>],
    native_recording: bool,
    final_audio_duration: Option<u32>,
) -> Bytes {
    let runs: Vec<&TrackRun<'_>> = runs.iter().filter(|r| !r.samples.is_empty()).collect();
    let build = |offsets: &[i32]| Moof {
        mfhd: Mfhd { sequence_number },
        traf: runs
            .iter()
            .zip(offsets)
            .map(|(run, &offset)| Traf {
                tfhd: Tfhd {
                    track_id: run.track_id,
                    default_base_is_moof: true,
                    ..Default::default()
                },
                tfdt: Some(Tfdt {
                    base_media_decode_time: run.base_time,
                }),
                trun: vec![Trun {
                    data_offset: Some(offset),
                    entries: run
                        .samples
                        .iter()
                        .enumerate()
                        .map(|(index, s)| TrunEntry {
                            duration: Some(
                                if run.track_id == AUDIO_TRACK && index + 1 == run.samples.len() {
                                    final_audio_duration.unwrap_or(s.duration)
                                } else {
                                    s.duration
                                },
                            ),
                            size: Some(s.data.len() as u32),
                            flags: Some(if s.sync { FLAGS_SYNC } else { FLAGS_NON_SYNC }),
                            cts: Some(s.cts),
                        })
                        .collect(),
                }],
                sbgp: if native_recording && run.track_id == AUDIO_TRACK {
                    vec![mp4_atom::Sbgp {
                        grouping_type: b"roll".into(),
                        grouping_type_parameter: None,
                        entries: vec![mp4_atom::SbgpEntry {
                            sample_count: run.samples.len() as u32,
                            group_description_index: 1,
                        }],
                    }]
                } else {
                    Vec::new()
                },
                ..Default::default()
            })
            .collect(),
    };
    let mut probe = Vec::new();
    if build(&vec![0; runs.len()]).encode(&mut probe).is_err() {
        return Bytes::new();
    }
    if DIRECT {
        let lengths = runs.iter().map(|run| {
            run.samples.iter().try_fold(0usize, |length, sample| {
                length.checked_add(sample.data.len())
            })
        });
        let Some((offsets, capacity)) = checked_part_layout(probe.len(), lengths) else {
            return Bytes::new();
        };
        let mut buf = Vec::with_capacity(capacity);
        if build(&offsets).encode(&mut buf).is_err() {
            return Bytes::new();
        }
        // Write shared sample payloads directly into the final fragment. Keep the
        // same mp4-atom box framing without a temporary payload Vec, its growth
        // reallocations, or a second copy of every compressed sample.
        if buf
            .encode_atom(b"mdat", |output| {
                for run in &runs {
                    for sample in run.samples {
                        output.extend_from_slice(&sample.data);
                    }
                }
                Ok(())
            })
            .is_err()
        {
            return Bytes::new();
        }
        return Bytes::from(buf);
    }
    let header = probe.len() + 8;
    let mut offsets = Vec::with_capacity(runs.len());
    let mut data = Vec::new();
    for run in &runs {
        offsets.push((header + data.len()) as i32);
        for s in run.samples {
            data.extend_from_slice(&s.data);
        }
    }
    let mut buf = Vec::with_capacity(header + data.len());
    if build(&offsets).encode(&mut buf).is_err() || (Mdat { data }).encode(&mut buf).is_err() {
        return Bytes::new();
    }
    Bytes::from(buf)
}

// mp4-atom's Atom encoder supports 32-bit sizes, not extended mdat boxes.
// Validate representability before allocating the final payload-sized buffer.
fn checked_part_layout(
    moof_len: usize,
    lengths: impl Iterator<Item = Option<usize>>,
) -> Option<(Vec<i32>, usize)> {
    let header = moof_len.checked_add(8)?;
    let mut offsets = Vec::with_capacity(lengths.size_hint().0);
    let mut data_len = 0usize;
    for length in lengths {
        offsets.push(i32::try_from(header.checked_add(data_len)?).ok()?);
        data_len = data_len.checked_add(length?)?;
    }
    u32::try_from(data_len.checked_add(8)?).ok()?;
    Some((offsets, header.checked_add(data_len)?))
}
