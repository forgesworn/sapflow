//! H.264, AAC and Opus framing and configuration helpers backed by `bitstream_kit`.

use crate::bitstream_kit;
pub use crate::bitstream_kit::aac::AAC_FRAME_SAMPLES;
use crate::bitstream_kit::av1::{
    Obus, SequenceHeader as Av1SequenceHeader, av1c_encoded_len, is_keyframe_frame_header,
    obu_type, parse_av1c, parse_sequence_header, write_av1c,
};
use crate::bitstream_kit::h264::{
    NalUnitType, is_direct_avcc, iter_annexb_nals, parse_avcc, parse_sps,
};
use crate::bitstream_kit::hevc;
pub use crate::bitstream_kit::opus::{OPUS_MAX_PACKET_SAMPLES, OPUS_SAMPLE_RATE};

/// AAC as described by an ADTS header or `AudioSpecificConfig`.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct AacConfig {
    /// MPEG-4 audio object type (2 = AAC-LC).
    pub object_type: u8,
    /// Index into the MPEG-4 sampling frequency table (3 is 48 kHz, 4 is 44.1 kHz).
    pub sample_rate_index: u8,
    /// Sample rate in Hz.
    pub sample_rate: u32,
    /// MPEG-4 channel configuration (1 is mono, 2 is stereo).
    pub channels: u8,
}

impl From<bitstream_kit::aac::AacConfig> for AacConfig {
    #[inline]
    fn from(c: bitstream_kit::aac::AacConfig) -> Self {
        Self {
            object_type: c.object_type,
            sample_rate_index: c.sample_rate_index,
            sample_rate: c.sample_rate,
            channels: c.channels,
        }
    }
}

impl AacConfig {
    /// The two-byte AudioSpecificConfig for `esds`.
    pub fn audio_specific_config(&self) -> [u8; 2] {
        bitstream_kit::aac::AacConfig {
            object_type: self.object_type,
            sample_rate_index: self.sample_rate_index,
            sample_rate: self.sample_rate,
            channels: self.channels,
        }
        .audio_specific_config()
    }

    /// Parses a two-byte AudioSpecificConfig (RTMP's AAC sequence header).
    /// Escaped object types and explicit sample rates are not supported.
    pub fn from_audio_specific_config(asc: &[u8]) -> Option<Self> {
        bitstream_kit::aac::AacConfig::from_audio_specific_config(asc)
            .ok()
            .map(Self::from)
    }

    /// RFC 6381 codec string, e.g. `mp4a.40.2`.
    pub fn codec_string(&self) -> String {
        bitstream_kit::aac::AacConfig {
            object_type: self.object_type,
            sample_rate_index: self.sample_rate_index,
            sample_rate: self.sample_rate,
            channels: self.channels,
        }
        .codec_string()
    }
}

/// Upper bound on one NAL unit (`4 MiB`).
const MAX_NAL: usize = bitstream_kit::h264::MAX_NAL_BYTES;

/// What the init segment and the multivariant playlist need to know about
/// the H.264 video track.
#[derive(Debug, Clone, PartialEq)]
pub struct H264Config {
    /// The SPS NAL unit, with its header and without a start code.
    pub sps: Vec<u8>,
    /// The PPS NAL unit, with its header and without a start code.
    pub pps: Vec<u8>,
    /// Picture width in pixels, from the SPS.
    pub width: u16,
    /// Picture height in pixels, from the SPS.
    pub height: u16,
    /// Frame rate from the SPS timing information, if it carries any.
    pub fps: Option<f64>,
}

impl H264Config {
    /// Builds a config from raw SPS and PPS NAL units (with their headers,
    /// without start codes).
    pub fn new(sps: &[u8], pps: &[u8]) -> Option<Self> {
        if !(4..=usize::from(u16::MAX)).contains(&sps.len())
            || !(1..=usize::from(u16::MAX)).contains(&pps.len())
            || sps[0] & 0x9f != 7
            || pps[0] & 0x9f != 8
        {
            return None;
        }
        let parsed = parse_sps(sps).ok()?;
        let (w, h) = parsed.pixel_dimensions().ok()?;
        Some(Self {
            sps: sps.to_vec(),
            pps: pps.to_vec(),
            width: u16::try_from(w).ok()?,
            height: u16::try_from(h).ok()?,
            fps: parsed.fps(),
        })
    }

    /// `profile_idc` from the SPS.
    pub fn profile(&self) -> u8 {
        self.sps[1]
    }

    /// The profile compatibility byte of the SPS (`constraint_set` flags).
    pub fn compatibility(&self) -> u8 {
        self.sps[2]
    }

    /// `level_idc` from the SPS.
    pub fn level(&self) -> u8 {
        self.sps[3]
    }

    /// RFC 6381 codec string, e.g. `avc1.64001f`.
    pub fn codec_string(&self) -> String {
        format!(
            "avc1.{:02x}{:02x}{:02x}",
            self.profile(),
            self.compatibility(),
            self.level()
        )
    }
}

/// One H.264 access unit, converted from Annex B to length-prefixed form.
#[derive(Debug, Default)]
pub struct AccessUnit {
    /// NAL units with 4-byte big-endian lengths, parameter sets and access
    /// unit delimiters removed (they live in the init segment).
    pub data: Vec<u8>,
    /// Whether the access unit holds an IDR slice, so it is a keyframe.
    pub idr: bool,
    /// An SPS NAL unit found in the access unit, with its header and no length
    /// prefix.
    pub sps: Option<Vec<u8>>,
    /// A PPS NAL unit found in the access unit, with its header and no length
    /// prefix.
    pub pps: Option<Vec<u8>>,
}

/// Collects slice/SEI NAL references in one pass without allocating unless an
/// access unit exceeds 32 NAL units.
struct NalList<'a> {
    small: [&'a [u8]; 32],
    small_len: usize,
    spill: Vec<&'a [u8]>,
    data_len: usize,
}

impl<'a> NalList<'a> {
    fn new() -> Self {
        Self {
            small: [&[]; 32],
            small_len: 0,
            spill: Vec::new(),
            data_len: 0,
        }
    }

    fn push(&mut self, nal: &'a [u8]) {
        if u32::try_from(nal.len()).is_err() {
            return;
        }
        self.data_len = self.data_len.saturating_add(4 + nal.len());
        if !self.spill.is_empty() {
            self.spill.push(nal);
        } else if let Some(slot) = self.small.get_mut(self.small_len) {
            *slot = nal;
            self.small_len += 1;
        } else {
            self.spill = Vec::with_capacity(self.small.len() * 2);
            self.spill.extend_from_slice(&self.small);
            self.spill.push(nal);
        }
    }

    fn into_length_prefixed(self) -> Vec<u8> {
        if self.data_len == 0 {
            return Vec::new();
        }
        let nals: &[&[u8]] = if self.spill.is_empty() {
            &self.small[..self.small_len]
        } else {
            &self.spill
        };
        let mut out = Vec::with_capacity(self.data_len);
        for nal in nals {
            out.extend_from_slice(&(nal.len() as u32).to_be_bytes());
            out.extend_from_slice(nal);
        }
        out
    }
}

/// Splits an Annex B buffer (one PES payload) into an access unit using a
/// single exact `Vec` allocation for `au.data`.
pub fn access_unit(annexb: &[u8]) -> AccessUnit {
    let mut au = AccessUnit::default();
    let mut nals = NalList::new();

    for (hdr, nal) in iter_annexb_nals(annexb) {
        match hdr.unit_type {
            NalUnitType::Sps => au.sps = Some(nal.to_vec()),
            NalUnitType::Pps => au.pps = Some(nal.to_vec()),
            NalUnitType::Aud
            | NalUnitType::EndOfSeq
            | NalUnitType::EndOfStream
            | NalUnitType::Filler => {}
            t => {
                if t == NalUnitType::Idr {
                    au.idr = true;
                }
                nals.push(nal);
            }
        }
    }
    au.data = nals.into_length_prefixed();
    au
}

/// HEVC / H.265 track configuration (`hvc1` sample entry in fMP4 and HLS).
#[derive(Debug, Clone, PartialEq)]
pub struct HevcConfig {
    /// Canonical 4-byte-length `HEVCDecoderConfigurationRecord` (`hvcC`).
    pub hvcc: Vec<u8>,
    /// Picture width in pixels, from the SPS.
    pub width: u16,
    /// Picture height in pixels, from the SPS.
    pub height: u16,
    /// Frame rate if known.
    pub fps: Option<f64>,
    /// Pre-formatted RFC 6381 codec string (e.g. `hvc1.1.6.L93.b0`).
    pub codec: String,
}

impl HevcConfig {
    /// Parses a wire `hvcC` record and normalises its length prefix to 4 bytes.
    pub fn from_hvcc(hvcc: &[u8]) -> Option<Self> {
        let (cfg, _) = Self::hvcc_decoder_config(hvcc)?;
        Some(cfg)
    }

    /// Parses a wire `hvcC` record, returning the canonical 4-byte config and
    /// the wire `nal_length_size` carried by the input stream.
    pub fn hvcc_decoder_config(record: &[u8]) -> Option<(Self, usize)> {
        let parsed = hevc::parse_hvcc(record).ok()?;
        let sps = hevc::parse_sps(parsed.sps).ok()?;
        let (w, h) = sps.pixel_dimensions().ok()?;
        let width = u16::try_from(w).ok().filter(|&v| v > 0)?;
        let height = u16::try_from(h).ok().filter(|&v| v > 0)?;
        let mut cbuf = [0u8; 64];
        let codec = sps.ptl.format_codec_string(b"hvc1", &mut cbuf).to_owned();
        let canonical =
            if parsed.nal_length_size == 4 && record.get(21).is_some_and(|b| (b & 0x03) == 3) {
                record.to_vec()
            } else {
                let need = hevc::hvcc_encoded_len(parsed.vps, parsed.sps, parsed.pps).ok()?;
                let mut buf = vec![0u8; need];
                hevc::write_hvcc(parsed.vps, parsed.sps, parsed.pps, true, &mut buf).ok()?;
                buf
            };
        Some((
            Self {
                hvcc: canonical,
                width,
                height,
                fps: None,
                codec,
            },
            parsed.nal_length_size,
        ))
    }

    /// Builds an `hvc1` config from Annex-B / raw VPS, SPS and PPS NAL units.
    pub fn from_parameter_sets(vps: &[u8], sps: &[u8], pps: &[u8]) -> Option<Self> {
        let need = hevc::hvcc_encoded_len(vps, sps, pps).ok()?;
        let mut buf = vec![0u8; need];
        hevc::write_hvcc(vps, sps, pps, true, &mut buf).ok()?;
        Self::from_hvcc(&buf)
    }

    /// Matches raw VPS, SPS and PPS bytes against the stored `hvcC` sets.
    pub fn matches_parameter_sets(&self, vps: &[u8], sps: &[u8], pps: &[u8]) -> bool {
        let Ok(parsed) = hevc::parse_hvcc(&self.hvcc) else {
            return false;
        };
        parsed.vps == vps && parsed.sps == sps && parsed.pps == pps
    }

    /// RFC 6381 codec string, e.g. `hvc1.1.6.L93.b0`.
    pub fn codec_string(&self) -> String {
        self.codec.clone()
    }
}

/// AV1 track configuration (`av01` sample entry in fMP4 and HLS).
#[derive(Debug, Clone, PartialEq)]
pub struct Av1Config {
    /// Complete `AV1CodecConfigurationRecord` (`av1C`).
    pub av1c: Vec<u8>,
    /// Parsed `SequenceHeader` from `configOBUs`.
    pub sequence_header: Av1SequenceHeader,
    /// Picture width in pixels.
    pub width: u16,
    /// Picture height in pixels.
    pub height: u16,
    /// Frame rate if known.
    pub fps: Option<f64>,
    /// Pre-formatted RFC 6381 codec string (e.g. `av01.0.04M.08`).
    pub codec: String,
}

impl Av1Config {
    /// Parses a wire `av1C` record.
    pub fn from_av1c(av1c: &[u8]) -> Option<Self> {
        let parsed = parse_av1c(av1c).ok()?;
        let width = u16::try_from(parsed.sequence_header.width)
            .ok()
            .filter(|&v| v > 0)?;
        let height = u16::try_from(parsed.sequence_header.height)
            .ok()
            .filter(|&v| v > 0)?;
        let mut cbuf = [0u8; 16];
        let codec = parsed
            .sequence_header
            .format_codec_string(&mut cbuf)
            .to_owned();
        Some(Self {
            av1c: av1c.to_vec(),
            sequence_header: parsed.sequence_header,
            width,
            height,
            fps: None,
            codec,
        })
    }

    /// Builds an `Av1Config` from a raw `OBU_SEQUENCE_HEADER` slice (including its OBU header and size).
    pub fn from_sequence_header_obu(seq_obu: &[u8]) -> Option<Self> {
        let mut iter = Obus::new(seq_obu);
        let obu = iter.next()?;
        if iter.next().is_some()
            || iter.had_error()
            || obu.header.obu_type != obu_type::SEQUENCE_HEADER
        {
            return None;
        }
        let seq = parse_sequence_header(obu.payload).ok()?;
        let need = av1c_encoded_len(obu.raw).ok()?;
        let mut av1c = vec![0u8; need];
        write_av1c(&seq, obu.raw, &mut av1c).ok()?;
        Self::from_av1c(&av1c)
    }

    /// RFC 6381 codec string, e.g. `av01.0.04M.08`.
    pub fn codec_string(&self) -> String {
        self.codec.clone()
    }
}

/// Active video codec configuration carried by the muxer, fMP4 writer,
/// playlist builder and recorder.
#[derive(Debug, Clone, PartialEq)]
#[non_exhaustive]
pub enum VideoConfig {
    /// H.264 / AVC (`avc1`).
    H264(H264Config),
    /// HEVC / H.265 (`hvc1`).
    Hevc(HevcConfig),
    /// AV1 (`av01`).
    Av1(Av1Config),
}

impl VideoConfig {
    /// The inner H.264 configuration, if this track is H.264.
    pub fn h264(&self) -> Option<&H264Config> {
        match self {
            Self::H264(h) => Some(h),
            Self::Hevc(_) | Self::Av1(_) => None,
        }
    }

    /// The inner HEVC configuration, if this track is HEVC.
    pub fn hevc(&self) -> Option<&HevcConfig> {
        match self {
            Self::Hevc(h) => Some(h),
            Self::H264(_) | Self::Av1(_) => None,
        }
    }

    /// The inner AV1 configuration, if this track is AV1.
    pub fn av1(&self) -> Option<&Av1Config> {
        match self {
            Self::Av1(a) => Some(a),
            Self::H264(_) | Self::Hevc(_) => None,
        }
    }

    /// Picture width in pixels.
    pub fn width(&self) -> u16 {
        match self {
            Self::H264(v) => v.width,
            Self::Hevc(v) => v.width,
            Self::Av1(v) => v.width,
        }
    }

    /// Picture height in pixels.
    pub fn height(&self) -> u16 {
        match self {
            Self::H264(v) => v.height,
            Self::Hevc(v) => v.height,
            Self::Av1(v) => v.height,
        }
    }

    /// Known frame rate, if carried by the configuration.
    pub fn fps(&self) -> Option<f64> {
        match self {
            Self::H264(v) => v.fps,
            Self::Hevc(v) => v.fps,
            Self::Av1(v) => v.fps,
        }
    }

    /// RFC 6381 codec string (`avc1...`, `hvc1...` or `av01...`).
    pub fn codec_string(&self) -> String {
        match self {
            Self::H264(v) => v.codec_string(),
            Self::Hevc(v) => v.codec_string(),
            Self::Av1(v) => v.codec_string(),
        }
    }
}

impl From<H264Config> for VideoConfig {
    fn from(v: H264Config) -> Self {
        Self::H264(v)
    }
}

impl From<HevcConfig> for VideoConfig {
    fn from(v: HevcConfig) -> Self {
        Self::Hevc(v)
    }
}

impl From<Av1Config> for VideoConfig {
    fn from(v: Av1Config) -> Self {
        Self::Av1(v)
    }
}

/// One HEVC access unit, converted to 4-byte length-prefixed form with
/// parameter sets and access-unit delimiters extracted.
#[derive(Debug, Default)]
pub struct HevcAccessUnit {
    /// NAL units with 4-byte big-endian lengths (VCL + SEI only).
    pub data: Vec<u8>,
    /// Whether the access unit holds an IRAP slice (`16..=21`).
    pub idr: bool,
    /// VPS NAL unit found in the access unit, if any.
    pub vps: Option<Vec<u8>>,
    /// SPS NAL unit found in the access unit, if any.
    pub sps: Option<Vec<u8>>,
    /// PPS NAL unit found in the access unit, if any.
    pub pps: Option<Vec<u8>>,
}

/// Splits an HEVC Annex-B buffer into one 4-byte length-prefixed access unit.
pub fn hevc_access_unit(annexb: &[u8]) -> HevcAccessUnit {
    let mut au = HevcAccessUnit::default();
    let mut nals = NalList::new();
    for (hdr, nal) in hevc::iter_annexb_nals(annexb) {
        match hdr.unit_type {
            hevc::nal_type::VPS => au.vps = Some(nal.to_vec()),
            hevc::nal_type::SPS => au.sps = Some(nal.to_vec()),
            hevc::nal_type::PPS => au.pps = Some(nal.to_vec()),
            hevc::nal_type::AUD
            | hevc::nal_type::EOS
            | hevc::nal_type::EOB
            | hevc::nal_type::FD => {}
            _ if hdr.is_vcl()
                || hdr.unit_type == hevc::nal_type::PREFIX_SEI
                || hdr.unit_type == hevc::nal_type::SUFFIX_SEI =>
            {
                if hdr.is_irap() {
                    au.idr = true;
                }
                nals.push(nal);
            }
            _ => {}
        }
    }
    au.data = nals.into_length_prefixed();
    au
}

/// Checks whether a complete 4-byte length-prefixed HEVC buffer holds only VCL and SEI.
pub(crate) fn direct_hvcc(data: &[u8], length_size: usize) -> Option<bool> {
    hevc::is_direct_hvcc(data, length_size)
}

/// Normalises a length-prefixed HEVC sample (`length_size` `1..=4`) into 4-byte form.
pub fn hevc_access_unit_hvcc(data: &[u8], length_size: usize) -> HevcAccessUnit {
    let mut au = HevcAccessUnit::default();
    if !(1..=4).contains(&length_size) {
        return au;
    }
    let mut nals = NalList::new();
    for (hdr, nal) in hevc::iter_length_prefixed_nals(data, length_size) {
        match hdr.unit_type {
            hevc::nal_type::VPS => au.vps = Some(nal.to_vec()),
            hevc::nal_type::SPS => au.sps = Some(nal.to_vec()),
            hevc::nal_type::PPS => au.pps = Some(nal.to_vec()),
            hevc::nal_type::AUD
            | hevc::nal_type::EOS
            | hevc::nal_type::EOB
            | hevc::nal_type::FD => {}
            _ if hdr.is_vcl()
                || hdr.unit_type == hevc::nal_type::PREFIX_SEI
                || hdr.unit_type == hevc::nal_type::SUFFIX_SEI =>
            {
                if hdr.is_irap() {
                    au.idr = true;
                }
                nals.push(nal);
            }
            _ => {}
        }
    }
    au.data = nals.into_length_prefixed();
    au
}

/// One AV1 temporal unit normalised for AV1-ISOBMFF `mdat` (temporal delimiter stripped).
#[derive(Debug, Default)]
pub struct Av1AccessUnit {
    /// Sample payload bytes without `OBU_TEMPORAL_DELIMITER`.
    pub data: Vec<u8>,
    /// Whether this temporal unit contains a random-access keyframe.
    pub keyframe: bool,
    /// Updated Sequence Header OBU + parsed metadata if an inline sequence header appeared.
    pub sequence_header: Option<(Vec<u8>, Av1SequenceHeader)>,
}

/// Inspects an AV1 OBU temporal unit and strips `OBU_TEMPORAL_DELIMITER` (`2`).
pub fn av1_access_unit(data: &[u8], current_seq: Option<&Av1SequenceHeader>) -> Av1AccessUnit {
    let mut au = Av1AccessUnit::default();
    let mut active_seq = current_seq.copied();
    let mut keep_len = 0usize;
    let mut has_frame = false;
    let mut iter = Obus::new(data);
    for obu in &mut iter {
        if obu.header.obu_type == obu_type::TEMPORAL_DELIMITER {
            continue;
        }
        keep_len = keep_len.saturating_add(obu.raw.len());
        match obu.header.obu_type {
            obu_type::SEQUENCE_HEADER => {
                let Ok(parsed) = parse_sequence_header(obu.payload) else {
                    return Av1AccessUnit::default();
                };
                active_seq = Some(parsed);
                if au.sequence_header.is_none() {
                    au.sequence_header = Some((obu.raw.to_vec(), parsed));
                }
            }
            obu_type::FRAME | obu_type::FRAME_HEADER => {
                has_frame = true;
                if let Some(seq) = active_seq.as_ref()
                    && let Ok(true) = is_keyframe_frame_header(obu.payload, seq)
                {
                    au.keyframe = true;
                }
            }
            _ => {}
        }
    }
    if iter.had_error() || !has_frame || keep_len == 0 {
        return Av1AccessUnit::default();
    }
    if keep_len == data.len() {
        au.data = data.to_vec();
        return au;
    }
    // Single Temporal Delimiter at offset 0 (common FFmpeg/SVT-AV1 FLV shape): one slice copy.
    if let Some(tail) = data.strip_prefix(&[0x12, 0x00])
        && keep_len == tail.len()
    {
        au.data = tail.to_vec();
        return au;
    }
    let mut out = Vec::with_capacity(keep_len);
    for obu in Obus::new(data) {
        if obu.header.obu_type != obu_type::TEMPORAL_DELIMITER {
            out.extend_from_slice(obu.raw);
        }
    }
    au.data = out;
    au
}

/// Checks whether a complete 4-byte-prefixed buffer holds only slices and SEI.
pub(crate) fn direct_avcc(data: &[u8], length_size: usize) -> Option<bool> {
    is_direct_avcc(data, length_size)
}

/// Converts a length-prefixed access unit (FLV/MP4 style, `length_size`
/// bytes per length) to the 4-byte form, with parameter sets pulled out.
/// Stops at the first length that runs past the end.
pub fn access_unit_avcc(data: &[u8], length_size: usize) -> AccessUnit {
    let mut au = AccessUnit::default();
    if !(1..=4).contains(&length_size) {
        return au;
    }
    let mut out = NalList::new();
    let nals = bitstream_kit::annexb::LengthPrefixedNals::with_max_nal(data, length_size, MAX_NAL);
    for nal in nals {
        match nal[0] & 0x1f {
            7 => au.sps = Some(nal.to_vec()),
            8 => au.pps = Some(nal.to_vec()),
            9..=12 => {}
            t => {
                if t == 5 {
                    au.idr = true;
                }
                out.push(nal);
            }
        }
    }
    au.data = out.into_length_prefixed();
    au
}

/// SPS, PPS and NAL length size from an AVCDecoderConfigurationRecord
/// (RTMP's AVC sequence header, ISO/IEC 14496-15 5.3.3.1).
pub fn avc_decoder_config(record: &[u8]) -> Option<(Vec<u8>, Vec<u8>, usize)> {
    let parsed = parse_avcc(record).ok()?;
    Some((
        parsed.sps.to_vec(),
        parsed.pps.to_vec(),
        parsed.nal_length_size,
    ))
}

/// Opus as one connection carries it: 48 kHz, one or two output channels,
/// channel mapping family 0 (RFC 7845 section 5.1.1.1).
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
#[non_exhaustive]
pub struct OpusConfig {
    /// Output channel count: 1 or 2.
    pub channels: u8,
}

impl OpusConfig {
    /// One output channel.
    pub const MONO: Self = Self { channels: 1 };
    /// Two output channels.
    pub const STEREO: Self = Self { channels: 2 };

    /// The configuration for `channels`, or `None` for any count but 1 or 2.
    pub fn new(channels: u8) -> Option<Self> {
        let config = Self { channels };
        config.is_supported().then_some(config)
    }

    /// The configuration for a stream that starts with `packet`.
    pub fn for_first_packet(stereo_negotiated: bool, packet: &[u8]) -> Option<Self> {
        let packet = opus_packet(packet)?;
        Some(if stereo_negotiated || packet.stereo {
            Self::STEREO
        } else {
            Self::MONO
        })
    }

    /// Whether sapflow can describe this configuration: one or two channels.
    pub fn is_supported(&self) -> bool {
        (1..=2).contains(&self.channels)
    }

    /// RFC 6381 codec string: `Opus`.
    pub fn codec_string(&self) -> String {
        "Opus".to_owned()
    }
}

/// What one Opus packet's TOC byte and frame count say (RFC 6716 section 3.1
/// and 3.2).
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
#[non_exhaustive]
pub struct OpusPacket {
    /// The TOC stereo flag.
    pub stereo: bool,
    /// Frames in the packet, 1 to 48.
    pub frames: u8,
    /// Duration of each frame in 48 kHz samples: 120 (2.5 ms) to 2880 (60 ms).
    pub frame_samples: u32,
}

impl OpusPacket {
    /// A packet description, for code that stands in for [`opus_packet`].
    pub fn new(stereo: bool, frames: u8, frame_samples: u32) -> Self {
        Self {
            stereo,
            frames,
            frame_samples,
        }
    }

    /// The packet's duration in 48 kHz samples, at most
    /// [`OPUS_MAX_PACKET_SAMPLES`].
    pub fn samples(&self) -> u32 {
        u32::from(self.frames) * self.frame_samples
    }
}

/// Checks one Opus packet against RFC 6716 section 3.4 rules R1..R7 and reads
/// its duration without decoding audio.
pub fn opus_packet(packet: &[u8]) -> Option<OpusPacket> {
    let parsed = bitstream_kit::opus::parse_opus_packet(packet).ok()?;
    Some(OpusPacket {
        stereo: parsed.stereo,
        frames: parsed.frames,
        frame_samples: parsed.frame_samples,
    })
}

/// The audio track's codec: AAC as before, or Opus.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
#[non_exhaustive]
pub enum AudioConfig {
    /// AAC, described by its AudioSpecificConfig.
    Aac(AacConfig),
    /// Opus at 48 kHz.
    Opus(OpusConfig),
}

impl AudioConfig {
    /// The track timescale: the AAC sample rate, or 48 kHz for Opus.
    pub fn sample_rate(&self) -> u32 {
        match self {
            Self::Aac(a) => a.sample_rate,
            Self::Opus(_) => OPUS_SAMPLE_RATE,
        }
    }

    /// The channel count the sample entry declares.
    pub fn channels(&self) -> u8 {
        match self {
            Self::Aac(a) => a.channels,
            Self::Opus(o) => o.channels,
        }
    }

    /// RFC 6381 codec string: `mp4a.40.2` for AAC-LC, `Opus` for Opus.
    pub fn codec_string(&self) -> String {
        match self {
            Self::Aac(a) => a.codec_string(),
            Self::Opus(o) => o.codec_string(),
        }
    }

    /// The AAC configuration, or `None` for Opus.
    pub fn aac(&self) -> Option<&AacConfig> {
        match self {
            Self::Aac(a) => Some(a),
            Self::Opus(_) => None,
        }
    }

    /// The Opus configuration, or `None` for AAC.
    pub fn opus(&self) -> Option<&OpusConfig> {
        match self {
            Self::Opus(o) => Some(o),
            Self::Aac(_) => None,
        }
    }
}

impl From<AacConfig> for AudioConfig {
    fn from(value: AacConfig) -> Self {
        Self::Aac(value)
    }
}

impl From<OpusConfig> for AudioConfig {
    fn from(value: OpusConfig) -> Self {
        Self::Opus(value)
    }
}

/// Iterates complete ADTS frames in `buf` without heap allocation, stopping on
/// the first malformed/truncated header or multi-block ADTS frame.
#[inline]
pub fn adts_frames_iter(buf: &[u8]) -> impl Iterator<Item = (AacConfig, &[u8])> {
    bitstream_kit::aac::AdtsFrames::new(buf).map(|(hdr, payload)| (hdr.config.into(), payload))
}

/// Splits a buffer of ADTS frames (one PES payload) into raw AAC frames.
/// Stops at the first malformed header.
pub fn adts_frames(buf: &[u8]) -> Vec<(AacConfig, &[u8])> {
    adts_frames_iter(buf).collect()
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn audio_specific_config_for_aac_lc_48k_stereo() {
        let c = AacConfig {
            object_type: 2,
            sample_rate_index: 3,
            sample_rate: 48000,
            channels: 2,
        };
        assert_eq!(c.audio_specific_config(), [0x11, 0x90]);
        assert_eq!(c.codec_string(), "mp4a.40.2");
    }

    #[test]
    fn access_unit_strips_parameter_sets_and_length_prefixes() {
        let sps = [
            0x67, 0x4d, 0x40, 0x0d, 0xec, 0xa0, 0xa0, 0xcf, 0xcf, 0x80, 0x88, 0x00, 0x00, 0x03,
            0x00, 0x08, 0x00, 0x00, 0x03, 0x01, 0xe0, 0x78, 0xa1, 0x4c, 0xb0,
        ];
        let mut buf = vec![0, 0, 0, 1, 0x09, 0xf0];
        buf.extend([0, 0, 0, 1]);
        buf.extend(sps);
        buf.extend([0, 0, 1, 0x68, 0xce, 0x3c, 0x80]);
        buf.extend([0, 0, 1, 0x65, 0x88, 0x84, 0x00]);
        let au = access_unit(&buf);
        assert!(au.idr);
        assert_eq!(au.sps.as_deref(), Some(&sps[..]));
        assert_eq!(au.pps.as_deref(), Some(&[0x68, 0xce, 0x3c, 0x80][..]));
        assert_eq!(au.data, vec![0, 0, 0, 4, 0x65, 0x88, 0x84, 0x00]);
    }

    #[test]
    fn splits_adts_frames() {
        let frame = |payload: &[u8]| {
            let len = (7 + payload.len()) as u16;
            let mut f = vec![
                0xff,
                0xf1,
                0x4c,
                0x80 | (len >> 11) as u8,
                (len >> 3) as u8,
                ((len & 7) << 5) as u8 | 0x1f,
                0xfc,
            ];
            f.extend_from_slice(payload);
            f
        };
        let mut buf = frame(b"abc");
        buf.extend(frame(b"defgh"));
        let frames = adts_frames(&buf);
        assert_eq!(frames.len(), 2);
        assert_eq!(frames[0].1, b"abc");
        assert_eq!(frames[1].1, b"defgh");
        let c = frames[0].0;
        assert_eq!((c.object_type, c.sample_rate, c.channels), (2, 48000, 2));
        assert_eq!(adts_frames(&buf[..buf.len() - 1]).len(), 1);
        assert!(adts_frames(&[0xff]).is_empty());
    }

    #[test]
    fn audio_specific_config_round_trips() {
        let c = AacConfig::from_audio_specific_config(&[0x11, 0x90]).expect("valid");
        assert_eq!((c.object_type, c.sample_rate, c.channels), (2, 48000, 2));
        assert_eq!(c.audio_specific_config(), [0x11, 0x90]);
        assert_eq!(AacConfig::from_audio_specific_config(&[0x11]), None);
        assert_eq!(AacConfig::from_audio_specific_config(&[0xf8, 0x00]), None);
        assert_eq!(AacConfig::from_audio_specific_config(&[0x17, 0x90]), None);
    }

    #[test]
    fn direct_avcc_path_accepts_only_complete_unmodified_slices() {
        for header in 0..=255 {
            let data = [0, 0, 0, 2, header, 7];
            let direct = direct_avcc(&data, 4);
            assert_eq!(direct.is_some(), matches!(header & 0x1f, 1 | 5));
            if let Some(idr) = direct {
                let converted = access_unit_avcc(&data, 4);
                assert_eq!(converted.idr, idr);
                assert_eq!(converted.data, data);
            }
            assert!(direct_avcc(&data, 2).is_none());
            assert!(direct_avcc(&data[..5], 4).is_none());
            assert_eq!(direct_avcc(&[data, data].concat(), 4), direct);
        }
        let mut oversized = vec![0x65; MAX_NAL + 5];
        oversized[..4].copy_from_slice(&(MAX_NAL as u32 + 1).to_be_bytes());
        assert!(direct_avcc(&oversized, 4).is_none());
    }

    #[test]
    fn direct_avcc_preserves_multislice_units_and_rejects_partial_tails() {
        let mut data = vec![0, 0, 0, 2, 0x06, 42, 0, 0, 0, 1, 0x41, 0, 0, 0, 1, 0x65];
        assert_eq!(direct_avcc(&data, 4), Some(true));
        let normal = access_unit_avcc(&data, 4);
        assert_eq!(normal.data, data);
        assert!(normal.idr);
        for stop in 12..data.len() {
            assert!(direct_avcc(&data[..stop], 4).is_none());
        }
        for header in [7, 8, 9, 10, 11, 12] {
            data[4] = header;
            assert!(direct_avcc(&data, 4).is_none());
        }
        let long = [0, 0, 0, 1, 0x65].repeat(33);
        assert_eq!(direct_avcc(&long, 4), None);
        assert_eq!(access_unit_avcc(&long, 4).data, long);
    }

    #[test]
    fn avcc_access_units_are_normalised() {
        let data = [0, 2, 0x09, 0xf0, 0, 2, 0x67, 0x42, 0, 3, 0x65, 0x88, 0x84];
        let au = access_unit_avcc(&data, 2);
        assert!(au.idr);
        assert_eq!(au.sps.as_deref(), Some(&[0x67, 0x42][..]));
        assert_eq!(au.data, vec![0, 0, 0, 3, 0x65, 0x88, 0x84]);
        let au = access_unit_avcc(&[0, 0, 0, 9, 0x41, 1], 4);
        assert!(au.data.is_empty());
        assert!(access_unit_avcc(&data, 0).data.is_empty());
    }

    #[test]
    fn avc_decoder_config_records() {
        let sps = [0x67, 0x4d, 0x40, 0x0d];
        let pps = [0x68, 0xef, 0xbc, 0x80];
        let mut rec = vec![1, 0x4d, 0x40, 0x0d, 0xff, 0xe1, 0, 4];
        rec.extend(sps);
        rec.extend([1, 0, 4]);
        rec.extend(pps);
        let (s, p, len) = avc_decoder_config(&rec).expect("valid");
        assert_eq!((s.as_slice(), p.as_slice(), len), (&sps[..], &pps[..], 4));
        for n in 0..rec.len() {
            assert_eq!(avc_decoder_config(&rec[..n]), None, "{n}");
        }
        assert_eq!(avc_decoder_config(&[1, 0, 0, 0, 0xff, 0xe1]), None);
    }

    #[test]
    fn non_idr_access_unit() {
        let au = access_unit(&[0, 0, 0, 1, 0x41, 0x9a, 0x00, 0x10]);
        assert!(!au.idr);
        assert_eq!(au.data, vec![0, 0, 0, 4, 0x41, 0x9a, 0x00, 0x10]);
    }

    #[test]
    fn hevc_and_av1_configs_and_access_units() {
        let vps = [
            0x40, 0x01, 0x0c, 0x01, 0xff, 0xff, 0x01, 0x60, 0x00, 0x00, 0x03, 0x00, 0x90, 0x00,
            0x00, 0x03, 0x00, 0x00, 0x03, 0x00, 0x1e, 0x95, 0x98, 0x09,
        ];
        let sps = [
            0x42, 0x01, 0x01, 0x01, 0x60, 0x00, 0x00, 0x03, 0x00, 0x90, 0x00, 0x00, 0x03, 0x00,
            0x00, 0x03, 0x00, 0x1e, 0xa0, 0x14, 0x20, 0x79, 0x65, 0x95, 0x9a, 0x49, 0x32, 0xbc,
            0x05, 0xa0, 0x20, 0x00, 0x00, 0x03, 0x00, 0x20, 0x00, 0x00, 0x03, 0x03, 0x21,
        ];
        let pps = [0x44, 0x01, 0xc1, 0x72, 0xb4, 0x62, 0x40];
        let cfg = HevcConfig::from_parameter_sets(&vps, &sps, &pps).expect("valid hevc");
        assert!(cfg.matches_parameter_sets(&vps, &sps, &pps));
        assert!(cfg.codec_string().starts_with("hvc1."));

        let mut annexb = Vec::new();
        for nal in [&vps[..], &sps[..], &pps[..], &[0x26, 0x01, 0xaf, 0x01]] {
            annexb.extend_from_slice(&[0, 0, 0, 1]);
            annexb.extend_from_slice(nal);
        }
        let au = hevc_access_unit(&annexb);
        assert!(au.idr);
        assert_eq!(au.vps.as_deref(), Some(&vps[..]));
        assert_eq!(au.sps.as_deref(), Some(&sps[..]));
        assert_eq!(au.pps.as_deref(), Some(&pps[..]));
        assert_eq!(au.data, vec![0, 0, 0, 4, 0x26, 0x01, 0xaf, 0x01]);
        assert_eq!(direct_hvcc(&au.data, 4), Some(true));

        let seq_obu = [
            0x0a, 0x0a, 0x00, 0x00, 0x00, 0x03, 0xb4, 0xff, 0x70, 0x0b, 0xe0, 0x01,
        ];
        let av1 = Av1Config::from_sequence_header_obu(&seq_obu).expect("valid av1");
        assert!(av1.codec_string().starts_with("av01."));
        let mut tu = vec![0x12, 0x00];
        tu.extend_from_slice(&seq_obu);
        tu.extend_from_slice(&[0x32, 0x02, 0x10, 0x00]); // frame OBU shown keyframe header
        let au = av1_access_unit(&tu, Some(&av1.sequence_header));
        assert!(au.keyframe);
        assert!(!au.data.starts_with(&[0x12, 0x00]));
        assert_eq!(au.data.len(), tu.len() - 2);
    }
}
