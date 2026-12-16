use crate::{
    Error, Track,
    write::{Buffer, Output},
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
    fn roll(&self, mode: AudioMode) -> bool {
        self.track == Track::Audio && matches!(mode, AudioMode::Roll { .. })
    }

    fn overhead(&self, mode: AudioMode) -> u32 {
        TRAF_BASE + if self.roll(mode) { ROLL_SIZE } else { 0 }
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
        let mut payload = 0u32;
        let mut last_offset = 0;
        let mut seen = 0;
        let mut last_audio = None;
        let mut audio_bytes = 0;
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
            last_offset = payload;
            for sample in run.samples {
                let len = u32::try_from(sample.data.len()).map_err(|_| Error::Overflow)?;
                payload = payload.checked_add(len).ok_or(Error::Overflow)?;
            }
            if run.track == Track::Audio {
                audio_bytes = payload - last_offset;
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
        let mdat = payload.checked_add(MDAT_HEADER).ok_or(Error::Overflow)?;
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
    pub fn encoded_len(&self) -> usize {
        self.total
    }

    /// Size of the moof and mdat header together.
    pub fn header_len(&self) -> usize {
        (self.moof + MDAT_HEADER) as usize
    }

    /// Exact storage for [`Self::parts_with_packed_audio`], including the header.
    pub fn packed_audio_len(&self) -> usize {
        self.header_len() + self.audio_bytes as usize
    }

    /// Borrow payload slices in wire order, for vectored I/O after the header.
    pub fn payloads(&self) -> impl Iterator<Item = &'a [u8]> + '_ {
        self.runs.iter().flat_map(|r| r.samples).map(|s| s.data)
    }

    /// Write just the header into caller storage, leaving media in place.
    pub fn write_header<'b>(&self, dst: &'b mut [u8]) -> Result<&'b [u8], Error> {
        let mut out = Buffer::new(dst, self.header_len())?;
        self.header(&mut out);
        Ok(out.finish())
    }

    /// Write the complete part into caller storage. Copies each payload once.
    pub fn write_into<'b>(&self, dst: &'b mut [u8]) -> Result<&'b [u8], Error> {
        let mut out = Buffer::new(dst, self.total)?;
        self.emit(&mut out);
        Ok(out.finish())
    }

    /// Own the complete moof and mdat header with one exact reservation.
    /// Append the original sample buffers in [`Self::payloads`] order. This
    /// lets a queue retain the fragment after the borrowed run descriptors
    /// expire, without copying any media into the header allocation.
    #[cfg(feature = "alloc")]
    pub fn header_vec(&self) -> Result<alloc::vec::Vec<u8>, Error> {
        let mut out = alloc::vec::Vec::new();
        out.try_reserve_exact(self.header_len())
            .map_err(|_| Error::Allocation)?;
        self.header(&mut out);
        debug_assert_eq!(out.len(), self.header_len());
        Ok(out)
    }

    /// Produce one owned fragment with a single exact reservation.
    #[cfg(feature = "alloc")]
    pub fn to_vec(&self) -> Result<alloc::vec::Vec<u8>, Error> {
        let mut out = alloc::vec::Vec::new();
        out.try_reserve_exact(self.total)
            .map_err(|_| Error::Allocation)?;
        self.emit(&mut out);
        debug_assert_eq!(out.len(), self.total);
        Ok(out)
    }

    fn emit(&self, out: &mut impl Output) {
        self.header(out);
        for payload in self.payloads() {
            out.put(payload);
        }
    }

    fn header(&self, out: &mut impl Output) {
        out.atom(b"moof", self.moof);
        out.atom(b"mfhd", 16);
        out.u32(0);
        out.u32(self.sequence);
        let mut offset = self.header_len() as u32;
        for run in self.runs {
            let count = run.samples.len() as u32;
            if count == 0 {
                continue;
            }
            let roll = run.roll(self.mode);
            let entries = SAMPLE_SIZE * count;
            out.atom(b"traf", run.overhead(self.mode) + entries);
            out.atom(b"tfhd", 16);
            out.u32(0x0002_0000); // default-base-is-moof
            out.u32(run.track as u32);
            out.atom(b"tfdt", 20);
            out.u32(1 << 24);
            out.u64(run.base_time);
            out.atom(b"trun", 20 + entries);
            // A single sample uses first_sample_flags before its duration.
            let single = count == 1;
            out.u32(if single { 0x0100_0b05 } else { 0x0100_0f01 });
            out.u32(count);
            out.u32(offset);
            offset = self.second_offset;
            let last = match self.mode {
                AudioMode::Roll { final_duration } if roll => final_duration,
                _ => None,
            };
            for (i, s) in run.samples.iter().enumerate() {
                let flags = if s.sync { 0x0200_0000 } else { 0x0101_0000 };
                let duration = if i + 1 == run.samples.len() {
                    last.unwrap_or(s.duration)
                } else {
                    s.duration
                };
                let size = s.data.len() as u32;
                // Emit a whole entry with a single bounds or capacity check.
                let words = if single {
                    [flags, duration, size, s.cts as u32]
                } else {
                    [duration, size, flags, s.cts as u32]
                };
                out.put(words.map(u32::to_be_bytes).as_flattened());
            }
            if roll {
                out.atom(b"sbgp", ROLL_SIZE);
                out.u32(0);
                out.put(b"roll");
                out.u32(1);
                out.u32(count);
                out.u32(1);
            }
        }
        out.atom(b"mdat", self.mdat);
    }
}
