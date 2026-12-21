//! Initialisation for AVC, HEVC or AV1 and either AAC or Opus. Version-one time
//! fields keep a recording header the same length when the final duration becomes known.
use super::{
    Error, Track,
    write::{Cursor, reserve_slice},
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

/// Sample entry four-character code for HEVC video tracks.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum HevcSampleEntry {
    /// `hvc1`: parameter sets live only in `hvcC` (required by Apple HLS).
    Hvc1,
    /// `hev1`: parameter sets may also repeat inside sample payloads.
    Hev1,
}

/// HEVC configuration supplied by the encoder (`HEVCDecoderConfigurationRecord`).
#[derive(Clone, Copy, Debug)]
pub struct Hevc<'a> {
    /// Width in pixels.
    pub width: u16,
    /// Height in pixels.
    pub height: u16,
    /// Sample entry kind (`hvc1` or `hev1`).
    pub sample_entry: HevcSampleEntry,
    /// Raw `HEVCDecoderConfigurationRecord` (`hvcC` box body).
    pub hvcc: &'a [u8],
}

/// AV1 configuration supplied by the encoder (`AV1CodecConfigurationRecord`).
#[derive(Clone, Copy, Debug)]
pub struct Av1<'a> {
    /// Width in pixels.
    pub width: u16,
    /// Height in pixels.
    pub height: u16,
    /// Raw `AV1CodecConfigurationRecord` (`av1C` box body).
    pub av1c: &'a [u8],
}

/// Video codec configuration for [`Init::with_tracks`].
#[derive(Clone, Copy, Debug)]
pub enum VideoConfig<'a> {
    /// H.264 / AVC (`avc1` + `avcC`).
    Avc(Avc<'a>),
    /// HEVC / H.265 (`hvc1`/`hev1` + `hvcC`).
    Hevc(Hevc<'a>),
    /// AV1 (`av01` + `av1C`).
    Av1(Av1<'a>),
}

/// Audio codec configuration for [`Init::with_tracks`].
#[derive(Clone, Copy, Debug)]
pub enum AudioConfig {
    /// MPEG-4 Audio / AAC (`mp4a` + `esds`).
    Aac(Aac),
    /// 48 kHz mono or stereo Opus (`Opus` + `dOps`).
    Opus {
        /// Output channel count (`1` or `2`).
        channels: u8,
    },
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
        if !(1..=2).contains(&channels) {
            return Err(Error::Config);
        }
        let index = match rate {
            64000 => 2,
            48000 => 3,
            44100 => 4,
            32000 => 5,
            24000 => 6,
            22050 => 7,
            16000 => 8,
            12000 => 9,
            11025 => 10,
            8000 => 11,
            7350 => 12,
            _ => return Err(Error::Config),
        };
        Ok(Self {
            rate,
            channels,
            object_type: 2,
            index,
        })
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
    #[inline]
    pub fn sample_rate(self) -> u32 {
        self.rate
    }

    #[inline]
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
    Avc(Avc<'a>),
    Hevc(Hevc<'a>),
    Av1(Av1<'a>),
    Audio(Aac),
    Opus(u8),
}

#[derive(Debug)]
struct Stream<'a> {
    codec: Codec<'a>,
    edit: Option<Edit>,
    duration: u64,
}

const fn copy_at<const N: usize>(buf: &mut [u8; N], at: usize, src: &[u8]) {
    let mut i = 0;
    while i < src.len() {
        buf[at + i] = src[i];
        i += 1;
    }
}

#[inline]
const fn put_u16<const N: usize>(buf: &mut [u8; N], at: usize, v: u16) {
    copy_at(buf, at, &v.to_be_bytes());
}

#[inline]
const fn put_u32<const N: usize>(buf: &mut [u8; N], at: usize, v: u32) {
    copy_at(buf, at, &v.to_be_bytes());
}

#[inline]
const fn put_u64<const N: usize>(buf: &mut [u8; N], at: usize, v: u64) {
    copy_at(buf, at, &v.to_be_bytes());
}

#[inline]
const fn put_atom<const N: usize>(buf: &mut [u8; N], at: usize, kind: &[u8; 4], size: u32) {
    put_u32(buf, at, size);
    copy_at(buf, at + 4, kind);
}

const IDENTITY: [u8; 36] = {
    let mut b = [0u8; 36];
    put_u32(&mut b, 0, 1 << 16);
    put_u32(&mut b, 16, 1 << 16);
    put_u32(&mut b, 32, 1 << 30);
    b
};

const FTYP_MOOV_MVHD: [u8; 156] = {
    let mut b = [0u8; 156];
    put_atom(&mut b, 0, b"ftyp", 28);
    copy_at(&mut b, 8, b"iso5");
    put_u32(&mut b, 12, 1);
    copy_at(&mut b, 16, b"iso5iso6mp41");
    put_atom(&mut b, 28, b"moov", 0);
    put_atom(&mut b, 36, b"mvhd", 120);
    put_u32(&mut b, 44, 1 << 24);
    put_u32(&mut b, 76, 1 << 16);
    put_u16(&mut b, 80, 1 << 8);
    copy_at(&mut b, 92, &IDENTITY);
    b
};

// trak(8) + tkhd(104) + mdia(8) + mdhd(44) + hdlr(45) + minf(8) + dinf(36) + stbl(8) + stsd(16)
const TRAK_PREFIX_VIDEO: [u8; 277] = {
    let mut b = [0u8; 277];
    put_atom(&mut b, 0, b"trak", 0);
    put_atom(&mut b, 8, b"tkhd", 104);
    put_u32(&mut b, 16, (1 << 24) | 7);
    put_u32(&mut b, 36, Track::Video as u32);
    copy_at(&mut b, 68, &IDENTITY);
    put_atom(&mut b, 112, b"mdia", 0);
    put_atom(&mut b, 120, b"mdhd", 44);
    put_u32(&mut b, 128, 1 << 24);
    put_u32(&mut b, 148, 90_000);
    put_u32(&mut b, 160, 0x55c4_0000); // und
    put_atom(&mut b, 164, b"hdlr", 45);
    copy_at(&mut b, 180, b"vide");
    copy_at(&mut b, 196, b"VideoHandler\0");
    put_atom(&mut b, 209, b"minf", 0);
    put_atom(&mut b, 217, b"dinf", 36);
    put_atom(&mut b, 225, b"dref", 28);
    put_u32(&mut b, 237, 1);
    put_atom(&mut b, 241, b"url ", 12);
    put_u32(&mut b, 249, 1); // self-contained
    put_atom(&mut b, 253, b"stbl", 0);
    put_atom(&mut b, 261, b"stsd", 0);
    put_u32(&mut b, 273, 1);
    b
};

const TRAK_PREFIX_AUDIO: [u8; 277] = {
    let mut b = [0u8; 277];
    put_atom(&mut b, 0, b"trak", 0);
    put_atom(&mut b, 8, b"tkhd", 104);
    put_u32(&mut b, 16, (1 << 24) | 7);
    put_u32(&mut b, 36, Track::Audio as u32);
    put_u32(&mut b, 60, 1); // layer and alternate group
    put_u32(&mut b, 64, 0x0100_0000); // volume and reserved
    copy_at(&mut b, 68, &IDENTITY);
    put_atom(&mut b, 112, b"mdia", 0);
    put_atom(&mut b, 120, b"mdhd", 44);
    put_u32(&mut b, 128, 1 << 24);
    put_u32(&mut b, 160, 0x55c4_0000); // und
    put_atom(&mut b, 164, b"hdlr", 45);
    copy_at(&mut b, 180, b"soun");
    copy_at(&mut b, 196, b"SoundHandler\0");
    put_atom(&mut b, 209, b"minf", 0);
    put_atom(&mut b, 217, b"dinf", 36);
    put_atom(&mut b, 225, b"dref", 28);
    put_u32(&mut b, 237, 1);
    put_atom(&mut b, 241, b"url ", 12);
    put_u32(&mut b, 249, 1); // self-contained
    put_atom(&mut b, 253, b"stbl", 0);
    put_atom(&mut b, 261, b"stsd", 0);
    put_u32(&mut b, 273, 1);
    b
};

// stts(16) + stsc(16) + stsz(20) + stco(16) + vmhd(20)
const VIDEO_TAIL: [u8; 88] = {
    let mut b = [0u8; 88];
    put_atom(&mut b, 0, b"stts", 16);
    put_atom(&mut b, 16, b"stsc", 16);
    put_atom(&mut b, 32, b"stsz", 20);
    put_atom(&mut b, 52, b"stco", 16);
    put_atom(&mut b, 68, b"vmhd", 20);
    put_u32(&mut b, 76, 1);
    b
};

// stts(16) + stsc(16) + stsz(20) + stco(16) + smhd(16)
const AUDIO_TAIL: [u8; 84] = {
    let mut b = [0u8; 84];
    put_atom(&mut b, 0, b"stts", 16);
    put_atom(&mut b, 16, b"stsc", 16);
    put_atom(&mut b, 32, b"stsz", 20);
    put_atom(&mut b, 52, b"stco", 16);
    put_atom(&mut b, 68, b"smhd", 16);
    b
};

// stts(16) + stsc(16) + stsz(20) + stco(16) + sgpd(26) + smhd(16)
const AUDIO_ROLL_TAIL: [u8; 110] = {
    let mut b = [0u8; 110];
    put_atom(&mut b, 0, b"stts", 16);
    put_atom(&mut b, 16, b"stsc", 16);
    put_atom(&mut b, 32, b"stsz", 20);
    put_atom(&mut b, 52, b"stco", 16);
    put_atom(&mut b, 68, b"sgpd", 26);
    put_u32(&mut b, 76, 1 << 24);
    copy_at(&mut b, 80, b"roll");
    put_u32(&mut b, 84, 2);
    put_u32(&mut b, 88, 1);
    put_u16(&mut b, 92, u16::MAX); // roll distance -1
    put_atom(&mut b, 94, b"smhd", 16);
    b
};

// VisualSampleEntry(86) shared by avc1, hvc1, hev1 and av01
const VISUAL_ENTRY_PREFIX: [u8; 86] = {
    let mut b = [0u8; 86];
    put_atom(&mut b, 0, b"avc1", 0);
    put_u64(&mut b, 8, 1); // data reference
    put_u32(&mut b, 36, 72 << 16);
    put_u32(&mut b, 40, 72 << 16);
    put_u16(&mut b, 48, 1);
    put_u16(&mut b, 82, 24);
    put_u16(&mut b, 84, u16::MAX);
    b
};

// avc1(86) + avcC prefix(16)
const AVC1_PREFIX: [u8; 102] = {
    let mut b = [0u8; 102];
    copy_at(&mut b, 0, &VISUAL_ENTRY_PREFIX);
    put_atom(&mut b, 86, b"avcC", 0);
    b[94] = 1;
    b[98] = 0xff;
    b[99] = 0xe1;
    b
};

const MP4A_ESDS: [u8; 75] = {
    let mut b = [0u8; 75];
    put_atom(&mut b, 0, b"mp4a", 75);
    put_u64(&mut b, 8, 1);
    put_u16(&mut b, 26, 16);
    put_atom(&mut b, 36, b"esds", 39);
    copy_at(&mut b, 48, &[3, 25]); // ES descriptor
    put_u16(&mut b, 50, Track::Audio as u16);
    copy_at(&mut b, 52, &[0, 4, 17, 0x40, 0x15]); // MPEG-4 audio
    copy_at(&mut b, 68, &[5, 2]);
    copy_at(&mut b, 72, &[6, 1, 2]); // predefined SL configuration
    b
};

const OPUS_DOPS: [u8; 55] = {
    let mut b = [0u8; 55];
    put_atom(&mut b, 0, b"Opus", 55);
    put_u64(&mut b, 8, 1); // data reference
    put_u16(&mut b, 26, 16);
    put_u32(&mut b, 32, 48_000 << 16);
    put_atom(&mut b, 36, b"dOps", 19);
    put_u32(&mut b, 48, 48_000);
    b
};

const TREX_TEMPLATE: [u8; 32] = {
    let mut b = [0u8; 32];
    put_atom(&mut b, 0, b"trex", 32);
    put_u32(&mut b, 16, 1);
    b
};

const ELST_ONE: [u8; 44] = {
    let mut b = [0u8; 44];
    put_atom(&mut b, 0, b"edts", 44);
    put_atom(&mut b, 8, b"elst", 36);
    put_u32(&mut b, 16, 1 << 24);
    put_u32(&mut b, 20, 1);
    put_u32(&mut b, 40, 1 << 16);
    b
};

const ELST_TWO: [u8; 64] = {
    let mut b = [0u8; 64];
    put_atom(&mut b, 0, b"edts", 64);
    put_atom(&mut b, 8, b"elst", 56);
    put_u32(&mut b, 16, 1 << 24);
    put_u32(&mut b, 20, 2);
    put_u64(&mut b, 32, u64::MAX); // -1 marks an empty edit.
    put_u32(&mut b, 40, 1 << 16);
    put_u32(&mut b, 60, 1 << 16);
    b
};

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

    #[inline]
    fn id(&self) -> Track {
        match self.codec {
            Codec::Avc(_) | Codec::Hevc(_) | Codec::Av1(_) => Track::Video,
            Codec::Audio(_) | Codec::Opus(_) => Track::Audio,
        }
    }

    #[inline]
    fn roll(&self) -> bool {
        self.id() == Track::Audio && self.edit.is_some()
    }

    #[inline]
    fn entry_len(&self) -> u32 {
        match self.codec {
            Codec::Avc(v) => 86 + 19 + v.sps.len() as u32 + v.pps.len() as u32,
            Codec::Hevc(h) => 86 + 8 + h.hvcc.len() as u32,
            Codec::Av1(a) => 86 + 8 + a.av1c.len() as u32,
            Codec::Audio(_) => 36 + 39,
            Codec::Opus(_) => 36 + 19,
        }
    }

    #[inline]
    fn edts_len(&self) -> u32 {
        match self.edit {
            None => 0,
            Some(Edit { delay: 0, .. }) => 44,
            Some(_) => 64,
        }
    }

    #[inline]
    fn trak_len(&self) -> u32 {
        let stbl = 8 + 16 + self.entry_len() + 68 + if self.roll() { 26 } else { 0 };
        let minf = 8 + 36 + stbl + if self.id() == Track::Video { 20 } else { 16 };
        let mdia = 8 + 44 + 45 + minf;
        8 + 104 + mdia + self.edts_len()
    }

    fn write(&self, out: &mut Cursor<'_>) {
        let video = self.id() == Track::Video;
        let roll = self.roll();
        let entry_len = self.entry_len();
        let stbl_len = 8 + 16 + entry_len + 68 + if roll { 26 } else { 0 };
        let minf_len = 8 + 36 + stbl_len + if video { 20 } else { 16 };
        let mdia_len = 8 + 44 + 45 + minf_len;
        let trak_len = 8 + 104 + mdia_len + self.edts_len();

        let prefix = out.take_array::<277>();
        *prefix = if video {
            TRAK_PREFIX_VIDEO
        } else {
            TRAK_PREFIX_AUDIO
        };
        put_u32(prefix, 0, trak_len);
        put_u64(prefix, 44, self.duration);
        put_u32(prefix, 112, mdia_len);
        put_u32(prefix, 209, minf_len);
        put_u32(prefix, 253, stbl_len);
        put_u32(prefix, 261, 16 + entry_len);

        match self.codec {
            Codec::Avc(v) => {
                put_u32(prefix, 104, u32::from(v.width) << 16);
                put_u32(prefix, 108, u32::from(v.height) << 16);

                let avc = out.take_array::<102>();
                *avc = AVC1_PREFIX;
                put_u32(avc, 0, entry_len);
                put_u16(avc, 32, v.width);
                put_u16(avc, 34, v.height);
                put_u32(avc, 86, entry_len - 86);
                avc[95] = v.sps[1];
                avc[96] = v.sps[2];
                avc[97] = v.sps[3];
                put_u16(avc, 100, v.sps.len() as u16);
                out.put(v.sps);

                let pps_head = out.take_array::<3>();
                pps_head[0] = 1;
                put_u16(pps_head, 1, v.pps.len() as u16);
                out.put(v.pps);

                out.put_array(&VIDEO_TAIL);
            }
            Codec::Hevc(h) => {
                put_u32(prefix, 104, u32::from(h.width) << 16);
                put_u32(prefix, 108, u32::from(h.height) << 16);

                let entry = out.take_array::<86>();
                *entry = VISUAL_ENTRY_PREFIX;
                let fourcc = match h.sample_entry {
                    HevcSampleEntry::Hvc1 => b"hvc1",
                    HevcSampleEntry::Hev1 => b"hev1",
                };
                put_atom(entry, 0, fourcc, entry_len);
                put_u16(entry, 32, h.width);
                put_u16(entry, 34, h.height);

                let hvcc = out.take_array::<8>();
                put_atom(hvcc, 0, b"hvcC", 8 + h.hvcc.len() as u32);
                out.put(h.hvcc);

                out.put_array(&VIDEO_TAIL);
            }
            Codec::Av1(a) => {
                put_u32(prefix, 104, u32::from(a.width) << 16);
                put_u32(prefix, 108, u32::from(a.height) << 16);

                let entry = out.take_array::<86>();
                *entry = VISUAL_ENTRY_PREFIX;
                put_atom(entry, 0, b"av01", entry_len);
                put_u16(entry, 32, a.width);
                put_u16(entry, 34, a.height);

                let av1c = out.take_array::<8>();
                put_atom(av1c, 0, b"av1C", 8 + a.av1c.len() as u32);
                out.put(a.av1c);

                out.put_array(&VIDEO_TAIL);
            }
            Codec::Opus(channels) => {
                put_u32(prefix, 148, 48_000);
                let b = out.take_array::<55>();
                *b = OPUS_DOPS;
                put_u16(b, 24, u16::from(channels));
                b[45] = channels;
                out.put_array(&AUDIO_TAIL);
            }
            Codec::Audio(a) => {
                put_u32(prefix, 148, a.rate);
                let b = out.take_array::<75>();
                *b = MP4A_ESDS;
                put_u16(b, 24, u16::from(a.channels));
                put_u32(b, 32, a.rate.min(u32::from(u16::MAX)) << 16);
                put_u16(b, 70, a.config());
                if roll {
                    out.put_array(&AUDIO_ROLL_TAIL);
                } else {
                    out.put_array(&AUDIO_TAIL);
                }
            }
        }

        if let Some(edit) = self.edit {
            if edit.delay == 0 {
                let b = out.take_array::<44>();
                *b = ELST_ONE;
                put_u64(b, 24, edit.duration);
                put_u64(b, 32, edit.media_time);
            } else {
                let b = out.take_array::<64>();
                *b = ELST_TWO;
                put_u64(b, 24, edit.delay);
                put_u64(b, 44, edit.duration);
                put_u64(b, 52, edit.media_time);
            }
        }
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
        Self::with_tracks(
            video.map(VideoConfig::Avc),
            audio.map(AudioConfig::Aac),
            presentation,
        )
    }

    /// A 48 kHz mono or stereo Opus track, optionally alongside AVC.
    /// For already timed live packets with zero pre-skip, zero gain and
    /// channel mapping family zero. AAC edit lists are refused.
    pub fn with_opus(
        video: Option<Avc<'a>>,
        channels: u8,
        presentation: Presentation,
    ) -> Result<Self, Error> {
        Self::with_tracks(
            video.map(VideoConfig::Avc),
            Some(AudioConfig::Opus { channels }),
            presentation,
        )
    }

    /// Build an initialisation segment for AVC, HEVC or AV1 video paired with AAC or Opus.
    pub fn with_tracks(
        video: Option<VideoConfig<'a>>,
        audio: Option<AudioConfig>,
        presentation: Presentation,
    ) -> Result<Self, Error> {
        if video.is_none() && audio.is_none() {
            return Err(Error::Empty);
        }
        let video_codec = match video {
            None => None,
            Some(VideoConfig::Avc(v)) => {
                if v.width == 0
                    || v.height == 0
                    || v.sps.len() < 4
                    || v.sps.len() > u16::MAX as usize
                    || v.pps.is_empty()
                    || v.pps.len() > u16::MAX as usize
                    || v.sps[0] & 0x9f != 7
                    || v.pps[0] & 0x9f != 8
                {
                    return Err(Error::Config);
                }
                Some(Codec::Avc(v))
            }
            Some(VideoConfig::Hevc(h)) => {
                if h.width == 0 || h.height == 0 || !valid_hvcc(h.hvcc) {
                    return Err(Error::Config);
                }
                Some(Codec::Hevc(h))
            }
            Some(VideoConfig::Av1(a)) => {
                if a.width == 0
                    || a.height == 0
                    || a.av1c.len() < 5
                    || a.av1c.len() > u16::MAX as usize
                    || a.av1c[0] != 0x81
                {
                    return Err(Error::Config);
                }
                Some(Codec::Av1(a))
            }
        };
        let audio_codec = match audio {
            None => None,
            Some(AudioConfig::Aac(a)) => Some(Codec::Audio(a)),
            Some(AudioConfig::Opus { channels }) => {
                if !(1..=2).contains(&channels) {
                    return Err(Error::Config);
                }
                Some(Codec::Opus(channels))
            }
        };
        let (ve, ae) = match presentation {
            Presentation::Edited {
                audio: ae,
                video: ve,
            } => {
                if !matches!(
                    audio_codec,
                    Some(Codec::Audio(Aac {
                        rate: 48000,
                        channels: 1,
                        object_type: 2,
                        ..
                    }))
                ) {
                    return Err(Error::Config);
                }
                if ve.is_some() != video_codec.is_some() {
                    return Err(Error::Timing);
                }
                if ve.is_some() && !matches!(video_codec, Some(Codec::Avc(_))) {
                    return Err(Error::Config);
                }
                (ve, Some(ae))
            }
            _ => (None, None),
        };
        let tracks = [
            video_codec.map(|c| Stream::new(c, ve)).transpose()?,
            audio_codec.map(|c| Stream::new(c, ae)).transpose()?,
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

    #[inline]
    fn mvex_len(&self) -> u32 {
        8 + 32 * self.tracks.iter().flatten().count() as u32
            + if self.duration.is_some() { 20 } else { 0 }
    }

    #[inline]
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
    #[inline]
    pub fn encoded_len(&self) -> usize {
        (28 + self.moov_len()) as usize
    }

    /// Emit into caller storage without allocation.
    pub fn write_into<'b>(&self, dst: &'b mut [u8]) -> Result<&'b [u8], Error> {
        let out = reserve_slice(dst, self.encoded_len())?;
        self.emit_exact(out);
        Ok(out)
    }

    /// Produce an owned initialisation segment with a single exact reservation.
    pub fn to_vec(&self) -> Result<Vec<u8>, Error> {
        let len = self.encoded_len();
        let mut out = Vec::new();
        out.try_reserve_exact(len).map_err(|_| Error::Allocation)?;
        out.resize(len, 0);
        self.emit_exact(&mut out);
        Ok(out)
    }

    fn emit_exact(&self, dst: &mut [u8]) {
        let mut out = Cursor::new(dst);
        let moov_len = self.moov_len();
        let head = out.take_array::<156>();
        *head = FTYP_MOOV_MVHD;
        put_u32(head, 28, moov_len);
        put_u32(head, 64, if self.edited { EDIT_TIMESCALE } else { 1000 });
        put_u64(head, 68, self.duration.unwrap_or(0));
        put_u32(head, 152, if self.tracks[1].is_some() { 3 } else { 2 });

        // Retain the established box order for both recording formats.
        if !self.edited {
            self.mvex(&mut out);
        }
        for stream in self.tracks.iter().flatten() {
            stream.write(&mut out);
        }
        if self.edited {
            self.mvex(&mut out);
        }
        out.finish();
    }

    fn mvex(&self, out: &mut Cursor<'_>) {
        let head = out.take_array::<8>();
        put_atom(head, 0, b"mvex", self.mvex_len());
        if let Some(duration) = self.duration {
            let mehd = out.take_array::<20>();
            put_atom(mehd, 0, b"mehd", 20);
            put_u32(mehd, 8, 1 << 24);
            put_u64(mehd, 12, duration);
        }
        for s in self.tracks.iter().flatten() {
            let trex = out.take_array::<32>();
            *trex = TREX_TEMPLATE;
            put_u32(trex, 12, s.id() as u32);
        }
    }
}

fn valid_hvcc(hvcc: &[u8]) -> bool {
    if hvcc.len() < 23 || hvcc.len() > u16::MAX as usize || hvcc[0] != 1 {
        return false;
    }
    let num_arrays = usize::from(hvcc[22]);
    if num_arrays > 32 {
        return false;
    }
    let mut pos = 23usize;
    for _ in 0..num_arrays {
        let Some(hdr) = hvcc.get(pos..pos + 3) else {
            return false;
        };
        pos += 3;
        let count = usize::from(u16::from_be_bytes([hdr[1], hdr[2]]));
        if count > 32 {
            return false;
        }
        for _ in 0..count {
            let Some(lb) = hvcc.get(pos..pos + 2) else {
                return false;
            };
            let len = usize::from(u16::from_be_bytes([lb[0], lb[1]]));
            pos += 2;
            if len == 0 || pos + len > hvcc.len() {
                return false;
            }
            pos += len;
        }
    }
    true
}
