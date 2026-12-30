//! The index that turns a finished recording into an ordinary MP4.
//!
//! A recording is written as fragments, so a server that dies half way still
//! leaves a file that plays. The price is that nothing in the file says where
//! its samples are: a browser reads the whole of it before the first picture.
//!
//! [`RecordingIndex`] notes every sample as its fragment is written, and at the
//! end makes the two writes that change that without moving any media:
//!
//! 1. A `free` box holding a complete `moov` goes after the last fragment.
//!    Players skip `free`, so the file is still the fragmented recording it was.
//! 2. Sixteen bytes over the start of the first `moov` make everything from
//!    there to the new one a single `mdat`. That one write hides the fragments
//!    and brings the index into view: the file is `ftyp`, `mdat`, `moov`.
//!
//! A recording this module cannot describe exactly keeps its fragments. So
//! does one whose tables would pass the memory limit it was given.

use crate::fmp4::{AUDIO_TRACK, InvalidFileFragment, VIDEO_TRACK, box_at, moof_tracks, u32_at};

/// A fragment's `trun` for one sample: data offset, first sample's flags, then
/// duration, size and signed composition offset.
const LONE: u32 = 0x0100_0b05;
/// A fragment's `trun` for a run: data offset, then for each sample duration,
/// size, flags and signed composition offset.
const RUN: u32 = 0x0100_0f01;
/// The bit of a sample's flags that says it is not a sync sample.
const NOT_SYNC: u32 = 0x0001_0000;
/// A full box's version 1, no flags: 64-bit times, or signed offsets in `ctts`.
const VERSION_1: u32 = 0x0100_0000;

/// Why a recording keeps its fragments instead of getting an index.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum IndexRefusal {
    /// Its sample tables passed the memory limit.
    TooLarge,
    /// A track's decode times do not rise from each sample to the next.
    DecodeOrder,
    /// The header has a track that got no samples.
    EmptyTrack,
    /// It holds something this module does not write itself, or a number that
    /// does not fit its table.
    Unsupported,
}

impl IndexRefusal {
    /// The reason in a word or two, for the log.
    pub fn as_str(self) -> &'static str {
        match self {
            Self::TooLarge => "too-large",
            Self::DecodeOrder => "decode-order",
            Self::EmptyTrack => "empty-track",
            Self::Unsupported => "unsupported",
        }
    }
}

impl From<InvalidFileFragment> for IndexRefusal {
    fn from(_: InvalidFileFragment) -> Self {
        Self::Unsupported
    }
}

/// The two writes that finish a recording, in order. The first must be on disk
/// before the second is made.
#[derive(Debug, PartialEq, Eq)]
pub struct RecordingTail {
    /// The file's length without the index, which is where `append` goes.
    pub end: u64,
    /// A `free` box with the new `moov` inside.
    pub append: Vec<u8>,
    /// Where `switch` goes: the start of the first `moov`.
    pub switch_at: u64,
    /// The header of an `mdat` that reaches to the new `moov`.
    pub switch: [u8; 16],
}

/// Notes where every sample of one recording lies while it is written.
pub struct RecordingIndex {
    audio_rate: Option<u32>,
    limit: usize,
    header: usize,
    /// Where the next fragment starts in the file.
    end: u64,
    tracks: [Option<TrackSamples>; 2],
    refused: Option<IndexRefusal>,
}

impl RecordingIndex {
    /// For a file that begins with `header_len` bytes of `ftyp` and `moov`.
    /// `limit` is the most its sample tables may take, in bytes.
    pub fn new(header_len: usize, audio_rate: Option<u32>, limit: usize) -> Self {
        Self {
            audio_rate,
            limit,
            header: header_len,
            end: header_len as u64,
            tracks: [None, None],
            refused: None,
        }
    }

    /// Notes one `moof` and `mdat`, exactly as written after the last. After a
    /// refusal it does nothing.
    pub fn add(&mut self, fragment: &[u8]) {
        if self.refused.is_some() {
            return;
        }
        let noted = self.note(fragment);
        self.end = self.end.saturating_add(fragment.len() as u64);
        if let Err(refusal) = noted {
            self.refuse(refusal);
        } else if self.bytes() > self.limit {
            self.refuse(IndexRefusal::TooLarge);
        }
    }

    /// What the sample tables hold so far, in bytes.
    pub fn bytes(&self) -> usize {
        self.tracks.iter().flatten().map(TrackSamples::bytes).sum()
    }

    /// Gives the index up and frees its tables. The first reason stands.
    pub fn refuse(&mut self, refusal: IndexRefusal) {
        self.refused.get_or_insert(refusal);
        self.tracks = [None, None];
    }

    fn note(&mut self, fragment: &[u8]) -> Result<(), IndexRefusal> {
        let (moof_end, kind) = box_at(fragment, 0, fragment.len())?;
        let (media_end, media) = box_at(fragment, moof_end, fragment.len())?;
        if kind != b"moof" || media != b"mdat" || media_end != fragment.len() {
            return Err(IndexRefusal::Unsupported);
        }
        for track in moof_tracks(fragment, moof_end, self.audio_rate)? {
            let run = fragment
                .get(track.run.clone())
                .ok_or(IndexRefusal::Unsupported)?;
            let (offset, samples) = samples(run)?;
            let mut end = offset;
            for sample in samples.clone() {
                end = end
                    .checked_add(sample.size as usize)
                    .ok_or(IndexRefusal::Unsupported)?;
            }
            if offset < moof_end + 8 || end > media_end {
                return Err(IndexRefusal::Unsupported);
            }
            let slot = match track.track {
                VIDEO_TRACK => 0,
                AUDIO_TRACK => 1,
                _ => return Err(IndexRefusal::Unsupported),
            };
            let at = self
                .end
                .checked_add(offset as u64)
                .ok_or(IndexRefusal::Unsupported)?;
            self.tracks[slot]
                .get_or_insert_with(|| TrackSamples::new(track.track, track.rate, track.ticks))
                .add(track.ticks, at, samples)?;
        }
        Ok(())
    }

    /// Makes the index for the file as written, whose first bytes are now
    /// `header`: the same `ftyp` and `moov`, with the duration filled in.
    pub fn finish(mut self, header: &[u8]) -> Result<RecordingTail, IndexRefusal> {
        if let Some(refusal) = self.refused {
            return Err(refusal);
        }
        let (switch_at, kind) = box_at(header, 0, header.len())?;
        let (header_end, old) = box_at(header, switch_at, header.len())?;
        if kind != b"ftyp" || old != b"moov" || header_end != self.header {
            return Err(IndexRefusal::Unsupported);
        }
        let old = Header::read(&header[switch_at..])?;
        let mut timescale = 1;
        for track in self.tracks.iter().flatten() {
            timescale = common_multiple(timescale, track.rate)?;
        }
        let mut tracks = Vec::with_capacity(old.tracks.len());
        for (id, header) in old.tracks {
            let samples = self
                .tracks
                .iter_mut()
                .find_map(|slot| slot.take_if(|track| track.id == id))
                .ok_or(IndexRefusal::EmptyTrack)?;
            if u32_at(header.media, 28)? != samples.rate {
                return Err(IndexRefusal::Unsupported);
            }
            let times = samples.times(timescale)?;
            tracks.push((header, samples, times));
        }
        // Samples of a track the header does not have.
        if tracks.is_empty() || self.tracks.iter().any(Option::is_some) {
            return Err(IndexRefusal::Unsupported);
        }
        let longest = tracks.iter().map(|(_, _, times)| times.track).max();

        // The new `moov` starts after the `free` header that hides it.
        let media_end = self.end.checked_add(8).ok_or(IndexRefusal::Unsupported)?;
        let held: usize = tracks.iter().map(|(_, samples, _)| samples.bytes()).sum();
        let mut append = Vec::with_capacity(held + 2 * header.len() + 1024);
        put_box(&mut append, b"free", |append| {
            put_box(append, b"moov", |moov| {
                let at = moov.len();
                moov.extend_from_slice(old.movie);
                set(moov, at + 28, &timescale.to_be_bytes());
                set(moov, at + 32, &longest.unwrap_or(0).to_be_bytes());
                for (header, samples, times) in tracks {
                    samples.write(moov, &header, &times)?;
                }
                Ok(())
            })
        })?;

        let mut switch = [0; 16];
        switch[..4].copy_from_slice(&1u32.to_be_bytes());
        switch[4..8].copy_from_slice(b"mdat");
        switch[8..].copy_from_slice(&(media_end - switch_at as u64).to_be_bytes());
        Ok(RecordingTail {
            end: self.end,
            append,
            switch_at: switch_at as u64,
            switch,
        })
    }
}

/// One entry of a `trun`.
struct Sample {
    duration: u32,
    size: u32,
    sync: bool,
    /// Composition time less decode time.
    shift: i32,
}

/// Where a `trun`'s samples start, counted from its `moof`, and the samples.
fn samples(run: &[u8]) -> Result<(usize, impl Iterator<Item = Sample> + Clone + '_), IndexRefusal> {
    let (form, count) = (u32_at(run, 8)?, u32_at(run, 12)? as usize);
    let offset = u32_at(run, 16)? as usize;
    let (first, stride) = match form {
        LONE if count == 1 => (24, 12),
        RUN if count > 0 => (20, 16),
        _ => return Err(IndexRefusal::Unsupported),
    };
    let entries = run.get(first..).ok_or(IndexRefusal::Unsupported)?;
    if count.checked_mul(stride) != Some(entries.len()) {
        return Err(IndexRefusal::Unsupported);
    }
    let lone_flags = if form == LONE {
        Some(u32_at(run, 20)?)
    } else {
        None
    };
    let samples = entries.chunks_exact(stride).map(move |entry| {
        let word = |index: usize| {
            entry[index * 4..index * 4 + 4]
                .iter()
                .fold(0, |word, byte| (word << 8) | u32::from(*byte))
        };
        let (flags, shift) = match lone_flags {
            Some(flags) => (flags, word(2)),
            None => (word(2), word(3)),
        };
        Sample {
            duration: word(0),
            size: word(1),
            sync: flags & NOT_SYNC == 0,
            shift: shift.cast_signed(),
        }
    });
    Ok((offset, samples))
}

/// A run-length coded table as `stts` and `ctts` hold it: a count and a value
/// for each stretch of equal values.
#[derive(Default)]
struct Runs {
    table: Vec<u8>,
    count: u32,
    value: u32,
}

impl Runs {
    fn push(&mut self, value: u32) {
        if self.count == 0 || self.value != value {
            self.close();
            self.value = value;
        }
        self.count += 1;
    }

    /// Writes the stretch being counted.
    fn close(&mut self) {
        if self.count > 0 {
            note(&mut self.table, &self.count.to_be_bytes());
            note(&mut self.table, &self.value.to_be_bytes());
            self.count = 0;
        }
    }
}

/// The samples of one track, in tables already encoded as the file holds them.
struct TrackSamples {
    id: u32,
    rate: u32,
    /// The first sample's decode time.
    start: u64,
    /// The newest sample's decode time and duration.
    last: Option<(u64, u32)>,
    /// The earliest and latest moment any sample is shown.
    shown: (i64, i64),
    count: u32,
    deltas: Runs,
    shifts: Runs,
    /// Whether some sample is shown before it is decoded.
    negative: bool,
    sizes: Vec<u8>,
    /// The numbers of the sync samples. Video only: every audio sample is one.
    sync: Vec<u8>,
    /// One chunk for each fragment's run of samples.
    chunks: Vec<u8>,
    /// Stretches of chunks with the same number of samples.
    chunk_runs: Vec<u8>,
    per_chunk: u32,
}

/// A track's durations, and its edit list where it does not start with the file.
struct Times {
    /// In the track's timescale.
    media: u64,
    /// In the movie's timescale.
    track: u64,
    /// In the movie's timescale, how long until the first sample is shown and
    /// how long the track then lasts; and in the track's, how far into its
    /// samples it starts.
    edits: Option<(u64, u64, u64)>,
}

impl TrackSamples {
    fn new(id: u32, rate: u32, start: u64) -> Self {
        Self {
            id,
            rate,
            start,
            last: None,
            shown: (i64::MAX, i64::MIN),
            count: 0,
            deltas: Runs::default(),
            shifts: Runs::default(),
            negative: false,
            sizes: Vec::new(),
            sync: Vec::new(),
            chunks: Vec::new(),
            chunk_runs: Vec::new(),
            per_chunk: 0,
        }
    }

    fn bytes(&self) -> usize {
        [
            &self.deltas.table,
            &self.shifts.table,
            &self.sizes,
            &self.sync,
            &self.chunks,
            &self.chunk_runs,
        ]
        .into_iter()
        .map(Vec::len)
        .sum()
    }

    /// Notes one fragment's run of samples: the decode time of its first, and
    /// where that lies in the file.
    fn add(
        &mut self,
        ticks: u64,
        at: u64,
        samples: impl Iterator<Item = Sample>,
    ) -> Result<(), IndexRefusal> {
        let before = self.count;
        let mut decode = ticks;
        for sample in samples {
            // A sample lasts until the next one, across a gap too.
            if let Some((last, _)) = self.last {
                let delta = decode
                    .checked_sub(last)
                    .filter(|delta| *delta > 0)
                    .ok_or(IndexRefusal::DecodeOrder)?;
                self.deltas
                    .push(u32::try_from(delta).map_err(|_| IndexRefusal::Unsupported)?);
            }
            let shown = i64::try_from(decode)
                .ok()
                .and_then(|decode| decode.checked_add(i64::from(sample.shift)))
                .ok_or(IndexRefusal::Unsupported)?;
            let until = shown
                .checked_add(i64::from(sample.duration))
                .ok_or(IndexRefusal::Unsupported)?;
            self.shown = (self.shown.0.min(shown), self.shown.1.max(until));
            self.shifts.push(sample.shift.cast_unsigned());
            self.negative |= sample.shift < 0;
            self.count = self.count.checked_add(1).ok_or(IndexRefusal::Unsupported)?;
            note(&mut self.sizes, &sample.size.to_be_bytes());
            if sample.sync && self.id == VIDEO_TRACK {
                note(&mut self.sync, &self.count.to_be_bytes());
            }
            self.last = Some((decode, sample.duration));
            decode = decode
                .checked_add(u64::from(sample.duration))
                .ok_or(IndexRefusal::Unsupported)?;
        }
        note(&mut self.chunks, &at.to_be_bytes());
        let samples = self.count - before;
        if samples != self.per_chunk {
            let chunk =
                u32::try_from(self.chunks.len() / 8).map_err(|_| IndexRefusal::Unsupported)?;
            for value in [chunk, samples, 1] {
                note(&mut self.chunk_runs, &value.to_be_bytes());
            }
            self.per_chunk = samples;
        }
        Ok(())
    }

    /// The track's times in a movie whose `timescale` is a multiple of its own.
    fn times(&self, timescale: u32) -> Result<Times, IndexRefusal> {
        let scale = u64::from(timescale / self.rate);
        let (decode, duration) = self.last.ok_or(IndexRefusal::EmptyTrack)?;
        let first = self.shown.0;
        let until = u64::try_from(self.shown.1).map_err(|_| IndexRefusal::Unsupported)?;
        let media = until.max(decode + u64::from(duration)) - self.start;
        let times = if self.start == 0 {
            // Its own clock is the file's.
            Some((None, media.checked_mul(scale)))
        } else {
            u64::try_from(first)
                .ok()
                .and_then(|first| first.checked_sub(self.start).zip(Some(first)))
                .and_then(|(skipped, first)| {
                    let empty = first.checked_mul(scale)?;
                    let shown = (until - first).checked_mul(scale)?;
                    Some((Some((empty, shown, skipped)), empty.checked_add(shown)))
                })
        };
        match times {
            Some((edits, Some(track))) => Ok(Times {
                media,
                track,
                edits,
            }),
            _ => Err(IndexRefusal::Unsupported),
        }
    }

    /// Writes the track, freeing each table once it is copied.
    fn write(
        mut self,
        moov: &mut Vec<u8>,
        header: &TrackHeader<'_>,
        times: &Times,
    ) -> Result<(), IndexRefusal> {
        // Nothing follows the last sample, so it lasts as long as it says.
        self.deltas
            .push(self.last.map_or(0, |(_, duration)| duration));
        self.deltas.close();
        self.shifts.close();
        let shifted = self.shifts.table.len() > 8 || self.shifts.value != 0;
        let all_sync = self.id != VIDEO_TRACK || self.sync.len() == self.sizes.len();
        put_box(moov, b"trak", |trak| {
            let at = trak.len();
            trak.extend_from_slice(header.track);
            set(trak, at + 36, &times.track.to_be_bytes());
            if let Some((empty, shown, skipped)) = times.edits {
                put_box(trak, b"edts", |edts| {
                    put_box(edts, b"elst", |elst| {
                        put(elst, VERSION_1);
                        put(elst, 2);
                        for (duration, from) in [(empty, u64::MAX), (shown, skipped)] {
                            elst.extend_from_slice(&duration.to_be_bytes());
                            elst.extend_from_slice(&from.to_be_bytes());
                            put(elst, 0x0001_0000);
                        }
                        Ok(())
                    })
                })?;
            }
            put_box(trak, b"mdia", |mdia| {
                let at = mdia.len();
                mdia.extend_from_slice(header.media);
                set(mdia, at + 32, &times.media.to_be_bytes());
                mdia.extend_from_slice(header.handler);
                put_box(mdia, b"minf", |minf| {
                    minf.extend_from_slice(header.kind);
                    minf.extend_from_slice(header.data);
                    put_box(minf, b"stbl", |stbl| {
                        stbl.extend_from_slice(header.samples);
                        put_table(stbl, b"stts", 0, 8, self.deltas.table)?;
                        if shifted {
                            let version = if self.negative { VERSION_1 } else { 0 };
                            put_table(stbl, b"ctts", version, 8, self.shifts.table)?;
                        }
                        if !all_sync {
                            put_table(stbl, b"stss", 0, 4, self.sync)?;
                        }
                        put_table(stbl, b"stsc", 0, 12, self.chunk_runs)?;
                        put_table(stbl, b"stsz", 0, 4, self.sizes)?;
                        put_table(stbl, b"co64", 0, 8, self.chunks)
                    })
                })
            })
        })
    }
}

/// What a recording's first `moov` says about one track, as whole boxes.
struct TrackHeader<'a> {
    /// `tkhd`
    track: &'a [u8],
    /// `mdhd`
    media: &'a [u8],
    /// `hdlr`
    handler: &'a [u8],
    /// `vmhd` or `smhd`
    kind: &'a [u8],
    /// `dinf`
    data: &'a [u8],
    /// `stsd`
    samples: &'a [u8],
}

/// A recording's first `moov`, without the parts only fragments need.
struct Header<'a> {
    /// `mvhd`
    movie: &'a [u8],
    tracks: Vec<(u32, TrackHeader<'a>)>,
}

impl<'a> Header<'a> {
    fn read(moov: &'a [u8]) -> Result<Self, IndexRefusal> {
        let (mut movie, mut tracks) = (None, Vec::new());
        for child in children(moov) {
            match child? {
                (b"mvhd", child) if movie.is_none() => movie = Some(child),
                (b"mvex", _) => {}
                (b"trak", child) if tracks.len() < 2 => tracks.push(TrackHeader::read(child)?),
                _ => return Err(IndexRefusal::Unsupported),
            }
        }
        let movie = movie.ok_or(IndexRefusal::Unsupported)?;
        full_box(movie, 120)?;
        Ok(Self { movie, tracks })
    }
}

impl<'a> TrackHeader<'a> {
    fn read(trak: &'a [u8]) -> Result<(u32, Self), IndexRefusal> {
        let [track, mdia] = one_of_each(trak, [b"tkhd", b"mdia"])?;
        full_box(track, 104)?;
        let id = u32_at(track, 28)?;
        let [media, handler, minf] = one_of_each(mdia, [b"mdhd", b"hdlr", b"minf"])?;
        full_box(media, 44)?;
        let kind = if id == VIDEO_TRACK { b"vmhd" } else { b"smhd" };
        let [kind, data, stbl] = one_of_each(minf, [kind, b"dinf", b"stbl"])?;
        // A fragmented file's own tables are empty.
        let [samples, ..] = one_of_each(stbl, [b"stsd", b"stts", b"stsc", b"stsz", b"stco"])?;
        let header = Self {
            track,
            media,
            handler,
            kind,
            data,
            samples,
        };
        Ok((id, header))
    }
}

/// A box this module rewrites must be version 1 and of the length it expects.
fn full_box(found: &[u8], length: usize) -> Result<(), IndexRefusal> {
    if found.len() == length && found.get(8) == Some(&1) {
        Ok(())
    } else {
        Err(IndexRefusal::Unsupported)
    }
}

/// The boxes inside `parent`, each with its kind.
fn children(parent: &[u8]) -> impl Iterator<Item = Result<(&[u8; 4], &[u8]), IndexRefusal>> {
    let mut at = Some(8);
    std::iter::from_fn(move || {
        let start = at.filter(|at| *at < parent.len())?;
        let child = box_at(parent, start, parent.len())
            .ok()
            .and_then(|(end, kind)| Some((end, kind.first_chunk()?, parent.get(start..end)?)));
        // Nothing after a broken box can be found.
        at = child.map(|(end, ..)| end);
        Some(
            child
                .map(|(_, kind, whole)| (kind, whole))
                .ok_or(IndexRefusal::Unsupported),
        )
    })
}

/// The boxes inside `parent` in the order of `kinds`, when it holds one of each
/// and nothing else.
fn one_of_each<'a, const N: usize>(
    parent: &'a [u8],
    kinds: [&[u8; 4]; N],
) -> Result<[&'a [u8]; N], IndexRefusal> {
    let mut found: [&[u8]; N] = [&[]; N];
    for child in children(parent) {
        let (kind, whole) = child?;
        let slot = kinds
            .iter()
            .position(|wanted| *wanted == kind)
            .filter(|slot| found[*slot].is_empty())
            .ok_or(IndexRefusal::Unsupported)?;
        found[slot] = whole;
    }
    if found.iter().any(|whole| whole.is_empty()) {
        return Err(IndexRefusal::Unsupported);
    }
    Ok(found)
}

/// The smallest timescale that both are whole parts of, so that no time is
/// rounded.
fn common_multiple(a: u32, b: u32) -> Result<u32, IndexRefusal> {
    let (mut divisor, mut rest) = (a, b);
    while rest != 0 {
        (divisor, rest) = (rest, divisor % rest);
    }
    a.checked_div(divisor)
        .and_then(|part| part.checked_mul(b))
        .filter(|multiple| *multiple > 0)
        .ok_or(IndexRefusal::Unsupported)
}

/// Adds a number to a table held until the file ends. It grows by an eighth,
/// not twofold: what it takes stays close to the length the limit counts.
pub(crate) fn note(table: &mut Vec<u8>, number: &[u8]) {
    if table.capacity() - table.len() < number.len() {
        table.reserve_exact((table.len() / 8).max(256));
    }
    table.extend_from_slice(number);
}

fn put(out: &mut Vec<u8>, value: u32) {
    out.extend_from_slice(&value.to_be_bytes());
}

fn set(out: &mut [u8], at: usize, value: &[u8]) {
    out[at..at + value.len()].copy_from_slice(value);
}

/// Writes a box and then fills in its size.
fn put_box(
    out: &mut Vec<u8>,
    kind: &[u8; 4],
    body: impl FnOnce(&mut Vec<u8>) -> Result<(), IndexRefusal>,
) -> Result<(), IndexRefusal> {
    let at = out.len();
    put(out, 0);
    out.extend_from_slice(kind);
    body(out)?;
    let size = u32::try_from(out.len() - at).map_err(|_| IndexRefusal::Unsupported)?;
    set(out, at, &size.to_be_bytes());
    Ok(())
}

/// Writes a sample table whose entries take `entry` bytes each.
fn put_table(
    out: &mut Vec<u8>,
    kind: &[u8; 4],
    version: u32,
    entry: usize,
    table: Vec<u8>,
) -> Result<(), IndexRefusal> {
    let count = u32::try_from(table.len() / entry).map_err(|_| IndexRefusal::Unsupported)?;
    put_box(out, kind, |out| {
        put(out, version);
        if kind == b"stsz" {
            // The samples do not share one size.
            put(out, 0);
        }
        put(out, count);
        out.extend_from_slice(&table);
        Ok(())
    })
}
