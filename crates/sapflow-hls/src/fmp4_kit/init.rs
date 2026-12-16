//! Initialisation for AVC and either AAC or Opus. Version-one time fields keep
//! a recording header the same length when the final duration becomes known.
use super::{
    Error, Track,
    write::{Buffer, Output},
};

/// Movie ticks per second for edited output, exact at 48 kHz and 90 kHz.
pub const EDIT_TIMESCALE: u32 = 720_000;

/// AVC configuration supplied by the encoder. No start codes or length prefixes.
#[derive(Clone, Copy, Debug)]
pub struct Avc<'a> {
    /// Width in pixels.
    pub width: u16,
    /// Height in pixels.
    pub height: u16,
    /// One sequence parameter set including the NAL header.
    pub sps: &'a [u8],
    /// One picture parameter set including the NAL header.
    pub pps: &'a [u8],
}

const RATES: [u32; 13] = [
    96000, 88200, 64000, 48000, 44100, 32000, 24000, 22050, 16000, 12000, 11025, 8000, 7350,
];

/// AAC signalling for an indexed sampling frequency.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct Aac {
    rate: u32,
    channels: u8,
    object_type: u8,
    index: u8,
}

impl Aac {
    /// AAC-LC at 7350 to 64000 Hz, mono or stereo.
    pub fn new(rate: u32, channels: u8) -> Result<Self, Error> {
        if rate > 64000 || !(1..=2).contains(&channels) {
            return Err(Error::Config);
        }
        let index = RATES.iter().position(|&r| r == rate).ok_or(Error::Config)?;
        Self::from_indexed(2, index as u8, channels)
    }

    /// Pass through the fields of a two-byte AudioSpecificConfig.
    /// Checks field widths and rejects escape codes. The caller is responsible
    /// for codec support and any in-band channel signalling (configuration 0).
    /// Above 65535 Hz the legacy 16.16 sample entry saturates. The track clock
    /// and decoder configuration retain the exact rate.
    pub fn from_indexed(object_type: u8, index: u8, channels: u8) -> Result<Self, Error> {
        if !(1..=30).contains(&object_type) || channels > 15 {
            return Err(Error::Config);
        }
        let rate = *RATES.get(usize::from(index)).ok_or(Error::Config)?;
        Ok(Self {
            rate,
            channels,
            object_type,
            index,
        })
    }

    /// Exact media clock for this sampling frequency index.
    pub fn sample_rate(self) -> u32 {
        self.rate
    }

    fn config(self) -> u16 {
        (u16::from(self.object_type) << 11)
            | (u16::from(self.index) << 7)
            | (u16::from(self.channels) << 3)
    }
}

/// One playable interval after an optional initial gap.
/// The host supplies measured encoder delay and the verified end of the recording.
#[derive(Clone, Copy, Debug)]
pub struct Edit {
    /// Initial gap in movie ticks.
    pub delay: u64,
    /// First presented media time in this track's own clock.
    pub media_time: u64,
    /// Presented length in movie ticks, excluding the gap.
    pub duration: u64,
}

/// How movie and track durations are signalled.
#[derive(Clone, Copy, Debug)]
pub enum Presentation {
    /// Live AVC, optionally with AAC. No movie extends header.
    Live,
    /// A file with a fixed-width duration, also used for audio-only HLS at zero.
    Recording {
        /// Total length in milliseconds.
        duration_ms: u64,
    },
    /// 48 kHz mono with roll signalling and optional AVC at 90 kHz.
    Edited {
        /// The AAC interval, including any measured priming offset.
        audio: Edit,
        /// The video interval if the video track is present.
        video: Option<Edit>,
    },
}

#[derive(Debug, Clone, Copy)]
enum Codec<'a> {
    Video(Avc<'a>),
    Audio(Aac),
    Opus(u8),
}

#[derive(Debug)]
struct Stream<'a> {
    codec: Codec<'a>,
    edit: Option<Edit>,
    duration: u64,
}

impl<'a> Stream<'a> {
    fn new(codec: Codec<'a>, edit: Option<Edit>) -> Result<Self, Error> {
        let duration = if let Some(e) = edit {
            if e.media_time > i64::MAX as u64 {
                return Err(Error::Overflow);
            }
            e.delay.checked_add(e.duration).ok_or(Error::Overflow)?
        } else {
            0
        };
        Ok(Self {
            codec,
            edit,
            duration,
        })
    }

    fn id(&self) -> Track {
        match self.codec {
            Codec::Video(_) => Track::Video,
            Codec::Audio(_) | Codec::Opus(_) => Track::Audio,
        }
    }

    fn roll(&self) -> bool {
        self.id() == Track::Audio && self.edit.is_some()
    }

    fn entry_len(&self) -> u32 {
        match self.codec {
            Codec::Video(v) => 86 + 19 + v.sps.len() as u32 + v.pps.len() as u32,
            Codec::Audio(_) => 36 + 39,
            Codec::Opus(_) => 36 + 19,
        }
    }

    fn stbl_len(&self) -> u32 {
        8 + 16 + self.entry_len() + 16 + 16 + 20 + 16 + if self.roll() { 26 } else { 0 }
    }

    fn minf_len(&self) -> u32 {
        8 + 36 + self.stbl_len() + if self.id() == Track::Video { 20 } else { 16 }
    }

    fn mdia_len(&self) -> u32 {
        8 + 44 + 45 + self.minf_len()
    }

    fn edts_len(&self) -> u32 {
        match self.edit {
            None => 0,
            Some(Edit { delay: 0, .. }) => 44,
            Some(_) => 64,
        }
    }

    fn trak_len(&self) -> u32 {
        8 + 104 + self.mdia_len() + self.edts_len()
    }

    fn write(&self, out: &mut impl Output) {
        let (width, height, timescale) = match self.codec {
            Codec::Video(v) => (v.width, v.height, 90_000),
            Codec::Audio(a) => (0, 0, a.rate),
            Codec::Opus(_) => (0, 0, 48_000),
        };
        let video = self.id() == Track::Video;
        out.atom(b"trak", self.trak_len());
        time_header(out, b"tkhd", 104, 7);
        out.u32(self.id() as u32);
        out.u32(0);
        out.u64(self.duration);
        out.u64(0);
        out.u32(if video { 0 } else { 1 }); // layer and alternate group
        out.u32(if video { 0 } else { 0x0100_0000 }); // volume and reserved
        identity(out);
        out.u32(u32::from(width) << 16);
        out.u32(u32::from(height) << 16);

        out.atom(b"mdia", self.mdia_len());
        time_header(out, b"mdhd", 44, 0);
        out.u32(timescale);
        out.u64(0); // The fragments supply the complete media duration.
        out.u32(0x55c4_0000); // und
        out.atom(b"hdlr", 45);
        out.u64(0);
        out.put(if video { b"vide" } else { b"soun" });
        out.put(&[0; 12]);
        out.put(if video {
            b"VideoHandler\0"
        } else {
            b"SoundHandler\0"
        });
        out.atom(b"minf", self.minf_len());
        out.atom(b"dinf", 36);
        out.atom(b"dref", 28);
        out.u32(0);
        out.u32(1);
        out.atom(b"url ", 12);
        out.u32(1); // self-contained
        self.sample_table(out);
        if video {
            out.atom(b"vmhd", 20);
            out.u32(1);
            out.u64(0);
        } else {
            out.atom(b"smhd", 16);
            out.u64(0);
        }

        if let Some(edit) = self.edit {
            out.atom(b"edts", self.edts_len());
            out.atom(b"elst", self.edts_len() - 8);
            out.u32(1 << 24);
            out.u32(if edit.delay == 0 { 1 } else { 2 });
            if edit.delay != 0 {
                out.u64(edit.delay);
                out.u64(u64::MAX); // -1 marks an empty edit.
                out.u32(1 << 16);
            }
            out.u64(edit.duration);
            out.u64(edit.media_time);
            out.u32(1 << 16);
        }
    }

    fn sample_table(&self, out: &mut impl Output) {
        out.atom(b"stbl", self.stbl_len());
        out.atom(b"stsd", 16 + self.entry_len());
        out.u32(0);
        out.u32(1);
        match self.codec {
            Codec::Video(v) => {
                out.atom(b"avc1", self.entry_len());
                out.u64(1); // data reference
                out.put(&[0; 16]);
                out.u16(v.width);
                out.u16(v.height);
                out.u32(72 << 16);
                out.u32(72 << 16);
                out.u32(0);
                out.u16(1);
                out.put(&[0; 32]); // no compressor name
                out.u16(24);
                out.u16(u16::MAX);
                out.atom(b"avcC", self.entry_len() - 86);
                out.put(&[1, v.sps[1], v.sps[2], v.sps[3], 0xff, 0xe1]);
                out.u16(v.sps.len() as u16);
                out.put(v.sps);
                out.put(&[1]);
                out.u16(v.pps.len() as u16);
                out.put(v.pps);
            }
            Codec::Opus(channels) => {
                out.atom(b"Opus", self.entry_len());
                out.u64(1); // data reference
                out.u64(0);
                out.u16(u16::from(channels));
                out.u16(16);
                out.u32(0);
                out.u32(48_000 << 16);
                out.atom(b"dOps", 19);
                out.put(&[0, channels]);
                out.u16(0); // no pre-skip
                out.u32(48_000);
                out.u16(0); // unity gain
                out.put(&[0]); // channel mapping family zero
            }
            Codec::Audio(a) => {
                out.atom(b"mp4a", self.entry_len());
                out.u64(1);
                out.u64(0);
                out.u16(u16::from(a.channels));
                out.u16(16);
                out.u32(0);
                out.u32(a.rate.min(u32::from(u16::MAX)) << 16);
                out.atom(b"esds", 39);
                out.u32(0);
                out.put(&[3, 25]); // ES descriptor
                out.u16(Track::Audio as u16);
                out.put(&[0, 4, 17, 0x40, 0x15]); // MPEG-4 audio
                out.put(&[0; 11]); // unspecified buffer and bit rates
                out.put(&[5, 2]);
                out.u16(a.config());
                out.put(&[6, 1, 2]); // predefined SL configuration
            }
        }
        for name in [b"stts", b"stsc", b"stsz", b"stco"] {
            let size = name == b"stsz";
            out.atom(name, if size { 20 } else { 16 });
            out.u64(0);
            if size {
                out.u32(0);
            }
        }
        if self.roll() {
            out.atom(b"sgpd", 26);
            out.u32(1 << 24);
            out.put(b"roll");
            out.u32(2);
            out.u32(1);
            out.u16(u16::MAX); // roll distance -1
        }
    }
}

fn time_header(out: &mut impl Output, kind: &[u8; 4], length: u32, flags: u32) {
    out.atom(kind, length);
    out.u32((1 << 24) | flags);
    out.put(&[0; 16]); // no creation or modification timestamp
}

fn identity(out: &mut impl Output) {
    for n in [1 << 16, 0, 0, 0, 1 << 16, 0, 0, 0, 1 << 30] {
        out.u32(n);
    }
}

/// A checked ftyp and moov pair for a fixed set of tracks.
#[derive(Debug)]
pub struct Init<'a> {
    tracks: [Option<Stream<'a>>; 2],
    duration: Option<u64>,
    edited: bool,
}

impl<'a> Init<'a> {
    /// Validate field widths and topology. The caller owns codec validity and timing policy.
    pub fn new(
        video: Option<Avc<'a>>,
        audio: Option<Aac>,
        presentation: Presentation,
    ) -> Result<Self, Error> {
        Self::with_audio(video, audio.map(Codec::Audio), presentation)
    }

    /// A 48 kHz mono or stereo Opus track, optionally alongside AVC.
    /// For already timed live packets with zero pre-skip, zero gain and
    /// channel mapping family zero. AAC edit lists are refused.
    pub fn with_opus(
        video: Option<Avc<'a>>,
        channels: u8,
        presentation: Presentation,
    ) -> Result<Self, Error> {
        if !(1..=2).contains(&channels) {
            return Err(Error::Config);
        }
        Self::with_audio(video, Some(Codec::Opus(channels)), presentation)
    }

    fn with_audio(
        video: Option<Avc<'a>>,
        audio: Option<Codec<'a>>,
        presentation: Presentation,
    ) -> Result<Self, Error> {
        if video.is_none() && audio.is_none() {
            return Err(Error::Empty);
        }
        if let Some(v) = video
            && (v.width == 0
                || v.height == 0
                || v.sps.len() < 4
                || v.sps.len() > u16::MAX as usize
                || v.pps.is_empty()
                || v.pps.len() > u16::MAX as usize
                || v.sps[0] & 0x9f != 7
                || v.pps[0] & 0x9f != 8)
        {
            return Err(Error::Config);
        }
        let (ve, ae) = match presentation {
            Presentation::Edited {
                audio: ae,
                video: ve,
            } => {
                if !matches!(
                    audio,
                    Some(Codec::Audio(Aac {
                        rate: 48000,
                        channels: 1,
                        object_type: 2,
                        ..
                    }))
                ) {
                    return Err(Error::Config);
                }
                if ve.is_some() != video.is_some() {
                    return Err(Error::Timing);
                }
                (ve, Some(ae))
            }
            _ => (None, None),
        };
        let tracks = [
            video
                .map(|v| Stream::new(Codec::Video(v), ve))
                .transpose()?,
            audio.map(|a| Stream::new(a, ae)).transpose()?,
        ];
        let duration = match presentation {
            Presentation::Live => None,
            Presentation::Recording { duration_ms } => Some(duration_ms),
            Presentation::Edited { .. } => tracks.iter().flatten().map(|s| s.duration).max(),
        };
        Ok(Self {
            tracks,
            duration,
            edited: ae.is_some(),
        })
    }

    fn mvex_len(&self) -> u32 {
        8 + 32 * self.tracks.iter().flatten().count() as u32
            + if self.duration.is_some() { 20 } else { 0 }
    }

    fn moov_len(&self) -> u32 {
        // At most two tracks and two u16-sized parameter sets.
        8 + 120
            + self.mvex_len()
            + self
                .tracks
                .iter()
                .flatten()
                .map(Stream::trak_len)
                .sum::<u32>()
    }

    /// Exact initialisation size in bytes.
    pub fn encoded_len(&self) -> usize {
        (28 + self.moov_len()) as usize
    }

    /// Emit into caller storage without allocation.
    pub fn write_into<'b>(&self, dst: &'b mut [u8]) -> Result<&'b [u8], Error> {
        let mut out = Buffer::new(dst, self.encoded_len())?;
        self.emit(&mut out);
        Ok(out.finish())
    }

    /// Produce an owned initialisation segment with a single exact reservation.
    pub fn to_vec(&self) -> Result<Vec<u8>, Error> {
        let mut out = Vec::new();
        let len = self.encoded_len();
        out.try_reserve_exact(len).map_err(|_| Error::Allocation)?;
        self.emit(&mut out);
        debug_assert_eq!(out.len(), len);
        Ok(out)
    }

    fn emit(&self, out: &mut impl Output) {
        out.atom(b"ftyp", 28);
        out.put(b"iso5");
        out.u32(1);
        out.put(b"iso5iso6mp41");
        out.atom(b"moov", self.moov_len());
        time_header(out, b"mvhd", 120, 0);
        out.u32(if self.edited { EDIT_TIMESCALE } else { 1000 });
        out.u64(self.duration.unwrap_or(0));
        out.u32(1 << 16);
        out.u16(1 << 8);
        out.put(&[0; 10]);
        identity(out);
        out.put(&[0; 24]);
        out.u32(if self.tracks[1].is_some() { 3 } else { 2 });
        // Retain the established box order for both recording formats.
        if !self.edited {
            self.mvex(out);
        }
        for stream in self.tracks.iter().flatten() {
            stream.write(out);
        }
        if self.edited {
            self.mvex(out);
        }
    }

    fn mvex(&self, out: &mut impl Output) {
        out.atom(b"mvex", self.mvex_len());
        if let Some(duration) = self.duration {
            out.atom(b"mehd", 20);
            out.u32(1 << 24);
            out.u64(duration);
        }
        for s in self.tracks.iter().flatten() {
            out.atom(b"trex", 32);
            out.u32(0);
            out.u32(s.id() as u32);
            out.u32(1);
            out.put(&[0; 12]);
        }
    }
}
