//! Bounded, zero-copy ISO BMFF reader for fragmented MP4 streams.
//!
//! All returned byte slices borrow directly from the caller's input without
//! heap allocation. Box nesting depth, container box counts, track counts and
//! sample counts are strictly bounded.

#![cfg_attr(
    not(test),
    deny(
        clippy::unwrap_used,
        clippy::expect_used,
        clippy::panic,
        clippy::indexing_slicing
    )
)]

use super::Error;

/// Maximum nested container depth accepted by the parser.
pub const MAX_BOX_DEPTH: usize = 8;
/// Maximum child boxes scanned within any single container box.
pub const MAX_BOXES_PER_CONTAINER: usize = 128;
/// Maximum initialisation segment size accepted (256 KiB).
pub const MAX_INIT_BYTES: usize = 256 * 1024;
/// Maximum fragment size accepted (64 MiB).
pub const MAX_FRAGMENT_BYTES: usize = 64 * 1024 * 1024;
/// Maximum tracks retained from one `moov` box.
pub const MAX_TRACKS: usize = 16;
/// Maximum track fragments (`traf`) retained from one `moof` box.
pub const MAX_TRAFS: usize = 16;
/// Maximum track runs (`trun`) retained per `traf`.
pub const MAX_TRUNS_PER_TRAF: usize = 8;
/// Maximum samples permitted in a single `trun`.
pub const MAX_SAMPLES_PER_TRUN: usize = 65_536;
/// Maximum parameter sets scanned inside one `avcC` box.
pub const MAX_AVCC_PARAM_SETS: usize = 32;
/// Maximum parameter-set arrays scanned inside one `hvcC` box.
pub const MAX_HVCC_ARRAYS: usize = 32;
/// Maximum NAL units scanned per array inside one `hvcC` box.
pub const MAX_HVCC_NALUS_PER_ARRAY: usize = 32;

const MAX_ESDS_DEPTH: usize = 8;

/// A zero-copy slice cursor that avoids unchecked indexing.
#[derive(Clone, Copy)]
struct Reader<'a> {
    buf: &'a [u8],
}

impl<'a> Reader<'a> {
    #[inline]
    const fn new(buf: &'a [u8]) -> Self {
        Self { buf }
    }

    #[inline]
    const fn remaining(&self) -> usize {
        self.buf.len()
    }

    #[inline]
    const fn is_empty(&self) -> bool {
        self.buf.is_empty()
    }

    #[inline]
    fn take(&mut self, n: usize) -> Result<&'a [u8], Error> {
        let (head, tail) = self.buf.split_at_checked(n).ok_or(Error::Truncated)?;
        self.buf = tail;
        Ok(head)
    }

    #[inline]
    fn take_array<const N: usize>(&mut self) -> Result<[u8; N], Error> {
        let (head, tail) = self.buf.split_first_chunk::<N>().ok_or(Error::Truncated)?;
        self.buf = tail;
        Ok(*head)
    }

    #[inline]
    fn u8(&mut self) -> Result<u8, Error> {
        let [b] = self.take_array::<1>()?;
        Ok(b)
    }

    #[inline]
    fn u16(&mut self) -> Result<u16, Error> {
        Ok(u16::from_be_bytes(self.take_array::<2>()?))
    }

    #[inline]
    fn i16(&mut self) -> Result<i16, Error> {
        Ok(i16::from_be_bytes(self.take_array::<2>()?))
    }

    #[inline]
    fn u24(&mut self) -> Result<u32, Error> {
        let [a, b, c] = self.take_array::<3>()?;
        Ok((u32::from(a) << 16) | (u32::from(b) << 8) | u32::from(c))
    }

    #[inline]
    fn u32(&mut self) -> Result<u32, Error> {
        Ok(u32::from_be_bytes(self.take_array::<4>()?))
    }

    #[inline]
    fn i32(&mut self) -> Result<i32, Error> {
        Ok(i32::from_be_bytes(self.take_array::<4>()?))
    }

    #[inline]
    fn u64(&mut self) -> Result<u64, Error> {
        Ok(u64::from_be_bytes(self.take_array::<8>()?))
    }

    #[inline]
    fn skip(&mut self, n: usize) -> Result<(), Error> {
        let _ = self.take(n)?;
        Ok(())
    }

    #[inline]
    fn full_box(&mut self) -> Result<(u8, u32), Error> {
        let version = self.u8()?;
        let flags = self.u24()?;
        Ok((version, flags))
    }
}

#[derive(Clone, Copy)]
struct RawBox<'a> {
    kind: [u8; 4],
    total_len: usize,
    body: &'a [u8],
    to_eof: bool,
}

fn next_box<'a>(reader: &mut Reader<'a>) -> Result<RawBox<'a>, Error> {
    let start_len = reader.remaining();
    let size32 = reader.u32()?;
    let kind = reader.take_array::<4>()?;
    let to_eof = size32 == 0;
    let (header_len, total_len) = match size32 {
        0 => (8usize, start_len),
        1 => {
            let size64 = reader.u64()?;
            let total = usize::try_from(size64).map_err(|_| Error::LimitExceeded)?;
            if total < 16 {
                return Err(Error::InvalidFormat);
            }
            (16usize, total)
        }
        n => {
            let total = n as usize;
            if total < 8 {
                return Err(Error::InvalidFormat);
            }
            (8usize, total)
        }
    };
    let body_len = total_len - header_len;
    let body = reader.take(body_len)?;
    if kind == *b"uuid" {
        // Extended 16-byte usertype follows header; enforce presence even if skipped.
        if body.len() < 16 {
            return Err(Error::Truncated);
        }
    }
    Ok(RawBox {
        kind,
        total_len,
        body,
        to_eof,
    })
}

/// Parsed `ftyp` file-type box.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct Ftyp<'a> {
    /// Four-character major brand identifier.
    pub major_brand: [u8; 4],
    /// Minor version number for the major brand.
    pub minor_version: u32,
    /// Raw compatible brand four-byte entries.
    pub compatible_brands: &'a [u8],
}

/// Track defaults declared in `mvex`/`trex`.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct TrackDefaults {
    /// Track identifier (`track_ID`).
    pub track_id: u32,
    /// Default sample description index.
    pub default_sample_description_index: u32,
    /// Default sample duration in track timescale ticks.
    pub default_sample_duration: u32,
    /// Default sample size in bytes.
    pub default_sample_size: u32,
    /// Default ISO BMFF sample flags.
    pub default_sample_flags: u32,
}

/// Parsed `avc1`/`avcC` configuration.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct AvcConfig<'a> {
    /// `AVCDecoderConfigurationRecord` configuration version (1).
    pub configuration_version: u8,
    /// H.264 `AVCProfileIndication`.
    pub profile_idc: u8,
    /// H.264 `profile_compatibility` flags.
    pub profile_compatibility: u8,
    /// H.264 `AVCLevelIndication`.
    pub level_idc: u8,
    /// Length-prefix size in bytes (`1..=4`).
    pub nal_length_size: u8,
    /// Visual sample entry width in pixels.
    pub width: u16,
    /// Visual sample entry height in pixels.
    pub height: u16,
    /// First sequence parameter set NAL unit.
    pub sps: &'a [u8],
    /// First picture parameter set NAL unit.
    pub pps: &'a [u8],
    /// Raw `avcC` box payload (`AVCDecoderConfigurationRecord`).
    pub raw: &'a [u8],
}

/// Parsed `hvc1`/`hev1` + `hvcC` configuration.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct HevcConfig<'a> {
    /// Sample entry kind (`*b"hvc1"` or `*b"hev1"`).
    pub sample_entry: [u8; 4],
    /// `HEVCDecoderConfigurationRecord` configuration version (1).
    pub configuration_version: u8,
    /// `general_profile_space` (`0..=3`).
    pub profile_space: u8,
    /// `general_tier_flag`.
    pub tier_flag: bool,
    /// `general_profile_idc` (`0..=31`).
    pub profile_idc: u8,
    /// `general_profile_compatibility_flags`.
    pub profile_compatibility_flags: [u8; 4],
    /// `general_constraint_indicator_flags`.
    pub constraint_indicator_flags: [u8; 6],
    /// `general_level_idc`.
    pub level_idc: u8,
    /// `chromaFormat` (`0..=3`).
    pub chroma_format_idc: u8,
    /// `bitDepthLumaMinus8` (`0..=7`).
    pub bit_depth_luma_minus8: u8,
    /// `bitDepthChromaMinus8` (`0..=7`).
    pub bit_depth_chroma_minus8: u8,
    /// Length-prefix size in bytes (`1..=4`).
    pub nal_length_size: u8,
    /// Visual sample entry width in pixels.
    pub width: u16,
    /// Visual sample entry height in pixels.
    pub height: u16,
    /// First VPS NAL unit in `hvcC`, if present.
    pub vps: &'a [u8],
    /// First SPS NAL unit in `hvcC`.
    pub sps: &'a [u8],
    /// First PPS NAL unit in `hvcC`.
    pub pps: &'a [u8],
    /// Raw `hvcC` box payload (`HEVCDecoderConfigurationRecord`).
    pub raw: &'a [u8],
}

/// Parsed `av01`/`av1C` configuration.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct Av1Config<'a> {
    /// `seq_profile` (`0..=7`).
    pub seq_profile: u8,
    /// `seq_level_idx_0` (`0..=31`).
    pub seq_level_idx_0: u8,
    /// `seq_tier_0`.
    pub seq_tier_0: bool,
    /// `high_bitdepth`.
    pub high_bitdepth: bool,
    /// `twelve_bit`.
    pub twelve_bit: bool,
    /// `monochrome`.
    pub monochrome: bool,
    /// `chroma_subsampling_x`.
    pub chroma_subsampling_x: bool,
    /// `chroma_subsampling_y`.
    pub chroma_subsampling_y: bool,
    /// `chroma_sample_position` (`0..=3`).
    pub chroma_sample_position: u8,
    /// Visual sample entry width in pixels.
    pub width: u16,
    /// Visual sample entry height in pixels.
    pub height: u16,
    /// Raw `configOBUs` slice following the 4-byte `av1C` header.
    pub config_obus: &'a [u8],
    /// Raw `av1C` box payload (`AV1CodecConfigurationRecord`).
    pub raw: &'a [u8],
}

/// Parsed `mp4a`/`esds` AAC configuration.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct AacConfig<'a> {
    /// Channel count from the audio sample entry.
    pub channels: u16,
    /// Integer part of the 16.16 sample-entry clock.
    pub sample_rate_entry: u32,
    /// MPEG-4 `objectTypeIndication` from `esds` DecoderConfigDescriptor.
    pub object_type_indication: u8,
    /// Raw `AudioSpecificConfig` bytes from DecoderSpecificInfo (`0x05`).
    pub audio_specific_config: &'a [u8],
}

/// Parsed `Opus`/`dOps` configuration.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct OpusConfig {
    /// Output channel count.
    pub channels: u8,
    /// Pre-skip in 48 kHz samples.
    pub pre_skip: u16,
    /// Original input sample rate in Hz.
    pub input_sample_rate: u32,
    /// Output gain in Q7.8 dB.
    pub output_gain: i16,
    /// Channel mapping family.
    pub channel_mapping_family: u8,
}

/// Codec configuration extracted from `stsd`.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum TrackCodec<'a> {
    /// H.264 / AVC (`avc1` or `avc3`).
    Avc(AvcConfig<'a>),
    /// HEVC / H.265 (`hvc1` or `hev1`).
    Hevc(HevcConfig<'a>),
    /// AV1 (`av01`).
    Av1(Av1Config<'a>),
    /// MPEG-4 Audio / AAC (`mp4a`).
    Aac(AacConfig<'a>),
    /// Opus audio (`Opus`).
    Opus(OpusConfig),
    /// Unrecognised sample entry four-character code.
    Unknown([u8; 4]),
}

/// Track metadata extracted from one `trak` box.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct ParsedTrack<'a> {
    /// Track identifier (`track_ID`).
    pub track_id: u32,
    /// Track header duration in movie timescale ticks.
    pub duration: u64,
    /// Media header (`mdhd`) timescale in ticks per second.
    pub timescale: u32,
    /// Media header (`mdhd`) duration in track timescale ticks.
    pub media_duration: u64,
    /// Handler type (`vide`, `soun`, etc.) from `hdlr`.
    pub handler: [u8; 4],
    /// Visual width in pixels from `tkhd` (16.16 integer part), or 0 for audio.
    pub width: u16,
    /// Visual height in pixels from `tkhd` (16.16 integer part), or 0 for audio.
    pub height: u16,
    /// Codec configuration from `stsd`.
    pub codec: TrackCodec<'a>,
}

/// Parsed initialisation segment (`ftyp` + `moov`).
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct ParsedInit<'a> {
    /// Parsed `ftyp` box.
    pub ftyp: Ftyp<'a>,
    /// Movie header (`mvhd`) timescale.
    pub timescale: u32,
    /// Movie header (`mvhd`) duration.
    pub duration: u64,
    /// Optional movie extends header (`mehd`) fragment duration.
    pub mehd_duration: Option<u64>,
    tracks: [Option<ParsedTrack<'a>>; MAX_TRACKS],
    track_count: usize,
    defaults: [Option<TrackDefaults>; MAX_TRACKS],
    defaults_count: usize,
}

impl<'a> ParsedInit<'a> {
    /// Number of tracks parsed from `moov`.
    #[inline]
    pub fn track_count(&self) -> usize {
        self.track_count
    }

    /// Iterate over parsed tracks in wire order.
    #[inline]
    pub fn tracks(&self) -> impl Iterator<Item = &ParsedTrack<'a>> + '_ {
        self.tracks.iter().take(self.track_count).flatten()
    }

    /// Look up a track by `track_id`.
    #[inline]
    pub fn track(&self, track_id: u32) -> Option<&ParsedTrack<'a>> {
        self.tracks().find(|t| t.track_id == track_id)
    }

    /// Iterate over `trex` track defaults in wire order.
    #[inline]
    pub fn defaults(&self) -> impl Iterator<Item = &TrackDefaults> + '_ {
        self.defaults.iter().take(self.defaults_count).flatten()
    }

    /// Look up `trex` defaults for `track_id`.
    #[inline]
    pub fn track_defaults(&self, track_id: u32) -> Option<&TrackDefaults> {
        self.defaults().find(|d| d.track_id == track_id)
    }
}

/// Parsed `tfhd` track fragment header.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct ParsedTfhd {
    /// Target track identifier (`track_ID`).
    pub track_id: u32,
    /// Raw 24-bit `tfhd` flags.
    pub flags: u32,
    /// Explicit base data offset (`0x000001`).
    pub base_data_offset: Option<u64>,
    /// Override sample description index (`0x000002`).
    pub default_sample_description_index: Option<u32>,
    /// Default sample duration (`0x000008`).
    pub default_sample_duration: Option<u32>,
    /// Default sample size (`0x000010`).
    pub default_sample_size: Option<u32>,
    /// Default sample flags (`0x000020`).
    pub default_sample_flags: Option<u32>,
    /// `default-base-is-moof` flag (`0x020000`).
    pub default_base_is_moof: bool,
    /// `duration-is-empty` flag (`0x010000`).
    pub duration_is_empty: bool,
}

/// One decoded `trun` sample entry.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct ParsedSample {
    /// Sample duration (`0x000100`), if present per sample.
    pub duration: Option<u32>,
    /// Sample byte size (`0x000200`), if present per sample.
    pub size: Option<u32>,
    /// Sample flags (`0x000400`), if present per sample.
    pub flags: Option<u32>,
    /// Sample composition time offset (`0x000800`), if present per sample.
    pub cts: Option<i64>,
}

/// Parsed `trun` track fragment run borrowing its raw entry table.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct ParsedTrun<'a> {
    /// Box version (`0` uses unsigned CTS; `1` uses signed CTS).
    pub version: u8,
    /// Raw 24-bit `trun` flags.
    pub flags: u32,
    /// Declared `sample_count`.
    pub sample_count: u32,
    /// Signed `data_offset` (`0x000001`), relative to `moof` start when `default-base-is-moof`.
    pub data_offset: Option<i32>,
    /// First-sample flags override (`0x000004`).
    pub first_sample_flags: Option<u32>,
    entries_bytes: &'a [u8],
    stride: usize,
}

impl<'a> ParsedTrun<'a> {
    /// Iterate over sample entries without heap allocation.
    #[inline]
    pub fn samples(&self) -> TrunSamples<'a> {
        TrunSamples {
            version: self.version,
            flags: self.flags,
            remaining: self.sample_count,
            bytes: self.entries_bytes,
            stride: self.stride,
        }
    }
}

/// Zero-copy iterator over `trun` entries.
#[derive(Clone, Copy)]
pub struct TrunSamples<'a> {
    version: u8,
    flags: u32,
    remaining: u32,
    bytes: &'a [u8],
    stride: usize,
}

impl Iterator for TrunSamples<'_> {
    type Item = ParsedSample;

    #[inline]
    fn next(&mut self) -> Option<Self::Item> {
        if self.remaining == 0 {
            return None;
        }
        let (entry, rest) = self.bytes.split_at_checked(self.stride)?;
        self.bytes = rest;
        self.remaining -= 1;
        let mut cur = Reader::new(entry);
        let duration = if self.flags & 0x000100 != 0 {
            cur.u32().ok()
        } else {
            None
        };
        let size = if self.flags & 0x000200 != 0 {
            cur.u32().ok()
        } else {
            None
        };
        let flags = if self.flags & 0x000400 != 0 {
            cur.u32().ok()
        } else {
            None
        };
        let cts = if self.flags & 0x000800 != 0 {
            if self.version == 0 {
                cur.u32().ok().map(i64::from)
            } else {
                cur.i32().ok().map(i64::from)
            }
        } else {
            None
        };
        Some(ParsedSample {
            duration,
            size,
            flags,
            cts,
        })
    }

    #[inline]
    fn size_hint(&self) -> (usize, Option<usize>) {
        let n = self.remaining as usize;
        (n, Some(n))
    }
}

/// Parsed `traf` box inside `moof`.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct ParsedTrackFragment<'a> {
    /// Track fragment header (`tfhd`).
    pub tfhd: ParsedTfhd,
    /// Optional base media decode time (`tfdt`).
    pub base_media_decode_time: Option<u64>,
    truns: [Option<ParsedTrun<'a>>; MAX_TRUNS_PER_TRAF],
    trun_count: usize,
}

impl<'a> ParsedTrackFragment<'a> {
    /// Number of `trun` boxes parsed inside this `traf`.
    #[inline]
    pub fn trun_count(&self) -> usize {
        self.trun_count
    }

    /// Iterate over `trun` boxes in wire order.
    #[inline]
    pub fn truns(&self) -> impl Iterator<Item = &ParsedTrun<'a>> + '_ {
        self.truns.iter().take(self.trun_count).flatten()
    }
}

/// Parsed fragment (`moof` + `mdat`).
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct ParsedFragment<'a> {
    /// Fragment sequence number from `mfhd`.
    pub sequence_number: u32,
    /// Byte length of the `moof` box.
    pub moof_len: usize,
    /// Byte offset of `mdat` payload relative to the start of `moof`.
    pub mdat_offset: usize,
    /// Borrowed `mdat` payload slice.
    pub mdat: &'a [u8],
    tracks: [Option<ParsedTrackFragment<'a>>; MAX_TRAFS],
    track_count: usize,
}

impl<'a> ParsedFragment<'a> {
    /// Number of `traf` boxes parsed from `moof`.
    #[inline]
    pub fn track_count(&self) -> usize {
        self.track_count
    }

    /// Iterate over track fragments in wire order.
    #[inline]
    pub fn tracks(&self) -> impl Iterator<Item = &ParsedTrackFragment<'a>> + '_ {
        self.tracks.iter().take(self.track_count).flatten()
    }

    /// Look up the first `traf` matching `track_id`.
    #[inline]
    pub fn track(&self, track_id: u32) -> Option<&ParsedTrackFragment<'a>> {
        self.tracks().find(|t| t.tfhd.track_id == track_id)
    }

    /// Bounds-check and iterate over `(ParsedSample, &'a [u8])` slices in `mdat` for `trun`.
    ///
    /// Uses `sample.size`, then `traf.tfhd.default_sample_size`, then
    /// `fallback_sample_size` (typically from `trex`). Rejects negative offsets,
    /// offsets before `mdat` payload or runs extending past `mdat`.
    pub fn sample_slices(
        &self,
        traf: &ParsedTrackFragment<'a>,
        trun: &ParsedTrun<'a>,
        fallback_sample_size: Option<u32>,
    ) -> Result<SampleSlices<'a>, Error> {
        let mut cursor = if let Some(offset) = trun.data_offset {
            let abs = usize::try_from(offset).map_err(|_| Error::InvalidFormat)?;
            abs.checked_sub(self.mdat_offset)
                .ok_or(Error::InvalidFormat)?
        } else {
            0
        };
        if cursor > self.mdat.len() {
            return Err(Error::Truncated);
        }
        let start = cursor;
        let default_size = traf.tfhd.default_sample_size.or(fallback_sample_size);
        for sample in trun.samples() {
            let size = sample.size.or(default_size).ok_or(Error::InvalidFormat)? as usize;
            cursor = cursor.checked_add(size).ok_or(Error::Overflow)?;
            if cursor > self.mdat.len() {
                return Err(Error::Truncated);
            }
        }
        Ok(SampleSlices {
            samples: trun.samples(),
            mdat: self.mdat,
            offset: start,
            default_size,
        })
    }
}

/// Bounds-checked iterator yielding each sample metadata entry and its payload slice.
#[derive(Clone, Copy)]
pub struct SampleSlices<'a> {
    samples: TrunSamples<'a>,
    mdat: &'a [u8],
    offset: usize,
    default_size: Option<u32>,
}

impl<'a> Iterator for SampleSlices<'a> {
    type Item = (ParsedSample, &'a [u8]);

    #[inline]
    fn next(&mut self) -> Option<Self::Item> {
        let sample = self.samples.next()?;
        let size = sample.size.or(self.default_size)? as usize;
        let end = self.offset.checked_add(size)?;
        let slice = self.mdat.get(self.offset..end)?;
        self.offset = end;
        Some((sample, slice))
    }

    #[inline]
    fn size_hint(&self) -> (usize, Option<usize>) {
        self.samples.size_hint()
    }
}

/// Parse an initialisation segment (`ftyp` + `moov`), rejecting trailing bytes.
pub fn parse_init(input: &[u8]) -> Result<ParsedInit<'_>, Error> {
    if input.len() > MAX_INIT_BYTES {
        return Err(Error::LimitExceeded);
    }
    let (init, rest) = parse_init_prefix(input)?;
    if !rest.is_empty() {
        return Err(Error::InvalidFormat);
    }
    Ok(init)
}

/// Parse an initialisation segment prefix (`ftyp` + `moov`) and return the remaining bytes.
pub fn parse_init_prefix(input: &[u8]) -> Result<(ParsedInit<'_>, &[u8]), Error> {
    if let Some(window) = input.get(..MAX_INIT_BYTES) {
        // Bound only the inspected prefix window for combined recording files.
        return parse_init_window(window, input);
    }
    parse_init_window(input, input)
}

fn parse_init_window<'a>(
    window: &'a [u8],
    full: &'a [u8],
) -> Result<(ParsedInit<'a>, &'a [u8]), Error> {
    let window_truncated = full.len() > window.len();
    let mut reader = Reader::new(window);
    let mut boxes = 0usize;
    let ftyp_box = loop {
        boxes += 1;
        if boxes > MAX_BOXES_PER_CONTAINER {
            return Err(Error::LimitExceeded);
        }
        let b = next_box(&mut reader)?;
        if window_truncated && b.to_eof {
            return Err(Error::LimitExceeded);
        }
        if matches!(&b.kind, b"free" | b"skip") {
            continue;
        }
        if &b.kind != b"ftyp" {
            return Err(Error::InvalidFormat);
        }
        break b;
    };
    let ftyp = parse_ftyp(ftyp_box.body)?;

    let moov_box = loop {
        boxes += 1;
        if boxes > MAX_BOXES_PER_CONTAINER {
            return Err(Error::LimitExceeded);
        }
        let b = next_box(&mut reader)?;
        if window_truncated && b.to_eof {
            return Err(Error::LimitExceeded);
        }
        if matches!(&b.kind, b"free" | b"skip") {
            continue;
        }
        if &b.kind != b"moov" {
            return Err(Error::InvalidFormat);
        }
        break b;
    };

    let init = parse_moov(ftyp, moov_box.body, 1)?;
    let consumed = window.len() - reader.remaining();
    let rest = full.get(consumed..).ok_or(Error::Truncated)?;
    Ok((init, rest))
}

/// Parse a fragment (`moof` + `mdat`), rejecting trailing bytes.
pub fn parse_fragment(input: &[u8]) -> Result<ParsedFragment<'_>, Error> {
    if input.len() > MAX_FRAGMENT_BYTES {
        return Err(Error::LimitExceeded);
    }
    let mut reader = Reader::new(input);
    let moof_box = next_box(&mut reader)?;
    if &moof_box.kind != b"moof" {
        return Err(Error::InvalidFormat);
    }
    let mdat_header_offset = moof_box.total_len;
    let mdat_box = next_box(&mut reader)?;
    if &mdat_box.kind != b"mdat" {
        return Err(Error::InvalidFormat);
    }
    if !reader.is_empty() {
        return Err(Error::InvalidFormat);
    }
    let mdat_header_len = mdat_box.total_len - mdat_box.body.len();
    let mdat_offset = mdat_header_offset
        .checked_add(mdat_header_len)
        .ok_or(Error::Overflow)?;
    parse_moof(
        moof_box.body,
        moof_box.total_len,
        mdat_offset,
        mdat_box.body,
    )
}

/// Parse the next fragment (`moof` + `mdat`), skipping bounded `styp`/`sidx`/`free`/`skip`
/// boxes, and return the remaining bytes.
pub fn parse_fragment_prefix(input: &[u8]) -> Result<(ParsedFragment<'_>, &[u8]), Error> {
    let mut reader = Reader::new(input);
    let mut boxes = 0usize;
    let moof_box = loop {
        boxes += 1;
        if boxes > MAX_BOXES_PER_CONTAINER {
            return Err(Error::LimitExceeded);
        }
        let b = next_box(&mut reader)?;
        if matches!(
            &b.kind,
            b"styp" | b"sidx" | b"free" | b"skip" | b"prft" | b"emsg"
        ) {
            continue;
        }
        if &b.kind != b"moof" {
            return Err(Error::InvalidFormat);
        }
        break b;
    };
    let mut skipped_before_moof = input.len() - reader.remaining() - moof_box.total_len;
    let mut trailing_before_mdat = 0usize;
    let mdat_box = loop {
        boxes += 1;
        if boxes > MAX_BOXES_PER_CONTAINER {
            return Err(Error::LimitExceeded);
        }
        let b = next_box(&mut reader)?;
        if matches!(&b.kind, b"free" | b"skip") {
            trailing_before_mdat = trailing_before_mdat
                .checked_add(b.total_len)
                .ok_or(Error::Overflow)?;
            continue;
        }
        if &b.kind != b"mdat" {
            return Err(Error::InvalidFormat);
        }
        break b;
    };
    let consumed = input.len() - reader.remaining();
    if consumed - skipped_before_moof > MAX_FRAGMENT_BYTES {
        return Err(Error::LimitExceeded);
    }
    let _ = &mut skipped_before_moof;
    let mdat_header_len = mdat_box.total_len - mdat_box.body.len();
    let mdat_offset = moof_box
        .total_len
        .checked_add(trailing_before_mdat)
        .and_then(|n| n.checked_add(mdat_header_len))
        .ok_or(Error::Overflow)?;
    let frag = parse_moof(
        moof_box.body,
        moof_box.total_len,
        mdat_offset,
        mdat_box.body,
    )?;
    let rest = input.get(consumed..).ok_or(Error::Truncated)?;
    Ok((frag, rest))
}

fn parse_ftyp(body: &[u8]) -> Result<Ftyp<'_>, Error> {
    let mut r = Reader::new(body);
    let major_brand = r.take_array::<4>()?;
    let minor_version = r.u32()?;
    let compatible_brands = r.take(r.remaining())?;
    if compatible_brands.len() % 4 != 0 {
        return Err(Error::InvalidFormat);
    }
    Ok(Ftyp {
        major_brand,
        minor_version,
        compatible_brands,
    })
}

fn parse_moov<'a>(ftyp: Ftyp<'a>, body: &'a [u8], depth: usize) -> Result<ParsedInit<'a>, Error> {
    if depth >= MAX_BOX_DEPTH {
        return Err(Error::LimitExceeded);
    }
    let mut r = Reader::new(body);
    let mut boxes = 0usize;
    let mut mvhd: Option<(u32, u64)> = None;
    let mut mehd_duration: Option<u64> = None;
    let mut tracks: [Option<ParsedTrack<'a>>; MAX_TRACKS] = [None; MAX_TRACKS];
    let mut track_count = 0usize;
    let mut defaults: [Option<TrackDefaults>; MAX_TRACKS] = [None; MAX_TRACKS];
    let mut defaults_count = 0usize;

    while !r.is_empty() {
        boxes += 1;
        if boxes > MAX_BOXES_PER_CONTAINER {
            return Err(Error::LimitExceeded);
        }
        let child = next_box(&mut r)?;
        match &child.kind {
            b"mvhd" => {
                if mvhd.is_some() {
                    return Err(Error::InvalidFormat);
                }
                mvhd = Some(parse_mvhd(child.body)?);
            }
            b"mvex" => {
                parse_mvex(
                    child.body,
                    depth + 1,
                    &mut mehd_duration,
                    &mut defaults,
                    &mut defaults_count,
                )?;
            }
            b"trak" => {
                let slot = tracks.get_mut(track_count).ok_or(Error::LimitExceeded)?;
                *slot = Some(parse_trak(child.body, depth + 1)?);
                track_count += 1;
            }
            _ => {}
        }
    }

    let (timescale, duration) = mvhd.ok_or(Error::InvalidFormat)?;
    Ok(ParsedInit {
        ftyp,
        timescale,
        duration,
        mehd_duration,
        tracks,
        track_count,
        defaults,
        defaults_count,
    })
}

fn parse_mvhd(body: &[u8]) -> Result<(u32, u64), Error> {
    let mut r = Reader::new(body);
    let (version, _) = r.full_box()?;
    let (timescale, duration) = match version {
        0 => {
            r.skip(8)?; // creation_time + modification_time
            let ts = r.u32()?;
            let dur = u64::from(r.u32()?);
            (ts, dur)
        }
        1 => {
            r.skip(16)?; // creation_time + modification_time
            let ts = r.u32()?;
            let dur = r.u64()?;
            (ts, dur)
        }
        _ => return Err(Error::InvalidFormat),
    };
    r.skip(76)?; // rate(4) + volume(2) + reserved(10) + matrix(36) + pre_defined(24)
    let _next_track_id = r.u32()?;
    Ok((timescale, duration))
}

fn parse_mvex(
    body: &[u8],
    depth: usize,
    mehd_duration: &mut Option<u64>,
    defaults: &mut [Option<TrackDefaults>; MAX_TRACKS],
    defaults_count: &mut usize,
) -> Result<(), Error> {
    if depth >= MAX_BOX_DEPTH {
        return Err(Error::LimitExceeded);
    }
    let mut r = Reader::new(body);
    let mut boxes = 0usize;
    while !r.is_empty() {
        boxes += 1;
        if boxes > MAX_BOXES_PER_CONTAINER {
            return Err(Error::LimitExceeded);
        }
        let child = next_box(&mut r)?;
        match &child.kind {
            b"mehd" => {
                let mut cr = Reader::new(child.body);
                let (version, _) = cr.full_box()?;
                let dur = match version {
                    0 => u64::from(cr.u32()?),
                    1 => cr.u64()?,
                    _ => return Err(Error::InvalidFormat),
                };
                *mehd_duration = Some(dur);
            }
            b"trex" => {
                let slot = defaults
                    .get_mut(*defaults_count)
                    .ok_or(Error::LimitExceeded)?;
                let mut cr = Reader::new(child.body);
                let (_, _) = cr.full_box()?;
                let d = TrackDefaults {
                    track_id: cr.u32()?,
                    default_sample_description_index: cr.u32()?,
                    default_sample_duration: cr.u32()?,
                    default_sample_size: cr.u32()?,
                    default_sample_flags: cr.u32()?,
                };
                *slot = Some(d);
                *defaults_count += 1;
            }
            _ => {}
        }
    }
    Ok(())
}

fn parse_trak<'a>(body: &'a [u8], depth: usize) -> Result<ParsedTrack<'a>, Error> {
    if depth >= MAX_BOX_DEPTH {
        return Err(Error::LimitExceeded);
    }
    let mut r = Reader::new(body);
    let mut boxes = 0usize;
    let mut tkhd: Option<(u32, u64, u16, u16)> = None;
    let mut mdia: Option<MdiaInfo<'a>> = None;

    while !r.is_empty() {
        boxes += 1;
        if boxes > MAX_BOXES_PER_CONTAINER {
            return Err(Error::LimitExceeded);
        }
        let child = next_box(&mut r)?;
        match &child.kind {
            b"tkhd" => tkhd = Some(parse_tkhd(child.body)?),
            b"mdia" => mdia = Some(parse_mdia(child.body, depth + 1)?),
            _ => {}
        }
    }

    let (track_id, duration, width, height) = tkhd.ok_or(Error::InvalidFormat)?;
    let mdia = mdia.ok_or(Error::InvalidFormat)?;
    Ok(ParsedTrack {
        track_id,
        duration,
        timescale: mdia.timescale,
        media_duration: mdia.duration,
        handler: mdia.handler,
        width,
        height,
        codec: mdia.codec,
    })
}

fn parse_tkhd(body: &[u8]) -> Result<(u32, u64, u16, u16), Error> {
    let mut r = Reader::new(body);
    let (version, _) = r.full_box()?;
    let (track_id, duration) = match version {
        0 => {
            r.skip(8)?; // creation + mod
            let id = r.u32()?;
            r.skip(4)?; // reserved
            let dur = u64::from(r.u32()?);
            (id, dur)
        }
        1 => {
            r.skip(16)?; // creation + mod
            let id = r.u32()?;
            r.skip(4)?; // reserved
            let dur = r.u64()?;
            (id, dur)
        }
        _ => return Err(Error::InvalidFormat),
    };
    r.skip(52)?; // reserved(8) + layer(2) + alternate_group(2) + volume(2) + reserved(2) + matrix(36)
    let w = (r.u32()? >> 16) as u16;
    let h = (r.u32()? >> 16) as u16;
    Ok((track_id, duration, w, h))
}

struct MdiaInfo<'a> {
    timescale: u32,
    duration: u64,
    handler: [u8; 4],
    codec: TrackCodec<'a>,
}

fn parse_mdia<'a>(body: &'a [u8], depth: usize) -> Result<MdiaInfo<'a>, Error> {
    if depth >= MAX_BOX_DEPTH {
        return Err(Error::LimitExceeded);
    }
    let mut r = Reader::new(body);
    let mut boxes = 0usize;
    let mut mdhd: Option<(u32, u64)> = None;
    let mut handler: Option<[u8; 4]> = None;
    let mut codec: Option<TrackCodec<'a>> = None;

    while !r.is_empty() {
        boxes += 1;
        if boxes > MAX_BOXES_PER_CONTAINER {
            return Err(Error::LimitExceeded);
        }
        let child = next_box(&mut r)?;
        match &child.kind {
            b"mdhd" => mdhd = Some(parse_mdhd(child.body)?),
            b"hdlr" => {
                let mut hr = Reader::new(child.body);
                let (_, _) = hr.full_box()?;
                hr.skip(4)?; // pre_defined
                handler = Some(hr.take_array::<4>()?);
            }
            b"minf" => codec = Some(parse_minf(child.body, depth + 1)?),
            _ => {}
        }
    }

    let (timescale, duration) = mdhd.ok_or(Error::InvalidFormat)?;
    let handler = handler.ok_or(Error::InvalidFormat)?;
    let codec = codec.ok_or(Error::InvalidFormat)?;
    Ok(MdiaInfo {
        timescale,
        duration,
        handler,
        codec,
    })
}

fn parse_mdhd(body: &[u8]) -> Result<(u32, u64), Error> {
    let mut r = Reader::new(body);
    let (version, _) = r.full_box()?;
    let (ts, dur) = match version {
        0 => {
            r.skip(8)?;
            let ts = r.u32()?;
            let dur = u64::from(r.u32()?);
            (ts, dur)
        }
        1 => {
            r.skip(16)?;
            let ts = r.u32()?;
            let dur = r.u64()?;
            (ts, dur)
        }
        _ => return Err(Error::InvalidFormat),
    };
    r.skip(4)?; // language(2) + pre_defined(2)
    Ok((ts, dur))
}

fn parse_minf<'a>(body: &'a [u8], depth: usize) -> Result<TrackCodec<'a>, Error> {
    if depth >= MAX_BOX_DEPTH {
        return Err(Error::LimitExceeded);
    }
    let mut r = Reader::new(body);
    let mut boxes = 0usize;
    let mut codec: Option<TrackCodec<'a>> = None;
    while !r.is_empty() {
        boxes += 1;
        if boxes > MAX_BOXES_PER_CONTAINER {
            return Err(Error::LimitExceeded);
        }
        let child = next_box(&mut r)?;
        if &child.kind == b"stbl" {
            codec = Some(parse_stbl(child.body, depth + 1)?);
        }
    }
    codec.ok_or(Error::InvalidFormat)
}

fn parse_stbl<'a>(body: &'a [u8], depth: usize) -> Result<TrackCodec<'a>, Error> {
    if depth >= MAX_BOX_DEPTH {
        return Err(Error::LimitExceeded);
    }
    let mut r = Reader::new(body);
    let mut boxes = 0usize;
    let mut codec: Option<TrackCodec<'a>> = None;
    while !r.is_empty() {
        boxes += 1;
        if boxes > MAX_BOXES_PER_CONTAINER {
            return Err(Error::LimitExceeded);
        }
        let child = next_box(&mut r)?;
        if &child.kind == b"stsd" {
            codec = Some(parse_stsd(child.body, depth + 1)?);
        }
    }
    codec.ok_or(Error::InvalidFormat)
}

fn parse_stsd<'a>(body: &'a [u8], depth: usize) -> Result<TrackCodec<'a>, Error> {
    if depth >= MAX_BOX_DEPTH {
        return Err(Error::LimitExceeded);
    }
    let mut r = Reader::new(body);
    let (_, _) = r.full_box()?;
    let count = r.u32()?;
    if count == 0 {
        return Err(Error::InvalidFormat);
    }
    if count > MAX_BOXES_PER_CONTAINER as u32 {
        return Err(Error::LimitExceeded);
    }
    let entry = next_box(&mut r)?;
    match &entry.kind {
        b"avc1" | b"avc3" => parse_avc_entry(entry.body, depth + 1),
        b"hvc1" | b"hev1" => parse_hevc_entry(entry.kind, entry.body, depth + 1),
        b"av01" => parse_av1_entry(entry.body, depth + 1),
        b"mp4a" => parse_mp4a_entry(entry.body, depth + 1),
        b"Opus" => parse_opus_entry(entry.body, depth + 1),
        other => Ok(TrackCodec::Unknown(*other)),
    }
}

fn parse_visual_entry<'a>(
    body: &'a [u8],
    depth: usize,
    config_kind: &[u8; 4],
) -> Result<(u16, u16, &'a [u8]), Error> {
    if depth >= MAX_BOX_DEPTH {
        return Err(Error::LimitExceeded);
    }
    let mut r = Reader::new(body);
    r.skip(24)?; // reserved(6) + data_ref_index(2) + pre_defined/reserved(16)
    let width = r.u16()?;
    let height = r.u16()?;
    r.skip(50)?; // horiz/vert/reserved/frame_count/compressorname/depth/pre_defined

    let mut boxes = 0usize;
    let mut raw: Option<&'a [u8]> = None;
    while !r.is_empty() {
        boxes += 1;
        if boxes > MAX_BOXES_PER_CONTAINER {
            return Err(Error::LimitExceeded);
        }
        let child = next_box(&mut r)?;
        if &child.kind == config_kind {
            raw = Some(child.body);
        }
    }
    let raw = raw.ok_or(Error::InvalidFormat)?;
    Ok((width, height, raw))
}

fn parse_avc_entry<'a>(body: &'a [u8], depth: usize) -> Result<TrackCodec<'a>, Error> {
    let (width, height, raw) = parse_visual_entry(body, depth, b"avcC")?;
    parse_avcc(raw, width, height).map(TrackCodec::Avc)
}

fn parse_hevc_entry<'a>(
    sample_entry: [u8; 4],
    body: &'a [u8],
    depth: usize,
) -> Result<TrackCodec<'a>, Error> {
    let (width, height, raw) = parse_visual_entry(body, depth, b"hvcC")?;
    parse_hvcc(sample_entry, raw, width, height).map(TrackCodec::Hevc)
}

fn parse_av1_entry<'a>(body: &'a [u8], depth: usize) -> Result<TrackCodec<'a>, Error> {
    let (width, height, raw) = parse_visual_entry(body, depth, b"av1C")?;
    parse_av1c(raw, width, height).map(TrackCodec::Av1)
}

fn parse_hvcc<'a>(
    sample_entry: [u8; 4],
    raw: &'a [u8],
    width: u16,
    height: u16,
) -> Result<HevcConfig<'a>, Error> {
    let mut r = Reader::new(raw);
    let configuration_version = r.u8()?;
    if configuration_version != 1 {
        return Err(Error::InvalidFormat);
    }
    let profile_byte = r.u8()?;
    let profile_space = (profile_byte >> 6) & 0x03;
    let tier_flag = (profile_byte & 0x20) != 0;
    let profile_idc = profile_byte & 0x1f;
    let profile_compatibility_flags = r.take_array::<4>()?;
    let constraint_indicator_flags = r.take_array::<6>()?;
    let level_idc = r.u8()?;
    r.skip(3)?; // min_spatial_segmentation_idc(2) + parallelismType(1)
    let chroma_format_idc = r.u8()? & 0x03;
    let bit_depth_luma_minus8 = r.u8()? & 0x07;
    let bit_depth_chroma_minus8 = r.u8()? & 0x07;
    r.skip(2)?; // avgFrameRate
    let nal_length_size = (r.u8()? & 0x03) + 1;
    let num_arrays = usize::from(r.u8()?);
    if num_arrays > MAX_HVCC_ARRAYS {
        return Err(Error::LimitExceeded);
    }
    let mut vps: Option<&'a [u8]> = None;
    let mut sps: Option<&'a [u8]> = None;
    let mut pps: Option<&'a [u8]> = None;
    for _ in 0..num_arrays {
        let arr_hdr = r.u8()?;
        let kind = arr_hdr & 0x3f;
        let count = usize::from(r.u16()?);
        if count > MAX_HVCC_NALUS_PER_ARRAY {
            return Err(Error::LimitExceeded);
        }
        for _ in 0..count {
            let len = usize::from(r.u16()?);
            if len < 2 {
                return Err(Error::InvalidFormat);
            }
            let nal = r.take(len)?;
            match kind {
                32 => {
                    vps.get_or_insert(nal);
                }
                33 => {
                    sps.get_or_insert(nal);
                }
                34 => {
                    pps.get_or_insert(nal);
                }
                _ => {}
            }
        }
    }
    Ok(HevcConfig {
        sample_entry,
        configuration_version,
        profile_space,
        tier_flag,
        profile_idc,
        profile_compatibility_flags,
        constraint_indicator_flags,
        level_idc,
        chroma_format_idc,
        bit_depth_luma_minus8,
        bit_depth_chroma_minus8,
        nal_length_size,
        width,
        height,
        vps: vps.unwrap_or(&[]),
        sps: sps.ok_or(Error::InvalidFormat)?,
        pps: pps.ok_or(Error::InvalidFormat)?,
        raw,
    })
}

fn parse_av1c<'a>(raw: &'a [u8], width: u16, height: u16) -> Result<Av1Config<'a>, Error> {
    let mut r = Reader::new(raw);
    let marker_version = r.u8()?;
    if marker_version != 0x81 {
        return Err(Error::InvalidFormat);
    }
    let profile_level = r.u8()?;
    let flags = r.u8()?;
    let _delay_flags = r.u8()?;
    let config_obus = r.take(r.remaining())?;
    Ok(Av1Config {
        seq_profile: (profile_level >> 5) & 0x07,
        seq_level_idx_0: profile_level & 0x1f,
        seq_tier_0: (flags & 0x80) != 0,
        high_bitdepth: (flags & 0x40) != 0,
        twelve_bit: (flags & 0x20) != 0,
        monochrome: (flags & 0x10) != 0,
        chroma_subsampling_x: (flags & 0x08) != 0,
        chroma_subsampling_y: (flags & 0x04) != 0,
        chroma_sample_position: flags & 0x03,
        width,
        height,
        config_obus,
        raw,
    })
}

fn parse_avcc<'a>(raw: &'a [u8], width: u16, height: u16) -> Result<AvcConfig<'a>, Error> {
    let mut r = Reader::new(raw);
    let configuration_version = r.u8()?;
    if configuration_version != 1 {
        return Err(Error::InvalidFormat);
    }
    let profile_idc = r.u8()?;
    let profile_compatibility = r.u8()?;
    let level_idc = r.u8()?;
    let nal_length_size = (r.u8()? & 0x03) + 1;
    let num_sps = usize::from(r.u8()? & 0x1f);
    if num_sps > MAX_AVCC_PARAM_SETS {
        return Err(Error::LimitExceeded);
    }
    let mut first_sps: Option<&'a [u8]> = None;
    for _ in 0..num_sps {
        let len = usize::from(r.u16()?);
        if len == 0 {
            return Err(Error::InvalidFormat);
        }
        let nal = r.take(len)?;
        first_sps.get_or_insert(nal);
    }
    let num_pps = usize::from(r.u8()?);
    if num_pps > MAX_AVCC_PARAM_SETS {
        return Err(Error::LimitExceeded);
    }
    let mut first_pps: Option<&'a [u8]> = None;
    for _ in 0..num_pps {
        let len = usize::from(r.u16()?);
        if len == 0 {
            return Err(Error::InvalidFormat);
        }
        let nal = r.take(len)?;
        first_pps.get_or_insert(nal);
    }
    let sps = first_sps.ok_or(Error::InvalidFormat)?;
    let pps = first_pps.ok_or(Error::InvalidFormat)?;
    Ok(AvcConfig {
        configuration_version,
        profile_idc,
        profile_compatibility,
        level_idc,
        nal_length_size,
        width,
        height,
        sps,
        pps,
        raw,
    })
}

fn parse_mp4a_entry<'a>(body: &'a [u8], depth: usize) -> Result<TrackCodec<'a>, Error> {
    if depth >= MAX_BOX_DEPTH {
        return Err(Error::LimitExceeded);
    }
    let mut r = Reader::new(body);
    r.skip(16)?; // reserved(6) + data_ref_index(2) + reserved(8)
    let channels = r.u16()?;
    r.skip(6)?; // samplesize(2) + pre_defined(2) + reserved(2)
    let sample_rate_entry = r.u32()? >> 16;

    let mut boxes = 0usize;
    let mut esds_body: Option<&'a [u8]> = None;
    while !r.is_empty() {
        boxes += 1;
        if boxes > MAX_BOXES_PER_CONTAINER {
            return Err(Error::LimitExceeded);
        }
        let child = next_box(&mut r)?;
        if &child.kind == b"esds" {
            esds_body = Some(child.body);
        }
    }
    let esds = esds_body.ok_or(Error::InvalidFormat)?;
    let (object_type_indication, audio_specific_config) = parse_esds(esds)?;
    Ok(TrackCodec::Aac(AacConfig {
        channels,
        sample_rate_entry,
        object_type_indication,
        audio_specific_config,
    }))
}

fn read_esds_len(r: &mut Reader<'_>) -> Result<usize, Error> {
    let mut len = 0usize;
    for _ in 0..4 {
        let byte = r.u8()?;
        len = (len << 7) | usize::from(byte & 0x7f);
        if byte & 0x80 == 0 {
            return Ok(len);
        }
    }
    Err(Error::InvalidFormat)
}

fn parse_esds(body: &[u8]) -> Result<(u8, &[u8]), Error> {
    let mut r = Reader::new(body);
    let (_, _) = r.full_box()?;
    let mut object_type: Option<u8> = None;
    let mut asc: Option<&[u8]> = None;
    parse_esds_descriptors(&mut r, 0, &mut object_type, &mut asc)?;
    let object_type_indication = object_type.ok_or(Error::InvalidFormat)?;
    let audio_specific_config = asc.ok_or(Error::InvalidFormat)?;
    Ok((object_type_indication, audio_specific_config))
}

fn parse_esds_descriptors<'a>(
    r: &mut Reader<'a>,
    depth: usize,
    object_type: &mut Option<u8>,
    asc: &mut Option<&'a [u8]>,
) -> Result<(), Error> {
    if depth >= MAX_ESDS_DEPTH {
        return Err(Error::LimitExceeded);
    }
    let mut count = 0usize;
    while !r.is_empty() {
        count += 1;
        if count > MAX_BOXES_PER_CONTAINER {
            return Err(Error::LimitExceeded);
        }
        let tag = r.u8()?;
        let len = read_esds_len(r)?;
        let payload = r.take(len)?;
        let mut sub = Reader::new(payload);
        match tag {
            0x03 => {
                // ES_Descriptor: ES_ID(2) + flags(1) + optional fields
                sub.skip(2)?;
                let flags = sub.u8()?;
                if flags & 0x80 != 0 {
                    sub.skip(2)?; // dependsOn_ES_ID
                }
                if flags & 0x40 != 0 {
                    let url_len = usize::from(sub.u8()?);
                    sub.skip(url_len)?;
                }
                if flags & 0x20 != 0 {
                    sub.skip(2)?; // OCR_ES_Id
                }
                parse_esds_descriptors(&mut sub, depth + 1, object_type, asc)?;
            }
            0x04 => {
                // DecoderConfigDescriptor
                let oti = sub.u8()?;
                *object_type = Some(oti);
                sub.skip(12)?; // streamType(1) + bufferSizeDB(3) + maxBitrate(4) + avgBitrate(4)
                parse_esds_descriptors(&mut sub, depth + 1, object_type, asc)?;
            }
            0x05 => {
                // DecoderSpecificInfo
                *asc = Some(payload);
            }
            _ => {}
        }
    }
    Ok(())
}

fn parse_opus_entry(body: &[u8], depth: usize) -> Result<TrackCodec<'_>, Error> {
    if depth >= MAX_BOX_DEPTH {
        return Err(Error::LimitExceeded);
    }
    let mut r = Reader::new(body);
    r.skip(28)?; // AudioSampleEntry(28)

    let mut boxes = 0usize;
    let mut dops_body: Option<&[u8]> = None;
    while !r.is_empty() {
        boxes += 1;
        if boxes > MAX_BOXES_PER_CONTAINER {
            return Err(Error::LimitExceeded);
        }
        let child = next_box(&mut r)?;
        if &child.kind == b"dOps" {
            dops_body = Some(child.body);
        }
    }
    let dops = dops_body.ok_or(Error::InvalidFormat)?;
    let mut dr = Reader::new(dops);
    let version = dr.u8()?;
    if version != 0 {
        return Err(Error::InvalidFormat);
    }
    let channels = dr.u8()?;
    if channels == 0 {
        return Err(Error::InvalidFormat);
    }
    let pre_skip = dr.u16()?;
    let input_sample_rate = dr.u32()?;
    let output_gain = dr.i16()?;
    let channel_mapping_family = dr.u8()?;
    if channel_mapping_family != 0 {
        let stream_count = dr.u8()?;
        let coupled_count = dr.u8()?;
        if stream_count == 0 || coupled_count > stream_count {
            return Err(Error::InvalidFormat);
        }
        let decoded = u16::from(stream_count) + u16::from(coupled_count);
        if decoded > 255 {
            return Err(Error::InvalidFormat);
        }
        let mapping = dr.take(usize::from(channels))?;
        if mapping
            .iter()
            .any(|&idx| idx != 255 && u16::from(idx) >= decoded)
        {
            return Err(Error::InvalidFormat);
        }
    }
    Ok(TrackCodec::Opus(OpusConfig {
        channels,
        pre_skip,
        input_sample_rate,
        output_gain,
        channel_mapping_family,
    }))
}

fn parse_moof<'a>(
    body: &'a [u8],
    moof_len: usize,
    mdat_offset: usize,
    mdat: &'a [u8],
) -> Result<ParsedFragment<'a>, Error> {
    let mut r = Reader::new(body);
    let mut boxes = 0usize;
    let mut sequence_number: Option<u32> = None;
    let mut tracks: [Option<ParsedTrackFragment<'a>>; MAX_TRAFS] = [None; MAX_TRAFS];
    let mut track_count = 0usize;

    while !r.is_empty() {
        boxes += 1;
        if boxes > MAX_BOXES_PER_CONTAINER {
            return Err(Error::LimitExceeded);
        }
        let child = next_box(&mut r)?;
        match &child.kind {
            b"mfhd" => {
                let mut mr = Reader::new(child.body);
                let (_, _) = mr.full_box()?;
                sequence_number = Some(mr.u32()?);
            }
            b"traf" => {
                let slot = tracks.get_mut(track_count).ok_or(Error::LimitExceeded)?;
                *slot = Some(parse_traf(child.body)?);
                track_count += 1;
            }
            _ => {}
        }
    }

    let sequence_number = sequence_number.ok_or(Error::InvalidFormat)?;
    Ok(ParsedFragment {
        sequence_number,
        moof_len,
        mdat_offset,
        mdat,
        tracks,
        track_count,
    })
}

fn parse_traf<'a>(body: &'a [u8]) -> Result<ParsedTrackFragment<'a>, Error> {
    let mut r = Reader::new(body);
    let mut boxes = 0usize;
    let mut tfhd: Option<ParsedTfhd> = None;
    let mut base_media_decode_time: Option<u64> = None;
    let mut truns: [Option<ParsedTrun<'a>>; MAX_TRUNS_PER_TRAF] = [None; MAX_TRUNS_PER_TRAF];
    let mut trun_count = 0usize;

    while !r.is_empty() {
        boxes += 1;
        if boxes > MAX_BOXES_PER_CONTAINER {
            return Err(Error::LimitExceeded);
        }
        let child = next_box(&mut r)?;
        match &child.kind {
            b"tfhd" => tfhd = Some(parse_tfhd(child.body)?),
            b"tfdt" => {
                let mut tr = Reader::new(child.body);
                let (version, _) = tr.full_box()?;
                let t = match version {
                    0 => u64::from(tr.u32()?),
                    1 => tr.u64()?,
                    _ => return Err(Error::InvalidFormat),
                };
                base_media_decode_time = Some(t);
            }
            b"trun" => {
                let slot = truns.get_mut(trun_count).ok_or(Error::LimitExceeded)?;
                *slot = Some(parse_trun(child.body)?);
                trun_count += 1;
            }
            _ => {}
        }
    }

    let tfhd = tfhd.ok_or(Error::InvalidFormat)?;
    Ok(ParsedTrackFragment {
        tfhd,
        base_media_decode_time,
        truns,
        trun_count,
    })
}

fn parse_tfhd(body: &[u8]) -> Result<ParsedTfhd, Error> {
    let mut r = Reader::new(body);
    let (_, flags) = r.full_box()?;
    let track_id = r.u32()?;
    let base_data_offset = (flags & 0x000001 != 0).then(|| r.u64()).transpose()?;
    let default_sample_description_index = (flags & 0x000002 != 0).then(|| r.u32()).transpose()?;
    let default_sample_duration = (flags & 0x000008 != 0).then(|| r.u32()).transpose()?;
    let default_sample_size = (flags & 0x000010 != 0).then(|| r.u32()).transpose()?;
    let default_sample_flags = (flags & 0x000020 != 0).then(|| r.u32()).transpose()?;
    Ok(ParsedTfhd {
        track_id,
        flags,
        base_data_offset,
        default_sample_description_index,
        default_sample_duration,
        default_sample_size,
        default_sample_flags,
        default_base_is_moof: flags & 0x020000 != 0,
        duration_is_empty: flags & 0x010000 != 0,
    })
}

fn parse_trun<'a>(body: &'a [u8]) -> Result<ParsedTrun<'a>, Error> {
    let mut r = Reader::new(body);
    let (version, flags) = r.full_box()?;
    if version > 1 {
        return Err(Error::InvalidFormat);
    }
    let sample_count = r.u32()?;
    if sample_count as usize > MAX_SAMPLES_PER_TRUN {
        return Err(Error::LimitExceeded);
    }
    let data_offset = (flags & 0x000001 != 0).then(|| r.i32()).transpose()?;
    let first_sample_flags = (flags & 0x000004 != 0).then(|| r.u32()).transpose()?;
    let fields = usize::from(flags & 0x000100 != 0)
        + usize::from(flags & 0x000200 != 0)
        + usize::from(flags & 0x000400 != 0)
        + usize::from(flags & 0x000800 != 0);
    let stride = fields * 4;
    let total_entries_bytes = (sample_count as usize)
        .checked_mul(stride)
        .ok_or(Error::Overflow)?;
    let entries_bytes = r.take(total_entries_bytes)?;
    Ok(ParsedTrun {
        version,
        flags,
        sample_count,
        data_offset,
        first_sample_flags,
        entries_bytes,
        stride,
    })
}
