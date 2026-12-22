//! H.264 / AVC NAL headers, bounded SPS/PPS parsing and `avcC` configuration records.

use super::Error;
use super::annexb::{AnnexBNals, LengthPrefixedNals};
use super::bits::RbspBitReader;

/// Hard limit on a single H.264 NAL unit payload (`4 MiB`).
pub const MAX_NAL_BYTES: usize = super::annexb::MAX_NAL_BYTES;
/// Maximum SPS or PPS entries scanned inside an `avcC` record.
pub const MAX_AVCC_PARAM_SETS: usize = 32;

/// Decoded H.264 NAL unit type (`nal_unit_type`, 5 bits).
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
#[non_exhaustive]
pub enum NalUnitType {
    /// Non-IDR coded slice (`1`).
    Slice,
    /// IDR slice (`5`).
    Idr,
    /// Supplemental enhancement information (`6`).
    Sei,
    /// Sequence parameter set (`7`).
    Sps,
    /// Picture parameter set (`8`).
    Pps,
    /// Access unit delimiter (`9`).
    Aud,
    /// End of sequence (`10`).
    EndOfSeq,
    /// End of stream (`11`).
    EndOfStream,
    /// Filler data (`12`).
    Filler,
    /// Any other NAL unit type (`0..=31`).
    Other(u8),
}

impl NalUnitType {
    /// Converts a raw 5-bit `nal_unit_type` value.
    #[must_use]
    pub const fn from_u8(raw: u8) -> Self {
        match raw & 0x1f {
            1 => Self::Slice,
            5 => Self::Idr,
            6 => Self::Sei,
            7 => Self::Sps,
            8 => Self::Pps,
            9 => Self::Aud,
            10 => Self::EndOfSeq,
            11 => Self::EndOfStream,
            12 => Self::Filler,
            other => Self::Other(other),
        }
    }

    /// Raw 5-bit wire value.
    #[must_use]
    pub const fn as_u8(self) -> u8 {
        match self {
            Self::Slice => 1,
            Self::Idr => 5,
            Self::Sei => 6,
            Self::Sps => 7,
            Self::Pps => 8,
            Self::Aud => 9,
            Self::EndOfSeq => 10,
            Self::EndOfStream => 11,
            Self::Filler => 12,
            Self::Other(v) => v & 0x1f,
        }
    }
}

/// One-byte H.264 NAL header (`forbidden_zero_bit == 0`).
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct NalHeader {
    /// `nal_ref_idc` (`0..=3`).
    pub ref_idc: u8,
    /// 5-bit `nal_unit_type`.
    pub unit_type: NalUnitType,
}

impl NalHeader {
    /// Parses the one-byte H.264 NAL header, rejecting `forbidden_zero_bit != 0`.
    pub const fn parse(byte: u8) -> Result<Self, Error> {
        if (byte & 0x80) != 0 {
            return Err(Error::InvalidFormat);
        }
        Ok(Self {
            ref_idc: (byte >> 5) & 0x03,
            unit_type: NalUnitType::from_u8(byte & 0x1f),
        })
    }
}

/// Parsed H.264 Sequence Parameter Set (ISO/IEC 14496-10 section 7.3.2.1.1).
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct Sps {
    /// `profile_idc`.
    pub profile_idc: u8,
    /// `constraint_set0..=5_flag` byte.
    pub constraint_flags: u8,
    /// `level_idc`.
    pub level_idc: u8,
    /// `seq_parameter_set_id` (`0..=31`).
    pub seq_parameter_set_id: u32,
    /// `chroma_format_idc` (`0..=3`, default `1` = 4:2:0).
    pub chroma_format_idc: u32,
    /// `separate_colour_plane_flag`.
    pub separate_colour_plane_flag: bool,
    /// `bit_depth_luma_minus8` (`0..=6`).
    pub bit_depth_luma_minus8: u32,
    /// `pic_width_in_mbs_minus1`.
    pub pic_width_in_mbs_minus1: u32,
    /// `pic_height_in_map_units_minus1`.
    pub pic_height_in_map_units_minus1: u32,
    /// `frame_mbs_only_flag`.
    pub frame_mbs_only_flag: bool,
    crop_left: u32,
    crop_right: u32,
    crop_top: u32,
    crop_bottom: u32,
    num_units_in_tick: Option<u32>,
    time_scale: Option<u32>,
}

impl Sps {
    /// Coded macroblock width `(pic_width_in_mbs_minus1 + 1)`.
    #[must_use]
    pub const fn pic_width_in_mbs(&self) -> u32 {
        self.pic_width_in_mbs_minus1 + 1
    }

    /// Coded map-unit height `(pic_height_in_map_units_minus1 + 1)`.
    #[must_use]
    pub const fn pic_height_in_map_units(&self) -> u32 {
        self.pic_height_in_map_units_minus1 + 1
    }

    /// Macroblock count per map unit (`width_in_mbs * height_in_map_units`).
    #[must_use]
    pub fn pic_size_in_map_units(&self) -> u32 {
        self.pic_width_in_mbs()
            .saturating_mul(self.pic_height_in_map_units())
    }

    /// Decoded pixel `(width, height)` after applying chroma subsampling and frame cropping.
    pub fn pixel_dimensions(&self) -> Result<(u32, u32), Error> {
        let coded_w = self
            .pic_width_in_mbs_minus1
            .checked_add(1)
            .and_then(|w| w.checked_mul(16))
            .ok_or(Error::InvalidFormat)?;
        let mul = if self.frame_mbs_only_flag { 1u32 } else { 2u32 };
        let coded_h = self
            .pic_height_in_map_units_minus1
            .checked_add(1)
            .and_then(|h| h.checked_mul(16))
            .and_then(|h| h.checked_mul(mul))
            .ok_or(Error::InvalidFormat)?;

        let (sub_w, sub_h) = if self.separate_colour_plane_flag || self.chroma_format_idc == 0 {
            (1u32, 1u32)
        } else {
            match self.chroma_format_idc {
                1 => (2, 2),
                2 => (2, 1),
                3 => (1, 1),
                _ => return Err(Error::InvalidFormat),
            }
        };
        let crop_unit_x = sub_w;
        let crop_unit_y = sub_h * mul;

        let crop_x = self
            .crop_left
            .checked_add(self.crop_right)
            .and_then(|c| c.checked_mul(crop_unit_x))
            .ok_or(Error::InvalidFormat)?;
        let crop_y = self
            .crop_top
            .checked_add(self.crop_bottom)
            .and_then(|c| c.checked_mul(crop_unit_y))
            .ok_or(Error::InvalidFormat)?;

        let width = coded_w.checked_sub(crop_x).ok_or(Error::InvalidFormat)?;
        let height = coded_h.checked_sub(crop_y).ok_or(Error::InvalidFormat)?;
        if width == 0 || height == 0 {
            return Err(Error::InvalidFormat);
        }
        Ok((width, height))
    }

    /// VUI frame rate (`time_scale / (2 * num_units_in_tick)`), when present and non-zero.
    #[must_use]
    pub fn fps(&self) -> Option<f64> {
        let units = self.num_units_in_tick?;
        let scale = self.time_scale?;
        if units == 0 || scale == 0 {
            return None;
        }
        Some(f64::from(scale) / (2.0 * f64::from(units)))
    }

    /// Formats the RFC 6381 codec string (for example `avc1.64001f`) into `out`.
    pub fn format_codec_string<'a>(&self, out: &'a mut [u8; 11]) -> &'a str {
        write_avc1_codec_string(self.profile_idc, self.constraint_flags, self.level_idc, out)
    }

    /// Allocates the RFC 6381 codec string (for example `avc1.64001f`).
    #[must_use]
    pub fn codec_string(&self) -> String {
        let mut buf = [0u8; 11];
        String::from(self.format_codec_string(&mut buf))
    }
}

#[inline]
const fn lower_hex(nibble: u8) -> u8 {
    let n = nibble & 0x0f;
    if n < 10 { b'0' + n } else { b'a' + (n - 10) }
}

/// Formats `avc1.PPCCLL` into a fixed 11-byte buffer without allocation.
pub(crate) fn write_avc1_codec_string(
    profile: u8,
    compat: u8,
    level: u8,
    out: &mut [u8; 11],
) -> &str {
    *out = [
        b'a',
        b'v',
        b'c',
        b'1',
        b'.',
        lower_hex(profile >> 4),
        lower_hex(profile),
        lower_hex(compat >> 4),
        lower_hex(compat),
        lower_hex(level >> 4),
        lower_hex(level),
    ];
    core::str::from_utf8(out).unwrap_or("avc1.000000")
}

fn skip_scaling_list(r: &mut RbspBitReader<'_>, size: usize) -> Result<(), Error> {
    let mut last_scale = 8i32;
    let mut next_scale = 8i32;
    for _ in 0..size {
        if next_scale != 0 {
            let delta = r.read_se()?;
            if !(-128..=127).contains(&delta) {
                return Err(Error::InvalidFormat);
            }
            next_scale = (last_scale + delta + 256) % 256;
        }
        if next_scale != 0 {
            last_scale = next_scale;
        }
    }
    Ok(())
}

fn parse_vui_timing(r: &mut RbspBitReader<'_>) -> Result<(Option<u32>, Option<u32>), Error> {
    if r.read_bit()? {
        let aspect_ratio_idc = r.read_bits(8)?;
        if aspect_ratio_idc == 255 {
            r.skip_bits(32)?;
        }
    }
    if r.read_bit()? {
        let _ = r.read_bit()?;
    }
    if r.read_bit()? {
        r.skip_bits(4)?; // video_format(3) + video_full_range_flag(1)
        if r.read_bit()? {
            r.skip_bits(24)?;
        }
    }
    if r.read_bit()? {
        let _ = r.read_ue()?;
        let _ = r.read_ue()?;
    }
    if r.read_bit()? {
        let num_units_in_tick = r.read_bits(32)?;
        let time_scale = r.read_bits(32)?;
        let _fixed_frame_rate_flag = r.read_bit()?;
        return Ok((Some(num_units_in_tick), Some(time_scale)));
    }
    Ok((None, None))
}

/// Parses an H.264 SPS NAL unit (including its 1-byte NAL header, without Annex-B start code).
pub fn parse_sps(nal: &[u8]) -> Result<Sps, Error> {
    if nal.len() < 4 {
        return Err(Error::Truncated);
    }
    let header = NalHeader::parse(*nal.first().ok_or(Error::Truncated)?)?;
    if header.unit_type != NalUnitType::Sps {
        return Err(Error::InvalidFormat);
    }
    let body = nal.get(1..).ok_or(Error::Truncated)?;
    let mut r = RbspBitReader::new(body);
    let profile_idc = r.read_bits(8)? as u8;
    let constraint_flags = r.read_bits(8)? as u8;
    let level_idc = r.read_bits(8)? as u8;
    let seq_parameter_set_id = r.read_ue()?;
    if seq_parameter_set_id > 31 {
        return Err(Error::InvalidFormat);
    }

    let mut chroma_format_idc = 1u32;
    let mut separate_colour_plane_flag = false;
    let mut bit_depth_luma_minus8 = 0u32;

    if matches!(
        profile_idc,
        100 | 110 | 122 | 244 | 44 | 83 | 86 | 118 | 128 | 138 | 139 | 134 | 135
    ) {
        chroma_format_idc = r.read_ue()?;
        if chroma_format_idc > 3 {
            return Err(Error::InvalidFormat);
        }
        if chroma_format_idc == 3 {
            separate_colour_plane_flag = r.read_bit()?;
        }
        bit_depth_luma_minus8 = r.read_ue()?;
        if bit_depth_luma_minus8 > 6 {
            return Err(Error::InvalidFormat);
        }
        let bit_depth_chroma_minus8 = r.read_ue()?;
        if bit_depth_chroma_minus8 > 6 {
            return Err(Error::InvalidFormat);
        }
        let _qpprime_y_zero_transform_bypass_flag = r.read_bit()?;
        if r.read_bit()? {
            let count = if chroma_format_idc != 3 {
                8usize
            } else {
                12usize
            };
            for i in 0..count {
                if r.read_bit()? {
                    skip_scaling_list(&mut r, if i < 6 { 16 } else { 64 })?;
                }
            }
        }
    }

    let log2_max_frame_num_minus4 = r.read_ue()?;
    if log2_max_frame_num_minus4 > 12 {
        return Err(Error::InvalidFormat);
    }
    let pic_order_cnt_type = r.read_ue()?;
    if pic_order_cnt_type > 2 {
        return Err(Error::InvalidFormat);
    }
    match pic_order_cnt_type {
        0 => {
            let log2_max_poc_lsb_minus4 = r.read_ue()?;
            if log2_max_poc_lsb_minus4 > 12 {
                return Err(Error::InvalidFormat);
            }
        }
        1 => {
            let _delta_pic_order_always_zero_flag = r.read_bit()?;
            let _offset_for_non_ref_pic = r.read_se()?;
            let _offset_for_top_to_bottom_field = r.read_se()?;
            let num_ref_frames_in_poc_cycle = r.read_ue()?;
            if num_ref_frames_in_poc_cycle > 255 {
                return Err(Error::InvalidFormat);
            }
            for _ in 0..num_ref_frames_in_poc_cycle {
                let _ = r.read_se()?;
            }
        }
        _ => {}
    }

    let max_num_ref_frames = r.read_ue()?;
    if max_num_ref_frames > 16 {
        return Err(Error::InvalidFormat);
    }
    let _gaps_in_frame_num_value_allowed_flag = r.read_bit()?;
    let pic_width_in_mbs_minus1 = r.read_ue()?;
    let pic_height_in_map_units_minus1 = r.read_ue()?;
    let frame_mbs_only_flag = r.read_bit()?;
    if !frame_mbs_only_flag {
        let _mb_adaptive_frame_field_flag = r.read_bit()?;
    }
    let _direct_8x8_inference_flag = r.read_bit()?;
    let (crop_left, crop_right, crop_top, crop_bottom) = if r.read_bit()? {
        (r.read_ue()?, r.read_ue()?, r.read_ue()?, r.read_ue()?)
    } else {
        (0, 0, 0, 0)
    };
    let (num_units_in_tick, time_scale) = if r.read_bit()? {
        parse_vui_timing(&mut r)?
    } else {
        r.skip_rbsp_trailing_bits()?;
        (None, None)
    };

    let sps = Sps {
        profile_idc,
        constraint_flags,
        level_idc,
        seq_parameter_set_id,
        chroma_format_idc,
        separate_colour_plane_flag,
        bit_depth_luma_minus8,
        pic_width_in_mbs_minus1,
        pic_height_in_map_units_minus1,
        frame_mbs_only_flag,
        crop_left,
        crop_right,
        crop_top,
        crop_bottom,
        num_units_in_tick,
        time_scale,
    };
    let _ = sps.pixel_dimensions()?;
    Ok(sps)
}

/// Parsed H.264 Picture Parameter Set summary (ISO/IEC 14496-10 section 7.3.2.2).
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct Pps {
    /// `pic_parameter_set_id` (`0..=255`).
    pub pic_parameter_set_id: u32,
    /// Referenced `seq_parameter_set_id` (`0..=31`).
    pub seq_parameter_set_id: u32,
    /// `entropy_coding_mode_flag` (`true` = CABAC, `false` = CAVLC).
    pub cabac: bool,
}

/// Parses and validates an H.264 PPS NAL unit against its referenced [`Sps`].
pub fn parse_pps(nal: &[u8], sps: &Sps) -> Result<Pps, Error> {
    let header = NalHeader::parse(*nal.first().ok_or(Error::Truncated)?)?;
    if header.unit_type != NalUnitType::Pps {
        return Err(Error::InvalidFormat);
    }
    let body = nal.get(1..).ok_or(Error::Truncated)?;
    let mut r = RbspBitReader::new(body);
    let pic_parameter_set_id = r.read_ue()?;
    if pic_parameter_set_id > 255 {
        return Err(Error::InvalidFormat);
    }
    let seq_parameter_set_id = r.read_ue()?;
    if seq_parameter_set_id != sps.seq_parameter_set_id {
        return Err(Error::InvalidFormat);
    }
    let cabac = r.read_bit()?;
    let _bottom_field_pic_order_in_frame_present_flag = r.read_bit()?;
    let num_slice_groups_minus1 = r.read_ue()?;
    if num_slice_groups_minus1 > 7 {
        return Err(Error::InvalidFormat);
    }
    if num_slice_groups_minus1 > 0 {
        let map_type = r.read_ue()?;
        match map_type {
            0 => {
                for _ in 0..=num_slice_groups_minus1 {
                    let _run_length_minus1 = r.read_ue()?;
                }
            }
            1 => {}
            2 => {
                let pic_size = sps.pic_size_in_map_units();
                let width = sps.pic_width_in_mbs().max(1);
                for _ in 0..num_slice_groups_minus1 {
                    let top_left = r.read_ue()?;
                    let bottom_right = r.read_ue()?;
                    if top_left > bottom_right
                        || bottom_right > pic_size
                        || top_left % width > bottom_right % width
                    {
                        return Err(Error::InvalidFormat);
                    }
                }
            }
            3..=5 => {
                let _direction = r.read_bit()?;
                let _rate_minus1 = r.read_ue()?;
            }
            6 => {
                let pic_size_in_map_units_minus1 = r.read_ue()?;
                if pic_size_in_map_units_minus1.saturating_add(1) != sps.pic_size_in_map_units() {
                    return Err(Error::InvalidFormat);
                }
                let bits = 32 - num_slice_groups_minus1.leading_zeros() as u8;
                let count = usize::try_from(pic_size_in_map_units_minus1)
                    .map_err(|_| Error::LimitExceeded)?
                    .checked_add(1)
                    .ok_or(Error::LimitExceeded)?;
                if count > 65_536 {
                    return Err(Error::LimitExceeded);
                }
                for _ in 0..count {
                    let _ = r.read_bits(bits)?;
                }
            }
            _ => return Err(Error::InvalidFormat),
        }
    }
    let num_ref_idx_l0 = r.read_ue()?;
    let num_ref_idx_l1 = r.read_ue()?;
    if num_ref_idx_l0 > 31 || num_ref_idx_l1 > 31 {
        return Err(Error::InvalidFormat);
    }
    let _weighted_pred_flag = r.read_bit()?;
    let weighted_bipred_idc = r.read_bits(2)?;
    if weighted_bipred_idc > 2 {
        return Err(Error::InvalidFormat);
    }
    let qp_min = -26i32 - 6 * (sps.bit_depth_luma_minus8 as i32);
    let pic_init_qp_minus26 = r.read_se()?;
    if !(qp_min..=25).contains(&pic_init_qp_minus26) {
        return Err(Error::InvalidFormat);
    }
    let pic_init_qs_minus26 = r.read_se()?;
    if !(-26..=25).contains(&pic_init_qs_minus26) {
        return Err(Error::InvalidFormat);
    }
    let chroma_qp_index_offset = r.read_se()?;
    if !(-12..=12).contains(&chroma_qp_index_offset) {
        return Err(Error::InvalidFormat);
    }
    let _deblocking_filter_control_present_flag = r.read_bit()?;
    let _constrained_intra_pred_flag = r.read_bit()?;
    let _redundant_pic_cnt_present_flag = r.read_bit()?;

    if r.more_rbsp_data() {
        let transform_8x8 = r.read_bit()?;
        if r.read_bit()? {
            let extra = if transform_8x8 {
                if sps.chroma_format_idc != 3 { 2 } else { 6 }
            } else {
                0
            };
            for i in 0..(6 + extra) {
                if r.read_bit()? {
                    skip_scaling_list(&mut r, if i < 6 { 16 } else { 64 })?;
                }
            }
        }
        let second_chroma = r.read_se()?;
        if !(-12..=12).contains(&second_chroma) {
            return Err(Error::InvalidFormat);
        }
    }
    r.skip_rbsp_trailing_bits()?;
    Ok(Pps {
        pic_parameter_set_id,
        seq_parameter_set_id,
        cabac,
    })
}

/// Zero-copy view of an `AVCDecoderConfigurationRecord` (`avcC`).
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct AvcDecoderConfig<'a> {
    /// `AVCProfileIndication`.
    pub profile_idc: u8,
    /// `profile_compatibility`.
    pub profile_compatibility: u8,
    /// `AVCLevelIndication`.
    pub level_idc: u8,
    /// NAL length prefix size in bytes (`1..=4`).
    pub nal_length_size: usize,
    /// First Sequence Parameter Set NAL unit.
    pub sps: &'a [u8],
    /// First Picture Parameter Set NAL unit.
    pub pps: &'a [u8],
}

/// Parses a bounded `AVCDecoderConfigurationRecord` (`avcC`), extracting the
/// first SPS and PPS without allocating or panicking on truncated records.
pub fn parse_avcc(record: &[u8]) -> Result<AvcDecoderConfig<'_>, Error> {
    let Some((hdr, mut rest)) = record.split_first_chunk::<6>() else {
        return Err(Error::Truncated);
    };
    if hdr[0] != 1 {
        return Err(Error::InvalidFormat);
    }
    let nal_length_size = usize::from(hdr[4] & 0x03) + 1;
    let num_sps = usize::from(hdr[5] & 0x1f);
    if num_sps > MAX_AVCC_PARAM_SETS {
        return Err(Error::LimitExceeded);
    }
    let mut first_sps: Option<&[u8]> = None;
    for _ in 0..num_sps {
        let Some((len_bytes, tail)) = rest.split_first_chunk::<2>() else {
            return Err(Error::Truncated);
        };
        let len = usize::from(u16::from_be_bytes(*len_bytes));
        if len == 0 {
            return Err(Error::InvalidFormat);
        }
        let Some((nal, next)) = tail.split_at_checked(len) else {
            return Err(Error::Truncated);
        };
        first_sps.get_or_insert(nal);
        rest = next;
    }
    let Some((&num_pps_u8, tail)) = rest.split_first() else {
        return Err(Error::Truncated);
    };
    rest = tail;
    let num_pps = usize::from(num_pps_u8);
    if num_pps > MAX_AVCC_PARAM_SETS {
        return Err(Error::LimitExceeded);
    }
    let mut first_pps: Option<&[u8]> = None;
    for _ in 0..num_pps {
        let Some((len_bytes, tail)) = rest.split_first_chunk::<2>() else {
            return Err(Error::Truncated);
        };
        let len = usize::from(u16::from_be_bytes(*len_bytes));
        if len == 0 {
            return Err(Error::InvalidFormat);
        }
        let Some((nal, next)) = tail.split_at_checked(len) else {
            return Err(Error::Truncated);
        };
        first_pps.get_or_insert(nal);
        rest = next;
    }
    let sps = first_sps.ok_or(Error::InvalidFormat)?;
    let pps = first_pps.ok_or(Error::InvalidFormat)?;
    let sps_hdr = NalHeader::parse(*sps.first().ok_or(Error::InvalidFormat)?)?;
    let pps_hdr = NalHeader::parse(*pps.first().ok_or(Error::InvalidFormat)?)?;
    if sps_hdr.unit_type != NalUnitType::Sps || pps_hdr.unit_type != NalUnitType::Pps {
        return Err(Error::InvalidFormat);
    }
    Ok(AvcDecoderConfig {
        profile_idc: hdr[1],
        profile_compatibility: hdr[2],
        level_idc: hdr[3],
        nal_length_size,
        sps,
        pps,
    })
}

/// Exact encoded byte length of a single-SPS/single-PPS `avcC` record.
pub fn avcc_encoded_len(sps: &[u8], pps: &[u8]) -> Result<usize, Error> {
    if sps.len() < 4
        || sps.len() > usize::from(u16::MAX)
        || pps.is_empty()
        || pps.len() > usize::from(u16::MAX)
    {
        return Err(Error::InvalidFormat);
    }
    let sps_hdr = NalHeader::parse(*sps.first().ok_or(Error::InvalidFormat)?)?;
    let pps_hdr = NalHeader::parse(*pps.first().ok_or(Error::InvalidFormat)?)?;
    if sps_hdr.unit_type != NalUnitType::Sps || pps_hdr.unit_type != NalUnitType::Pps {
        return Err(Error::InvalidFormat);
    }
    Ok(11 + sps.len() + pps.len())
}

/// Writes an `AVCDecoderConfigurationRecord` (`4`-byte length prefix) into `out`.
pub fn write_avcc<'a>(sps: &[u8], pps: &[u8], out: &'a mut [u8]) -> Result<&'a [u8], Error> {
    let need = avcc_encoded_len(sps, pps)?;
    if out.len() < need {
        return Err(Error::Capacity { required: need });
    }
    let Some(dst) = out.get_mut(..need) else {
        return Err(Error::Capacity { required: need });
    };
    let (hdr, rest) = dst
        .split_first_chunk_mut::<8>()
        .ok_or(Error::InvalidFormat)?;
    let (p1, p2, p3) = (
        *sps.get(1).ok_or(Error::InvalidFormat)?,
        *sps.get(2).ok_or(Error::InvalidFormat)?,
        *sps.get(3).ok_or(Error::InvalidFormat)?,
    );
    *hdr = [
        1,
        p1,
        p2,
        p3,
        0xff,
        0xe1,
        (sps.len() >> 8) as u8,
        sps.len() as u8,
    ];
    let (sps_dst, rest) = rest.split_at_mut(sps.len());
    sps_dst.copy_from_slice(sps);
    let (pps_hdr, pps_dst) = rest
        .split_first_chunk_mut::<3>()
        .ok_or(Error::InvalidFormat)?;
    *pps_hdr = [1, (pps.len() >> 8) as u8, pps.len() as u8];
    pps_dst.copy_from_slice(pps);
    Ok(dst)
}

/// Checks whether a complete length-prefixed buffer consists solely of
/// 4-byte-prefixed slices (`1`, `5`) and optional SEI (`6`) NAL units.
#[must_use]
pub fn is_direct_avcc(mut data: &[u8], length_size: usize) -> Option<bool> {
    if length_size != 4 {
        return None;
    }
    let mut idr = false;
    let mut slice = false;
    for _ in 0..32 {
        let (prefix, rest) = data.split_first_chunk::<4>()?;
        let len = u32::from_be_bytes(*prefix) as usize;
        if len == 0 || len > MAX_NAL_BYTES {
            return None;
        }
        let (nal, tail) = rest.split_at_checked(len)?;
        match *nal.first()? & 0x1f {
            1 => slice = true,
            5 => {
                slice = true;
                idr = true;
            }
            6 => {}
            _ => return None,
        }
        if tail.is_empty() {
            return slice.then_some(idr);
        }
        data = tail;
    }
    None
}

/// Iterates valid H.264 NAL units from an Annex-B buffer, ignoring units with
/// `forbidden_zero_bit != 0`, empty units or units above `MAX_NAL_BYTES`.
#[inline]
pub fn iter_annexb_nals<'a>(buf: &'a [u8]) -> impl Iterator<Item = (NalHeader, &'a [u8])> + 'a {
    AnnexBNals::new(buf).filter_map(|nal| {
        if nal.len() > MAX_NAL_BYTES {
            return None;
        }
        let &first = nal.first()?;
        let header = NalHeader::parse(first).ok()?;
        Some((header, nal))
    })
}

/// Iterates valid H.264 NAL units from a length-prefixed buffer (`length_size` `1..=4`).
#[inline]
pub fn iter_length_prefixed_nals<'a>(
    buf: &'a [u8],
    length_size: usize,
) -> impl Iterator<Item = (NalHeader, &'a [u8])> + 'a {
    LengthPrefixedNals::new(buf, length_size).filter_map(|nal| {
        let &first = nal.first()?;
        let header = NalHeader::parse(first).ok()?;
        Some((header, nal))
    })
}
