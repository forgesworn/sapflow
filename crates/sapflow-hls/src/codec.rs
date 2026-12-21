//! H.264, AAC and Opus framing and configuration helpers backed by `bitstream_kit`.

use crate::bitstream_kit;
pub use crate::bitstream_kit::aac::AAC_FRAME_SAMPLES;
use crate::bitstream_kit::h264::{
    NalUnitType, is_direct_avcc, iter_annexb_nals, parse_avcc, parse_sps,
};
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
}
