//! The index a finished recording is given (`RecordingIndex`), over the
//! fragments of a real generated recording with bytes flipped, and fragments
//! dropped or repeated, and over raw bytes. Any index it makes must fit the
//! file exactly.
#![no_main]
use std::ops::Range;
use std::sync::OnceLock;
use std::time::{Duration, SystemTime};

use libfuzzer_sys::fuzz_target;
use sapflow_hls::fmp4;
use sapflow_hls::recording_index::{IndexRefusal, RecordingIndex};
use sapflow_hls::{MuxerConfig, PartLookup, TsIngest};

struct Recording {
    header: Vec<u8>,
    fragments: Vec<Vec<u8>>,
    rate: Option<u32>,
}

/// A recording as the server writes one: the init segment, then every part
/// rebased for the file.
fn recording() -> &'static Recording {
    static RECORDING: OnceLock<Recording> = OnceLock::new();
    RECORDING.get_or_init(|| {
        let mut ingest = TsIngest::new(MuxerConfig::default());
        for bytes in
            include_bytes!("../../crates/sapflow-hls/tests/fixtures/testsrc-3s.ts").chunks(1316)
        {
            ingest
                .push(bytes, SystemTime::UNIX_EPOCH)
                .expect("generated fixture");
        }
        let mut muxer = ingest.take_muxer().expect("muxer");
        muxer.interrupt(SystemTime::UNIX_EPOCH);
        let rate = muxer.audio().map(|audio| audio.sample_rate);
        let header = fmp4::init_segment_for_tracks(muxer.video(), muxer.audio(), Duration::ZERO)
            .expect("init")
            .to_vec();
        let mut origin = None;
        let fragments = (0..muxer.next_part_id())
            .map(|id| {
                let PartLookup::Found(part) = muxer.part(id) else {
                    panic!("generated part retained");
                };
                fmp4::rebase_part_for_file(&part.data, rate, &mut origin)
                    .expect("rebase")
                    .to_vec()
            })
            .collect();
        Recording {
            header,
            fragments,
            rate,
        }
    })
}

fn word(bytes: &[u8], at: usize) -> u32 {
    u32::from_be_bytes(bytes[at..at + 4].try_into().expect("four bytes"))
}

/// What is in the first box of this kind among `boxes`.
fn find<'a>(mut boxes: &'a [u8], kind: &[u8; 4]) -> Option<&'a [u8]> {
    while !boxes.is_empty() {
        let (found, rest) = boxes.split_at(word(boxes, 0) as usize);
        if &found[4..8] == kind {
            return Some(&found[8..]);
        }
        boxes = rest;
    }
    None
}

/// How many samples a table of counts and values covers.
fn covered(table: &[u8]) -> usize {
    let entries = table[8..].chunks_exact(8);
    assert_eq!(entries.len(), word(table, 4) as usize);
    entries.map(|entry| word(entry, 0) as usize).sum()
}

/// Every sample of a track lies in `media`, and its tables agree on how many
/// there are.
fn check_track(trak: &[u8], media: &Range<u64>) {
    let tables = [b"mdia", b"minf", b"stbl"]
        .iter()
        .fold(trak, |parent, kind| find(parent, kind).expect("a parent"));
    let table = |kind| find(tables, kind).expect("a table every track has");
    let (sizes, chunks, offsets) = (table(b"stsz"), table(b"stsc"), table(b"co64"));
    let mut left = sizes[12..].chunks_exact(4).map(|size| word(size, 0));
    let samples = left.len();
    assert_eq!((word(sizes, 4), word(sizes, 8) as usize), (0, samples));
    assert!(samples > 0);
    assert_eq!(covered(table(b"stts")), samples);
    if let Some(shifts) = find(tables, b"ctts") {
        assert_eq!(covered(shifts), samples);
    }
    if let Some(sync) = find(tables, b"stss") {
        let numbers: Vec<u32> = sync[8..].chunks_exact(4).map(|at| word(at, 0)).collect();
        assert_eq!(numbers.len(), word(sync, 4) as usize);
        assert!(numbers.windows(2).all(|pair| pair[0] < pair[1]));
        assert!(
            numbers
                .iter()
                .all(|at| (1..=samples).contains(&(*at as usize)))
        );
    }
    let mut runs = chunks[8..].chunks_exact(12).peekable();
    assert_eq!(runs.len(), word(chunks, 4) as usize);
    let mut per_chunk = 0;
    let offsets = offsets[8..].chunks_exact(8);
    for (at, offset) in (1..).zip(offsets) {
        if let Some(run) = runs.next_if(|run| word(run, 0) == at) {
            per_chunk = word(run, 4) as usize;
        }
        let start = u64::from_be_bytes(offset.try_into().expect("eight bytes"));
        let length: u64 = left.by_ref().take(per_chunk).map(u64::from).sum();
        assert!(per_chunk > 0 && start >= media.start && start + length <= media.end);
    }
    assert!(runs.next().is_none() && left.next().is_none());
}

fuzz_target!(|data: &[u8]| {
    let Some((&mode, rest)) = data.split_first() else {
        return;
    };
    let recorded = recording();
    let rate = match mode >> 4 {
        0 => recorded.rate,
        1 => None,
        2 => Some(0),
        _ => Some(u32::from(mode) * 1000),
    };
    let limit = if mode & 2 == 0 { 1 << 20 } else { 512 };
    let (header, fragments) = if mode & 1 == 0 {
        // One byte says where the header ends.
        let (&split, bytes) = rest.split_first().unwrap_or((&0, &[]));
        let (header, fragment) = bytes.split_at(bytes.len().min(split.into()));
        (header.to_vec(), vec![fragment.to_vec()])
    } else {
        // Four bytes a change: what to do, to which fragment, where, and how.
        let (mut header, mut fragments) = (recorded.header.clone(), recorded.fragments.clone());
        for change in rest.chunks_exact(4).take(64) {
            if fragments.is_empty() {
                break;
            }
            let which = usize::from(change[1]) % fragments.len();
            match change[0] % 4 {
                0 => {
                    let at = usize::from(change[2]) % fragments[which].len();
                    fragments[which][at] ^= change[3];
                }
                1 => drop(fragments.remove(which)),
                2 => fragments.push(fragments[which].clone()),
                _ => {
                    let at = usize::from(u16::from_be_bytes([change[1], change[2]]));
                    let at = at % header.len();
                    header[at] ^= change[3];
                }
            }
        }
        (header, fragments)
    };

    let mut index = RecordingIndex::new(header.len(), rate, limit);
    let mut file = header.clone();
    for fragment in &fragments {
        index.add(fragment);
        assert!(index.bytes() <= limit);
        file.extend_from_slice(fragment);
    }
    let media = header.len() as u64..file.len() as u64;
    let tail = match index.finish(&header) {
        Ok(tail) => tail,
        Err(refusal) => {
            let sound = mode == 1 && rest.len() < 4;
            assert!(!sound, "the recording as it was: {}", refusal.as_str());
            assert!(refusal != IndexRefusal::TooLarge || mode & 2 != 0);
            return;
        }
    };

    // Written as the server writes it, the file is `ftyp`, one `mdat` and the
    // index, with nothing between or after them.
    assert_eq!(tail.end, media.end);
    file.extend_from_slice(&tail.append);
    let at = tail.switch_at as usize;
    file[at..at + 16].copy_from_slice(&tail.switch);
    assert_eq!((word(&file, 0) as usize, &file[4..8]), (at, &b"ftyp"[..]));
    assert_eq!((word(&file, at), &file[at + 4..at + 8]), (1, &b"mdat"[..]));
    let length = u64::from_be_bytes(file[at + 8..at + 16].try_into().expect("eight bytes"));
    let (_, movie) = file[at..].split_at(length as usize);
    assert_eq!(
        (word(movie, 0) as usize, &movie[4..8]),
        (movie.len(), &b"moov"[..])
    );

    let (mut rest, mut tracks) = (&movie[8..], 0);
    while !rest.is_empty() {
        let (found, next) = rest.split_at(word(rest, 0) as usize);
        match &found[4..8] {
            b"trak" => {
                check_track(&found[8..], &media);
                tracks += 1;
            }
            b"mvhd" => {}
            _ => panic!("an unexpected box in the index"),
        }
        rest = next;
    }
    assert!(tracks > 0);
});
