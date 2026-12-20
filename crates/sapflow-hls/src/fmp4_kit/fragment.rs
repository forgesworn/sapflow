use super::{
    Error, Track,
    write::{Cursor, reserve_slice},
};

/// An encoded access unit. Payloads remain borrowed and in decode order.
#[derive(Debug, Clone, Copy)]
pub struct Sample<'a> {
    /// Decode duration in the track clock.
    pub duration: u32,
    /// Signed presentation time minus decode time in the same clock.
    pub cts: i32,
    /// True for random access samples.
    pub sync: bool,
    /// Four-byte length-prefixed AVC NAL units or one raw AAC access unit.
    pub data: &'a [u8],
}

/// One contiguous run for a track. The input order determines payload order.
#[derive(Debug, Clone, Copy)]
pub struct TrackRun<'a> {
    /// Track declared in the initialisation segment.
    pub track: Track,
    /// First decode time in the track clock.
    pub base_time: u64,
    /// An empty run has no wire representation.
    pub samples: &'a [Sample<'a>],
}

/// AAC signalling for this fragment.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum AudioMode {
    /// Ordinary live or recording output.
    Standard,
    /// Reference the edited init segment's roll group.
    Roll {
        /// Only set at proven EOF. Shortens the last 1024-frame AAC unit on the wire.
        final_duration: Option<u32>,
    },
}

const MOOF_BASE: u32 = 8 + 16; // header + mfhd
const TRAF_BASE: u32 = 8 + 16 + 20 + 20; // header + tfhd + tfdt + trun prefix
const SAMPLE_SIZE: u32 = 16;
const ROLL_SIZE: u32 = 28;
const MDAT_HEADER: u32 = 8;

impl TrackRun<'_> {
    #[inline]
    fn roll(&self, mode: AudioMode) -> bool {
        self.track == Track::Audio && matches!(mode, AudioMode::Roll { .. })
    }

    #[inline]
    fn overhead(&self, mode: AudioMode) -> u32 {
        TRAF_BASE + if self.roll(mode) { ROLL_SIZE } else { 0 }
    }
}

#[derive(Clone)]
struct Payloads<'a> {
    samples: &'a [Sample<'a>],
    runs: &'a [TrackRun<'a>],
}

impl<'a> Iterator for Payloads<'a> {
    type Item = &'a [u8];

    #[inline]
    fn next(&mut self) -> Option<&'a [u8]> {
        loop {
            if let Some((sample, rest)) = self.samples.split_first() {
                self.samples = rest;
                return Some(sample.data);
            }
            let (run, rest) = self.runs.split_first()?;
            self.runs = rest;
            self.samples = run.samples;
        }
    }

    #[inline]
    fn fold<B, F>(self, mut init: B, mut f: F) -> B
    where
        F: FnMut(B, Self::Item) -> B,
    {
        for sample in self.samples {
            init = f(init, sample.data);
        }
        for run in self.runs {
            for sample in run.samples {
                init = f(init, sample.data);
            }
        }
        init
    }
}

/// Checked layout borrowing the original samples. No heap or temporary MP4 boxes.
#[derive(Debug)]
pub struct Fragment<'a> {
    sequence: u32,
    pub(super) runs: &'a [TrackRun<'a>],
    mode: AudioMode,
    moof: u32,
    mdat: u32,
    second_offset: u32,
    audio_bytes: u32,
    total: usize,
}

impl<'a> Fragment<'a> {
    /// Explicit sequence-only fragment with no tracks and an empty mdat.
    /// Use only for compatibility with a producer that emits empty parts.
    /// [`Self::new`] still refuses accidental empty input.
    pub fn empty(sequence: u32) -> Self {
        Self {
            sequence,
            runs: &[],
            mode: AudioMode::Standard,
            moof: MOOF_BASE,
            mdat: MDAT_HEADER,
            second_offset: 0,
            audio_bytes: 0,
            total: (MOOF_BASE + MDAT_HEADER) as usize,
        }
    }

    /// Calculate lengths and check all offsets before touching output.
    pub fn new(sequence: u32, runs: &'a [TrackRun<'a>], mode: AudioMode) -> Result<Self, Error> {
        let mut moof = MOOF_BASE;
        let mut payload = 0u64;
        let mut last_offset = 0u32;
        let mut seen = 0;
        let mut last_audio = None;
        let mut audio_bytes = 0u32;
        for run in runs {
            if run.samples.is_empty() {
                continue;
            }
            let bit = run.track as u32;
            if seen & bit != 0 {
                return Err(Error::DuplicateTrack);
            }
            seen |= bit;
            if run.track == Track::Audio {
                last_audio = run.samples.last().map(|sample| sample.duration);
            }
            let count = u32::try_from(run.samples.len()).map_err(|_| Error::Overflow)?;
            moof = count
                .checked_mul(SAMPLE_SIZE)
                .and_then(|n| n.checked_add(run.overhead(mode)))
                .and_then(|n| n.checked_add(moof))
                .ok_or(Error::Overflow)?;
            last_offset = payload as u32;
            // `count < 2^28`, so if every sample fits in u32 then the sum is < 2^60 and
            // cannot wrap u64. Accumulate 2-wide and validate upper bits once per run.
            let (run_payload, len_or) = if let [sample] = run.samples {
                let len = sample.data.len();
                (len as u64, len)
            } else {
                let (chunks, tail) = run.samples.as_chunks::<2>();
                let mut s0 = 0u64;
                let mut s1 = 0u64;
                let mut or = 0usize;
                for [a, b] in chunks {
                    let (la, lb) = (a.data.len(), b.data.len());
                    or |= la | lb;
                    s0 = s0.wrapping_add(la as u64);
                    s1 = s1.wrapping_add(lb as u64);
                }
                let mut sum = s0.wrapping_add(s1);
                if let [sample] = tail {
                    let len = sample.data.len();
                    or |= len;
                    sum = sum.wrapping_add(len as u64);
                }
                (sum, or)
            };
            if (len_or as u64) > u64::from(u32::MAX) {
                return Err(Error::Overflow);
            }
            payload = payload.wrapping_add(run_payload);
            if payload > u64::from(u32::MAX) {
                return Err(Error::Overflow);
            }
            if run.track == Track::Audio {
                audio_bytes = run_payload as u32;
            }
        }
        if seen == 0 {
            return Err(Error::Empty);
        }
        if let AudioMode::Roll {
            final_duration: Some(n),
        } = mode
            && (last_audio != Some(1024) || !(1..=1024).contains(&n))
        {
            return Err(Error::Timing);
        }
        // Run starts are monotonic. Only the last start must fit a signed offset.
        let last = u64::from(moof) + u64::from(MDAT_HEADER) + u64::from(last_offset);
        if last > i32::MAX as u64 {
            return Err(Error::Overflow);
        }
        let mdat = (payload as u32)
            .checked_add(MDAT_HEADER)
            .ok_or(Error::Overflow)?;
        let total =
            usize::try_from(u64::from(moof) + u64::from(mdat)).map_err(|_| Error::Overflow)?;
        Ok(Self {
            sequence,
            runs,
            mode,
            moof,
            mdat,
            second_offset: last as u32,
            audio_bytes,
            total,
        })
    }

    /// Exact contiguous output size, including payload.
    #[inline]
    pub fn encoded_len(&self) -> usize {
        self.total
    }

    /// Size of the moof and mdat header together.
    #[inline]
    pub fn header_len(&self) -> usize {
        (self.moof + MDAT_HEADER) as usize
    }

    /// Exact storage for [`Self::parts_with_packed_audio`], including the header.
    #[inline]
    pub fn packed_audio_len(&self) -> usize {
        self.header_len() + self.audio_bytes as usize
    }

    /// Borrow payload slices in wire order, for vectored I/O after the header.
    #[inline]
    pub fn payloads(&self) -> impl Iterator<Item = &'a [u8]> + '_ {
        Payloads {
            samples: &[],
            runs: self.runs,
        }
    }

    /// Write just the header into caller storage, leaving media in place.
    pub fn write_header<'b>(&self, dst: &'b mut [u8]) -> Result<&'b [u8], Error> {
        let out = reserve_slice(dst, self.header_len())?;
        self.write_header_exact(out);
        Ok(out)
    }

    /// Write the complete part into caller storage. Copies each payload once.
    pub fn write_into<'b>(&self, dst: &'b mut [u8]) -> Result<&'b [u8], Error> {
        let out = reserve_slice(dst, self.total)?;
        let (header, mut payloads) = out.split_at_mut(self.header_len());
        self.write_header_exact(header);
        for run in self.runs {
            for sample in run.samples {
                let slot = payloads.split_off_mut(..sample.data.len()).unwrap();
                slot.copy_from_slice(sample.data);
            }
        }
        debug_assert!(payloads.is_empty());
        Ok(out)
    }

    /// Own the complete moof and mdat header with one exact reservation.
    /// Append the original sample buffers in [`Self::payloads`] order. This
    /// lets a queue retain the fragment after the borrowed run descriptors
    /// expire, without copying any media into the header allocation.
    pub fn header_vec(&self) -> Result<Vec<u8>, Error> {
        let len = self.header_len();
        let mut out = Vec::new();
        out.try_reserve_exact(len).map_err(|_| Error::Allocation)?;
        self.push_header(&mut out, len);
        debug_assert_eq!(out.len(), len);
        Ok(out)
    }

    /// Produce one owned fragment with a single exact reservation.
    pub fn to_vec(&self) -> Result<Vec<u8>, Error> {
        let mut out = Vec::new();
        out.try_reserve_exact(self.total)
            .map_err(|_| Error::Allocation)?;
        self.push_header(&mut out, self.header_len());
        for run in self.runs {
            for sample in run.samples {
                out.extend_from_slice(sample.data);
            }
        }
        debug_assert_eq!(out.len(), self.total);
        Ok(out)
    }

    fn push_header(&self, out: &mut Vec<u8>, len: usize) {
        // Avoid zeroing via `resize` on the common single-sample standard header (112 B).
        if let [run] = self.runs
            && let [s] = run.samples
            && !run.roll(self.mode)
        {
            let flags = if s.sync { 0x0200_0000 } else { 0x0101_0000 };
            let words = [
                self.moof,
                u32::from_be_bytes(*b"moof"),
                16,
                u32::from_be_bytes(*b"mfhd"),
                0,
                self.sequence,
                TRAF_BASE + SAMPLE_SIZE,
                u32::from_be_bytes(*b"traf"),
                16,
                u32::from_be_bytes(*b"tfhd"),
                0x0002_0000,
                run.track as u32,
                20,
                u32::from_be_bytes(*b"tfdt"),
                1 << 24,
                (run.base_time >> 32) as u32,
                run.base_time as u32,
                20 + SAMPLE_SIZE,
                u32::from_be_bytes(*b"trun"),
                0x0100_0b05,
                1,
                len as u32,
                flags,
                s.duration,
                s.data.len() as u32,
                s.cts as u32,
                self.mdat,
                u32::from_be_bytes(*b"mdat"),
            ];
            out.extend_from_slice(words.map(u32::to_be_bytes).as_flattened());
            return;
        }
        out.resize(len, 0);
        self.write_header_exact(out);
    }

    pub(super) fn write_header_exact(&self, dst: &mut [u8]) {
        let mut out = Cursor::new(dst);
        *out.take_array::<24>() = moof_bytes(self.moof, self.sequence);
        let mut offset = self.header_len() as u32;
        for run in self.runs {
            let count = run.samples.len() as u32;
            if count == 0 {
                continue;
            }
            let roll = run.roll(self.mode);
            *out.take_array::<64>() = run_bytes(
                run.track,
                run.base_time,
                run.overhead(self.mode),
                count,
                offset,
            );
            offset = self.second_offset;
            let last = match self.mode {
                AudioMode::Roll { final_duration } if roll => final_duration,
                _ => None,
            };
            if let [s] = run.samples {
                *out.take_array::<16>() = encode_single_entry(*s, last.unwrap_or(s.duration));
            } else {
                let entries_dst = out.take(run.samples.len() * SAMPLE_SIZE as usize);
                let (chunks, _) = entries_dst.as_chunks_mut::<16>();
                let (dst2, dst_tail) = chunks.as_chunks_mut::<2>();
                let (src2, src_tail) = run.samples.as_chunks::<2>();
                for ([d0, d1], [s0, s1]) in dst2.iter_mut().zip(src2) {
                    *d0 = encode_multi_entry(*s0);
                    *d1 = encode_multi_entry(*s1);
                }
                if let ([d], [s]) = (dst_tail, src_tail) {
                    *d = encode_multi_entry(*s);
                }
                if let Some(final_duration) = last
                    && let Some(last_slot) = chunks.last_mut()
                {
                    last_slot[..4].copy_from_slice(&final_duration.to_be_bytes());
                }
            }
            if roll {
                *out.take_array::<28>() = sbgp_bytes(count);
            }
        }
        *out.take_array::<8>() = mdat_bytes(self.mdat);
        out.finish();
    }
}

#[inline]
fn words_to_bytes<const N: usize, const BYTES: usize>(words: [u32; N]) -> [u8; BYTES] {
    let mut out = [0u8; BYTES];
    out.copy_from_slice(words.map(u32::to_be_bytes).as_flattened());
    out
}

#[inline]
fn moof_bytes(moof: u32, sequence: u32) -> [u8; 24] {
    words_to_bytes([
        moof,
        u32::from_be_bytes(*b"moof"),
        16,
        u32::from_be_bytes(*b"mfhd"),
        0,
        sequence,
    ])
}

#[inline]
fn run_bytes(track: Track, base_time: u64, overhead: u32, count: u32, offset: u32) -> [u8; 64] {
    let entries = SAMPLE_SIZE * count;
    // A single sample uses first_sample_flags before its duration.
    let single = count == 1;
    words_to_bytes([
        overhead + entries,
        u32::from_be_bytes(*b"traf"),
        16,
        u32::from_be_bytes(*b"tfhd"),
        0x0002_0000, // default-base-is-moof
        track as u32,
        20,
        u32::from_be_bytes(*b"tfdt"),
        1 << 24,
        (base_time >> 32) as u32,
        base_time as u32,
        20 + entries,
        u32::from_be_bytes(*b"trun"),
        if single { 0x0100_0b05 } else { 0x0100_0f01 },
        count,
        offset,
    ])
}

#[inline]
fn sbgp_bytes(count: u32) -> [u8; 28] {
    words_to_bytes([
        ROLL_SIZE,
        u32::from_be_bytes(*b"sbgp"),
        0,
        u32::from_be_bytes(*b"roll"),
        1,
        count,
        1,
    ])
}

#[inline]
fn mdat_bytes(mdat: u32) -> [u8; 8] {
    words_to_bytes([mdat, u32::from_be_bytes(*b"mdat")])
}

#[inline]
fn encode_single_entry(s: Sample<'_>, duration: u32) -> [u8; 16] {
    let flags = if s.sync { 0x0200_0000 } else { 0x0101_0000 };
    words_to_bytes([flags, duration, s.data.len() as u32, s.cts as u32])
}

#[inline]
fn encode_multi_entry(s: Sample<'_>) -> [u8; 16] {
    let flags = if s.sync { 0x0200_0000 } else { 0x0101_0000 };
    words_to_bytes([s.duration, s.data.len() as u32, flags, s.cts as u32])
}

#[inline]
fn write_mixed_header_exact<T>(
    sequence: u32,
    moof: u32,
    tracks: [(Track, u64, &[T]); 2],
    dst: &mut [u8],
    mut sample: impl FnMut(&T) -> Sample<'_>,
) -> Result<usize, Error> {
    let header = moof + MDAT_HEADER;
    let mut out = Cursor::new(dst);
    *out.take_array::<24>() = moof_bytes(moof, sequence);
    let mut payload = 0u64;
    for (track, base, frames) in tracks {
        let offset = u32::try_from(payload)
            .ok()
            .and_then(|p| header.checked_add(p))
            .filter(|n| *n <= i32::MAX as u32)
            .ok_or(Error::Overflow)?;
        *out.take_array::<64>() = run_bytes(track, base, TRAF_BASE, frames.len() as u32, offset);
        if let [frame] = frames {
            let s = sample(frame);
            let len = u32::try_from(s.data.len()).map_err(|_| Error::Overflow)?;
            payload = payload.wrapping_add(u64::from(len));
            if payload > u64::from(u32::MAX) {
                return Err(Error::Overflow);
            }
            *out.take_array::<16>() = encode_single_entry(s, s.duration);
        } else {
            let entries_dst = out.take(frames.len() * SAMPLE_SIZE as usize);
            let (chunks, _) = entries_dst.as_chunks_mut::<16>();
            let (dst2, dst_tail) = chunks.as_chunks_mut::<2>();
            let (src2, src_tail) = frames.as_chunks::<2>();
            let mut run_payload = 0u64;
            let mut len_or = 0usize;
            for ([d0, d1], [f0, f1]) in dst2.iter_mut().zip(src2) {
                let s0 = sample(f0);
                let l0 = s0.data.len();
                *d0 = encode_multi_entry(s0);
                let s1 = sample(f1);
                let l1 = s1.data.len();
                *d1 = encode_multi_entry(s1);
                len_or |= l0 | l1;
                run_payload = run_payload.wrapping_add((l0 as u64).wrapping_add(l1 as u64));
            }
            if let ([d], [frame]) = (dst_tail, src_tail) {
                let s = sample(frame);
                let len = s.data.len();
                len_or |= len;
                run_payload = run_payload.wrapping_add(len as u64);
                *d = encode_multi_entry(s);
            }
            if (len_or as u64) > u64::from(u32::MAX) {
                return Err(Error::Overflow);
            }
            payload = payload.wrapping_add(run_payload);
            if payload > u64::from(u32::MAX) {
                return Err(Error::Overflow);
            }
        }
    }
    let mdat = (payload as u32)
        .checked_add(MDAT_HEADER)
        .ok_or(Error::Overflow)?;
    let total = usize::try_from(u64::from(moof) + u64::from(mdat)).map_err(|_| Error::Overflow)?;
    *out.take_array::<8>() = mdat_bytes(mdat);
    out.finish();
    Ok(total)
}

/// Build a standard video-then-audio header directly from two non-empty
/// slices of caller-owned frames. The projection is called once per frame,
/// in wire order. The result is the owned header and the total encoded length
/// including media. Retain the original payloads in that same order.
///
/// Use [`Fragment`] for alternate track order, roll groups or caller storage.
pub fn mixed_header<T>(
    sequence: u32,
    video_base: u64,
    video: &[T],
    audio_base: u64,
    audio: &[T],
    mut sample: impl FnMut(&T) -> Sample<'_>,
) -> Result<(Vec<u8>, usize), Error> {
    if video.is_empty() || audio.is_empty() {
        return Err(Error::Empty);
    }
    let count = video
        .len()
        .checked_add(audio.len())
        .and_then(|n| u32::try_from(n).ok())
        .ok_or(Error::Overflow)?;
    let moof = count
        .checked_mul(SAMPLE_SIZE)
        .and_then(|n| n.checked_add(MOOF_BASE + 2 * TRAF_BASE))
        .ok_or(Error::Overflow)?;
    let header = moof
        .checked_add(MDAT_HEADER)
        .filter(|n| *n <= i32::MAX as u32)
        .ok_or(Error::Overflow)?;
    let header_len = usize::try_from(header).map_err(|_| Error::Overflow)?;
    let mut out = Vec::new();
    out.try_reserve_exact(header_len)
        .map_err(|_| Error::Allocation)?;
    let tracks = [
        (Track::Video, video_base, video),
        (Track::Audio, audio_base, audio),
    ];
    if header_len > 256 {
        out.resize(header_len, 0);
        let total = write_mixed_header_exact(sequence, moof, tracks, &mut out, sample)?;
        return Ok((out, total));
    }
    out.extend_from_slice(&moof_bytes(moof, sequence));
    let mut payload = 0u64;
    for (track, base, frames) in tracks {
        let offset = u32::try_from(payload)
            .ok()
            .and_then(|p| header.checked_add(p))
            .filter(|n| *n <= i32::MAX as u32)
            .ok_or(Error::Overflow)?;
        out.extend_from_slice(&run_bytes(
            track,
            base,
            TRAF_BASE,
            frames.len() as u32,
            offset,
        ));
        if let [frame] = frames {
            let s = sample(frame);
            let len = u32::try_from(s.data.len()).map_err(|_| Error::Overflow)?;
            payload = payload.wrapping_add(u64::from(len));
            if payload > u64::from(u32::MAX) {
                return Err(Error::Overflow);
            }
            out.extend_from_slice(&encode_single_entry(s, s.duration));
        } else {
            let mut run_payload = 0u64;
            let mut len_or = 0usize;
            for frame in frames {
                let s = sample(frame);
                let len = s.data.len();
                len_or |= len;
                run_payload = run_payload.wrapping_add(len as u64);
                out.extend_from_slice(&encode_multi_entry(s));
            }
            if (len_or as u64) > u64::from(u32::MAX) {
                return Err(Error::Overflow);
            }
            payload = payload.wrapping_add(run_payload);
            if payload > u64::from(u32::MAX) {
                return Err(Error::Overflow);
            }
        }
    }
    let mdat = (payload as u32)
        .checked_add(MDAT_HEADER)
        .ok_or(Error::Overflow)?;
    let total = usize::try_from(u64::from(moof) + u64::from(mdat)).map_err(|_| Error::Overflow)?;
    out.extend_from_slice(&mdat_bytes(mdat));
    debug_assert_eq!(out.len(), header_len);
    Ok((out, total))
}
