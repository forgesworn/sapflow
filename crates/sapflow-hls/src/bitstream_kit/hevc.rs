//! HEVC / H.265 NAL headers, VPS/SPS/PPS parsing, `hvcC` and RFC 6381 strings.

use super::Error;
use super::annexb::{AnnexBNals, LengthPrefixedNals};
use super::bits::RbspBitReader;

/// Hard limit on a single HEVC NAL unit payload (`4 MiB`).
pub const MAX_NAL_BYTES: usize = super::annexb::MAX_NAL_BYTES;
/// Maximum parameter-set arrays permitted in `hvcC`.
pub const MAX_HVCC_ARRAYS: usize = 32;
/// Maximum NAL units permitted inside a single `hvcC` array.
pub const MAX_HVCC_NALUS_PER_ARRAY: usize = 32;

/// HEVC NAL unit type value constants (ITU-T H.265 Table 7-1).
pub mod nal_type {
    /// BLA with leading picture (`16`).
    pub const BLA_W_LP: u8 = 16;
    /// RSV IRAP upper bound (`21`).
    pub const IRAP_MAX: u8 = 21;
    /// Video Parameter Set (`32`).
    pub const VPS: u8 = 32;
    /// Sequence Parameter Set (`33`).
    pub const SPS: u8 = 33;
    /// Picture Parameter Set (`34`).
    pub const PPS: u8 = 34;
    /// Access Unit Delimiter (`35`).
    pub const AUD: u8 = 35;
    /// End of Sequence (`36`).
    pub const EOS: u8 = 36;
    /// End of Bitstream (`37`).
    pub const EOB: u8 = 37;
    /// Filler Data (`38`).
    pub const FD: u8 = 38;
    /// Prefix SEI (`39`).
    pub const PREFIX_SEI: u8 = 39;
    /// Suffix SEI (`40`).
    pub const SUFFIX_SEI: u8 = 40;
}

/// Two-byte HEVC NAL unit header (ITU-T H.265 section 7.3.1.2).
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct NalHeader {
    /// 6-bit `nal_unit_type` (`0..=63`).
    pub unit_type: u8,
    /// 6-bit `nuh_layer_id`.
    pub layer_id: u8,
    /// 3-bit `nuh_temporal_id_plus1` (`1..=7`).
    pub temporal_id_plus1: u8,
}

impl NalHeader {
    /// Parses the two-byte HEVC NAL header at the start of `nal`.
    pub const fn parse(nal: &[u8]) -> Result<Self, Error> {
        let Some((hdr, _)) = nal.split_first_chunk::<2>() else {
            return Err(Error::Truncated);
        };
        if (hdr[0] & 0x80) != 0 {
            return Err(Error::InvalidFormat);
        }
        let temporal_id_plus1 = hdr[1] & 0x07;
        if temporal_id_plus1 == 0 {
            return Err(Error::InvalidFormat);
        }
        Ok(Self {
            unit_type: (hdr[0] >> 1) & 0x3f,
            layer_id: ((hdr[0] & 0x01) << 5) | (hdr[1] >> 3),
            temporal_id_plus1,
        })
    }

    /// Whether this NAL unit is an Intra Random Access Point (`16..=21`: BLA/IDR/CRA).
    #[must_use]
    pub const fn is_irap(self) -> bool {
        self.unit_type >= nal_type::BLA_W_LP && self.unit_type <= nal_type::IRAP_MAX
    }

    /// Whether this NAL unit carries coded video layer slice data (`0..=31`).
    #[must_use]
    pub const fn is_vcl(self) -> bool {
        self.unit_type < 32
    }
}

/// HEVC `profile_tier_level()` summary (ITU-T H.265 section 7.3.3).
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct ProfileTierLevel {
    /// `general_profile_space` (`0..=3`).
    pub profile_space: u8,
    /// `general_tier_flag`.
    pub tier_flag: bool,
    /// `general_profile_idc` (`0..=31`).
    pub profile_idc: u8,
    /// `general_profile_compatibility_flags` (`[u8; 4]` big-endian).
    pub profile_compatibility_flags: [u8; 4],
    /// 48-bit `general_constraint_indicator_flags`.
    pub constraint_indicator_flags: [u8; 6],
    /// `general_level_idc` (for example `90` = level 3.0, `93` = level 3.1).
    pub level_idc: u8,
}

impl ProfileTierLevel {
    /// Formats the RFC 6381 codec string per ISO/IEC 14496-15 Annex E.3
    /// (for example `hvc1.1.6.L90.90`) into `out`.
    pub fn format_codec_string<'a>(
        &self,
        sample_entry: &[u8; 4],
        out: &'a mut [u8; 64],
    ) -> &'a str {
        let mut pos = 0usize;
        let push = |buf: &mut [u8; 64], pos: &mut usize, s: &[u8]| {
            if let Some(dst) = buf.get_mut(*pos..*pos + s.len()) {
                dst.copy_from_slice(s);
                *pos += s.len();
            }
        };
        let push_byte = |buf: &mut [u8; 64], pos: &mut usize, b: u8| {
            if let Some(dst) = buf.get_mut(*pos) {
                *dst = b;
                *pos += 1;
            }
        };
        let push_dec = |buf: &mut [u8; 64], pos: &mut usize, v: u8| {
            if v >= 100 {
                push_byte(buf, pos, b'0' + (v / 100));
            }
            if v >= 10 {
                push_byte(buf, pos, b'0' + ((v / 10) % 10));
            }
            push_byte(buf, pos, b'0' + (v % 10));
        };
        let push_hex = |buf: &mut [u8; 64], pos: &mut usize, mut v: u32, upper: bool| {
            let base = if upper { b'A' } else { b'a' };
            if v == 0 {
                push_byte(buf, pos, b'0');
                return;
            }
            let mut tmp = [0u8; 8];
            let mut idx = 0usize;
            while v > 0 {
                let n = (v & 0x0f) as u8;
                let ch = if n < 10 { b'0' + n } else { base + (n - 10) };
                if let Some(slot) = tmp.get_mut(idx) {
                    *slot = ch;
                    idx += 1;
                }
                v >>= 4;
            }
            while idx > 0 {
                idx -= 1;
                if let Some(&ch) = tmp.get(idx) {
                    push_byte(buf, pos, ch);
                }
            }
        };

        push(out, &mut pos, sample_entry);
        push_byte(out, &mut pos, b'.');
        match self.profile_space {
            1 => push_byte(out, &mut pos, b'A'),
            2 => push_byte(out, &mut pos, b'B'),
            3 => push_byte(out, &mut pos, b'C'),
            _ => {}
        }
        push_dec(out, &mut pos, self.profile_idc);
        push_byte(out, &mut pos, b'.');
        let rev = u32::from_be_bytes(self.profile_compatibility_flags).reverse_bits();
        push_hex(out, &mut pos, rev, false);
        push_byte(out, &mut pos, b'.');
        push_byte(out, &mut pos, if self.tier_flag { b'H' } else { b'L' });
        push_dec(out, &mut pos, self.level_idc);

        let mut keep = self.constraint_indicator_flags.len();
        while keep > 0
            && self
                .constraint_indicator_flags
                .get(keep - 1)
                .copied()
                .unwrap_or(0)
                == 0
        {
            keep -= 1;
        }
        for &b in self.constraint_indicator_flags.get(..keep).unwrap_or(&[]) {
            push_byte(out, &mut pos, b'.');
            push_hex(out, &mut pos, u32::from(b), true);
        }
        out.get(..pos)
            .and_then(|s| core::str::from_utf8(s).ok())
            .unwrap_or("hvc1.1.6.L90")
    }

    /// Allocates the RFC 6381 codec string (for example `hvc1.1.6.L90.90`).
    #[must_use]
    pub fn codec_string(&self, sample_entry: &[u8; 4]) -> String {
        let mut buf = [0u8; 64];
        String::from(self.format_codec_string(sample_entry, &mut buf))
    }
}

fn parse_ptl(
    r: &mut RbspBitReader<'_>,
    profile_present: bool,
    max_sub_layers_minus1: u8,
) -> Result<ProfileTierLevel, Error> {
    if max_sub_layers_minus1 > 6 {
        return Err(Error::InvalidFormat);
    }
    let mut ptl = ProfileTierLevel {
        profile_space: 0,
        tier_flag: false,
        profile_idc: 0,
        profile_compatibility_flags: [0; 4],
        constraint_indicator_flags: [0; 6],
        level_idc: 0,
    };
    if profile_present {
        ptl.profile_space = r.read_bits(2)? as u8;
        ptl.tier_flag = r.read_bit()?;
        ptl.profile_idc = r.read_bits(5)? as u8;
        let compat = r.read_bits(32)?;
        ptl.profile_compatibility_flags = compat.to_be_bytes();
        let hi = r.read_bits(16)? as u16;
        let lo = r.read_bits(32)?;
        let hi_b = hi.to_be_bytes();
        let lo_b = lo.to_be_bytes();
        ptl.constraint_indicator_flags = [hi_b[0], hi_b[1], lo_b[0], lo_b[1], lo_b[2], lo_b[3]];
    }
    ptl.level_idc = r.read_bits(8)? as u8;

    let mut sub_profile = [false; 6];
    let mut sub_level = [false; 6];
    for i in 0..usize::from(max_sub_layers_minus1) {
        if let Some(p) = sub_profile.get_mut(i) {
            *p = r.read_bit()?;
        }
        if let Some(l) = sub_level.get_mut(i) {
            *l = r.read_bit()?;
        }
    }
    if max_sub_layers_minus1 > 0 {
        for _ in max_sub_layers_minus1..8 {
            r.skip_bits(2)?;
        }
    }
    for i in 0..usize::from(max_sub_layers_minus1) {
        if sub_profile.get(i).copied().unwrap_or(false) {
            r.skip_bits(88)?;
        }
        if sub_level.get(i).copied().unwrap_or(false) {
            r.skip_bits(8)?;
        }
    }
    Ok(ptl)
}

/// Parsed HEVC Video Parameter Set summary (ITU-T H.265 section 7.3.2.1).
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct Vps {
    /// `vps_video_parameter_set_id` (`0..=15`).
    pub vps_id: u8,
    /// `vps_max_layers_minus1`.
    pub max_layers_minus1: u8,
    /// `vps_max_sub_layers_minus1` (`0..=6`).
    pub max_sub_layers_minus1: u8,
    /// `vps_temporal_id_nesting_flag`.
    pub temporal_id_nesting_flag: bool,
    /// General profile, tier and level.
    pub ptl: ProfileTierLevel,
}

/// Parses an HEVC VPS NAL unit (including its 2-byte NAL header).
pub fn parse_vps(nal: &[u8]) -> Result<Vps, Error> {
    let hdr = NalHeader::parse(nal)?;
    if hdr.unit_type != nal_type::VPS {
        return Err(Error::InvalidFormat);
    }
    let body = nal.get(2..).ok_or(Error::Truncated)?;
    let mut r = RbspBitReader::new(body);
    let vps_id = r.read_bits(4)? as u8;
    let _base_layer_internal = r.read_bit()?;
    let _base_layer_available = r.read_bit()?;
    let max_layers_minus1 = r.read_bits(6)? as u8;
    let max_sub_layers_minus1 = r.read_bits(3)? as u8;
    let temporal_id_nesting_flag = r.read_bit()?;
    let _reserved = r.read_bits(16)?;
    let ptl = parse_ptl(&mut r, true, max_sub_layers_minus1)?;
    Ok(Vps {
        vps_id,
        max_layers_minus1,
        max_sub_layers_minus1,
        temporal_id_nesting_flag,
        ptl,
    })
}

/// Parsed HEVC Sequence Parameter Set summary (ITU-T H.265 section 7.3.2.2).
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct Sps {
    /// Referenced `sps_video_parameter_set_id` (`0..=15`).
    pub vps_id: u8,
    /// `sps_seq_parameter_set_id` (`0..=15`).
    pub sps_id: u8,
    /// `sps_max_sub_layers_minus1` (`0..=6`).
    pub max_sub_layers_minus1: u8,
    /// `sps_temporal_id_nesting_flag`.
    pub temporal_id_nesting_flag: bool,
    /// General profile, tier and level.
    pub ptl: ProfileTierLevel,
    /// `chroma_format_idc` (`0..=3`).
    pub chroma_format_idc: u8,
    /// `separate_colour_plane_flag`.
    pub separate_colour_plane_flag: bool,
    /// `pic_width_in_luma_samples`.
    pub pic_width_in_luma_samples: u32,
    /// `pic_height_in_luma_samples`.
    pub pic_height_in_luma_samples: u32,
    /// `bit_depth_luma_minus8` (`0..=8`).
    pub bit_depth_luma_minus8: u8,
    /// `bit_depth_chroma_minus8` (`0..=8`).
    pub bit_depth_chroma_minus8: u8,
    conf_win_left: u32,
    conf_win_right: u32,
    conf_win_top: u32,
    conf_win_bottom: u32,
    num_units_in_tick: Option<u32>,
    time_scale: Option<u32>,
}

impl Sps {
    /// Cropped pixel `(width, height)` after conformance window cropping.
    pub fn pixel_dimensions(&self) -> Result<(u32, u32), Error> {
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
        let crop_x = self
            .conf_win_left
            .checked_add(self.conf_win_right)
            .and_then(|c| c.checked_mul(sub_w))
            .ok_or(Error::InvalidFormat)?;
        let crop_y = self
            .conf_win_top
            .checked_add(self.conf_win_bottom)
            .and_then(|c| c.checked_mul(sub_h))
            .ok_or(Error::InvalidFormat)?;
        let w = self
            .pic_width_in_luma_samples
            .checked_sub(crop_x)
            .ok_or(Error::InvalidFormat)?;
        let h = self
            .pic_height_in_luma_samples
            .checked_sub(crop_y)
            .ok_or(Error::InvalidFormat)?;
        if w == 0 || h == 0 {
            return Err(Error::InvalidFormat);
        }
        Ok((w, h))
    }

    /// VUI frame rate (`time_scale / num_units_in_tick`), when present and non-zero.
    #[must_use]
    pub fn fps(&self) -> Option<f64> {
        let units = self.num_units_in_tick?;
        let scale = self.time_scale?;
        if units == 0 || scale == 0 {
            return None;
        }
        Some(f64::from(scale) / f64::from(units))
    }

    /// Allocates the RFC 6381 codec string (for example `hvc1.1.6.L90.90`).
    #[must_use]
    pub fn codec_string(&self, sample_entry: &[u8; 4]) -> String {
        self.ptl.codec_string(sample_entry)
    }
}

fn skip_hevc_scaling_list(r: &mut RbspBitReader<'_>) -> Result<(), Error> {
    for size_id in 0..4usize {
        let step = if size_id == 3 { 3 } else { 1 };
        let mut matrix_id = 0usize;
        while matrix_id < 6 {
            let pred_flag = r.read_bit()?;
            if !pred_flag {
                let _delta = r.read_ue()?;
            } else {
                let coef_num = (1usize << (4 + (size_id << 1))).min(64);
                if size_id > 1 {
                    let _dc_coef = r.read_se()?;
                }
                for _ in 0..coef_num {
                    let _ = r.read_se()?;
                }
            }
            matrix_id += step;
        }
    }
    Ok(())
}

fn skip_st_ref_pic_set(
    r: &mut RbspBitReader<'_>,
    st_rps_idx: usize,
    num_delta_pocs: &mut [u16; 65],
) -> Result<(), Error> {
    let inter_pred = if st_rps_idx != 0 {
        r.read_bit()?
    } else {
        false
    };
    if inter_pred {
        let ref_idx = st_rps_idx - 1;
        let _delta_rps_sign = r.read_bit()?;
        let _abs_delta_rps_minus1 = r.read_ue()?;
        let ref_pocs = usize::from(*num_delta_pocs.get(ref_idx).ok_or(Error::LimitExceeded)?);
        let mut count = 0u16;
        for _ in 0..=ref_pocs {
            let used = r.read_bit()?;
            let use_delta = if !used { r.read_bit()? } else { false };
            if used || use_delta {
                count = count.saturating_add(1);
            }
        }
        if let Some(slot) = num_delta_pocs.get_mut(st_rps_idx) {
            *slot = count;
        }
    } else {
        let num_neg = r.read_ue()?;
        let num_pos = r.read_ue()?;
        if num_neg.saturating_add(num_pos) > 16 {
            return Err(Error::InvalidFormat);
        }
        for _ in 0..num_neg {
            let _ = r.read_ue()?;
            let _ = r.read_bit()?;
        }
        for _ in 0..num_pos {
            let _ = r.read_ue()?;
            let _ = r.read_bit()?;
        }
        if let Some(slot) = num_delta_pocs.get_mut(st_rps_idx) {
            *slot = (num_neg + num_pos) as u16;
        }
    }
    Ok(())
}

/// Parses an HEVC SPS NAL unit (including its 2-byte NAL header).
pub fn parse_sps(nal: &[u8]) -> Result<Sps, Error> {
    let hdr = NalHeader::parse(nal)?;
    if hdr.unit_type != nal_type::SPS {
        return Err(Error::InvalidFormat);
    }
    let body = nal.get(2..).ok_or(Error::Truncated)?;
    let mut r = RbspBitReader::new(body);
    let vps_id = r.read_bits(4)? as u8;
    let max_sub_layers_minus1 = r.read_bits(3)? as u8;
    let temporal_id_nesting_flag = r.read_bit()?;
    let ptl = parse_ptl(&mut r, true, max_sub_layers_minus1)?;
    let sps_id = r.read_ue()?;
    if sps_id > 15 {
        return Err(Error::InvalidFormat);
    }
    let chroma_format_idc = r.read_ue()?;
    if chroma_format_idc > 3 {
        return Err(Error::InvalidFormat);
    }
    let separate_colour_plane_flag = if chroma_format_idc == 3 {
        r.read_bit()?
    } else {
        false
    };
    let pic_width_in_luma_samples = r.read_ue()?;
    let pic_height_in_luma_samples = r.read_ue()?;
    let (conf_win_left, conf_win_right, conf_win_top, conf_win_bottom) = if r.read_bit()? {
        (r.read_ue()?, r.read_ue()?, r.read_ue()?, r.read_ue()?)
    } else {
        (0, 0, 0, 0)
    };
    let bit_depth_luma_minus8 = r.read_ue()?;
    let bit_depth_chroma_minus8 = r.read_ue()?;
    if bit_depth_luma_minus8 > 8 || bit_depth_chroma_minus8 > 8 {
        return Err(Error::InvalidFormat);
    }
    let log2_max_poc_lsb_minus4 = r.read_ue()?;
    if log2_max_poc_lsb_minus4 > 12 {
        return Err(Error::InvalidFormat);
    }
    let sub_layer_ordering = r.read_bit()?;
    let start_layer = if sub_layer_ordering {
        0
    } else {
        max_sub_layers_minus1
    };
    for _ in start_layer..=max_sub_layers_minus1 {
        let _ = r.read_ue()?;
        let _ = r.read_ue()?;
        let _ = r.read_ue()?;
    }
    for _ in 0..6 {
        let _ = r.read_ue()?;
    }
    let scaling_list_enabled = r.read_bit()?;
    if scaling_list_enabled && r.read_bit()? {
        skip_hevc_scaling_list(&mut r)?;
    }
    let _amp_enabled = r.read_bit()?;
    let _sao_enabled = r.read_bit()?;
    if r.read_bit()? {
        r.skip_bits(8)?;
        let _ = r.read_ue()?;
        let _ = r.read_ue()?;
        let _ = r.read_bit()?;
    }
    let num_short_term_ref_pic_sets = r.read_ue()? as usize;
    if num_short_term_ref_pic_sets > 64 {
        return Err(Error::LimitExceeded);
    }
    let mut num_delta_pocs = [0u16; 65];
    for idx in 0..num_short_term_ref_pic_sets {
        skip_st_ref_pic_set(&mut r, idx, &mut num_delta_pocs)?;
    }
    if r.read_bit()? {
        let num_lt = r.read_ue()?;
        if num_lt > 32 {
            return Err(Error::LimitExceeded);
        }
        let bits = usize::from(log2_max_poc_lsb_minus4 as u8) + 4;
        for _ in 0..num_lt {
            r.skip_bits(bits)?;
            let _ = r.read_bit()?;
        }
    }
    let _temporal_mvp = r.read_bit()?;
    let _strong_intra = r.read_bit()?;

    let (mut num_units_in_tick, mut time_scale) = (None, None);
    if r.read_bit()? {
        if r.read_bit()? {
            let aspect_idc = r.read_bits(8)?;
            if aspect_idc == 255 {
                r.skip_bits(32)?;
            }
        }
        if r.read_bit()? {
            let _ = r.read_bit()?;
        }
        if r.read_bit()? {
            r.skip_bits(4)?;
            if r.read_bit()? {
                r.skip_bits(24)?;
            }
        }
        if r.read_bit()? {
            let _ = r.read_ue()?;
            let _ = r.read_ue()?;
        }
        let _neutral = r.read_bit()?;
        let _field_seq = r.read_bit()?;
        let _frame_field = r.read_bit()?;
        if r.read_bit()? {
            let _ = r.read_ue()?;
            let _ = r.read_ue()?;
            let _ = r.read_ue()?;
            let _ = r.read_ue()?;
        }
        if r.read_bit()? {
            let units = r.read_bits(32)?;
            let scale = r.read_bits(32)?;
            num_units_in_tick = Some(units);
            time_scale = Some(scale);
        }
    }

    let sps = Sps {
        vps_id,
        sps_id: sps_id as u8,
        max_sub_layers_minus1,
        temporal_id_nesting_flag,
        ptl,
        chroma_format_idc: chroma_format_idc as u8,
        separate_colour_plane_flag,
        pic_width_in_luma_samples,
        pic_height_in_luma_samples,
        bit_depth_luma_minus8: bit_depth_luma_minus8 as u8,
        bit_depth_chroma_minus8: bit_depth_chroma_minus8 as u8,
        conf_win_left,
        conf_win_right,
        conf_win_top,
        conf_win_bottom,
        num_units_in_tick,
        time_scale,
    };
    let _ = sps.pixel_dimensions()?;
    Ok(sps)
}

/// Parsed HEVC Picture Parameter Set summary (ITU-T H.265 section 7.3.2.3).
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct Pps {
    /// `pps_pic_parameter_set_id` (`0..=63`).
    pub pps_id: u8,
    /// Referenced `pps_seq_parameter_set_id` (`0..=15`).
    pub sps_id: u8,
    /// `tiles_enabled_flag`.
    pub tiles_enabled_flag: bool,
}

/// Parses an HEVC PPS NAL unit (including its 2-byte NAL header).
pub fn parse_pps(nal: &[u8]) -> Result<Pps, Error> {
    let hdr = NalHeader::parse(nal)?;
    if hdr.unit_type != nal_type::PPS {
        return Err(Error::InvalidFormat);
    }
    let body = nal.get(2..).ok_or(Error::Truncated)?;
    let mut r = RbspBitReader::new(body);
    let pps_id = r.read_ue()?;
    if pps_id > 63 {
        return Err(Error::InvalidFormat);
    }
    let sps_id = r.read_ue()?;
    if sps_id > 15 {
        return Err(Error::InvalidFormat);
    }
    r.skip_bits(6)?; // dependent_slice_segments, output_flag_present, num_extra_slice_header_bits(3), sign_data_hiding
    let _cabac_init_present = r.read_bit()?;
    let l0 = r.read_ue()?;
    let l1 = r.read_ue()?;
    if l0 > 14 || l1 > 14 {
        return Err(Error::InvalidFormat);
    }
    let _init_qp_minus26 = r.read_se()?;
    let _constrained_intra = r.read_bit()?;
    let _transform_skip = r.read_bit()?;
    if r.read_bit()? {
        let _diff_cu_qp_delta_depth = r.read_ue()?;
    }
    let _cb_qp = r.read_se()?;
    let _cr_qp = r.read_se()?;
    let _slice_chroma_qp = r.read_bit()?;
    let _weighted_pred = r.read_bit()?;
    let _weighted_bipred = r.read_bit()?;
    let _transquant_bypass = r.read_bit()?;
    let tiles_enabled_flag = r.read_bit()?;
    Ok(Pps {
        pps_id: pps_id as u8,
        sps_id: sps_id as u8,
        tiles_enabled_flag,
    })
}

/// Zero-copy view of a parsed `HEVCDecoderConfigurationRecord` (`hvcC`).
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct HevcDecoderConfig<'a> {
    /// General profile, tier and level extracted from the 23-byte `hvcC` header.
    pub ptl: ProfileTierLevel,
    /// `chromaFormat` (`0..=3`).
    pub chroma_format_idc: u8,
    /// `bitDepthLumaMinus8` (`0..=7`).
    pub bit_depth_luma_minus8: u8,
    /// `bitDepthChromaMinus8` (`0..=7`).
    pub bit_depth_chroma_minus8: u8,
    /// NAL length prefix size in bytes (`1..=4`).
    pub nal_length_size: usize,
    /// First VPS NAL unit found in the `hvcC` arrays.
    pub vps: &'a [u8],
    /// First SPS NAL unit found in the `hvcC` arrays.
    pub sps: &'a [u8],
    /// First PPS NAL unit found in the `hvcC` arrays.
    pub pps: &'a [u8],
}

/// Parses a bounded `HEVCDecoderConfigurationRecord` (`hvcC`).
pub fn parse_hvcc(record: &[u8]) -> Result<HevcDecoderConfig<'_>, Error> {
    let Some((hdr, mut rest)) = record.split_first_chunk::<23>() else {
        return Err(Error::Truncated);
    };
    if hdr[0] != 1 {
        return Err(Error::InvalidFormat);
    }
    let ptl = ProfileTierLevel {
        profile_space: (hdr[1] >> 6) & 0x03,
        tier_flag: (hdr[1] & 0x20) != 0,
        profile_idc: hdr[1] & 0x1f,
        profile_compatibility_flags: [hdr[2], hdr[3], hdr[4], hdr[5]],
        constraint_indicator_flags: [hdr[6], hdr[7], hdr[8], hdr[9], hdr[10], hdr[11]],
        level_idc: hdr[12],
    };
    let chroma_format_idc = hdr[16] & 0x03;
    let bit_depth_luma_minus8 = hdr[17] & 0x07;
    let bit_depth_chroma_minus8 = hdr[18] & 0x07;
    let nal_length_size = usize::from(hdr[21] & 0x03) + 1;
    let num_arrays = usize::from(hdr[22]);
    if num_arrays > MAX_HVCC_ARRAYS {
        return Err(Error::LimitExceeded);
    }

    let mut first_vps: Option<&[u8]> = None;
    let mut first_sps: Option<&[u8]> = None;
    let mut first_pps: Option<&[u8]> = None;

    for _ in 0..num_arrays {
        let Some((arr_hdr, tail)) = rest.split_first_chunk::<3>() else {
            return Err(Error::Truncated);
        };
        rest = tail;
        let kind = arr_hdr[0] & 0x3f;
        let count = usize::from(u16::from_be_bytes([arr_hdr[1], arr_hdr[2]]));
        if count > MAX_HVCC_NALUS_PER_ARRAY {
            return Err(Error::LimitExceeded);
        }
        for _ in 0..count {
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
            rest = next;
            let nal_hdr = NalHeader::parse(nal)?;
            match kind {
                nal_type::VPS if nal_hdr.unit_type == nal_type::VPS => {
                    first_vps.get_or_insert(nal);
                }
                nal_type::SPS if nal_hdr.unit_type == nal_type::SPS => {
                    first_sps.get_or_insert(nal);
                }
                nal_type::PPS if nal_hdr.unit_type == nal_type::PPS => {
                    first_pps.get_or_insert(nal);
                }
                _ => {}
            }
        }
    }

    Ok(HevcDecoderConfig {
        ptl,
        chroma_format_idc,
        bit_depth_luma_minus8,
        bit_depth_chroma_minus8,
        nal_length_size,
        vps: first_vps.ok_or(Error::InvalidFormat)?,
        sps: first_sps.ok_or(Error::InvalidFormat)?,
        pps: first_pps.ok_or(Error::InvalidFormat)?,
    })
}

/// Exact encoded byte length of a single-VPS/single-SPS/single-PPS `hvcC` record.
pub fn hvcc_encoded_len(vps: &[u8], sps: &[u8], pps: &[u8]) -> Result<usize, Error> {
    if NalHeader::parse(vps)?.unit_type != nal_type::VPS
        || NalHeader::parse(sps)?.unit_type != nal_type::SPS
        || NalHeader::parse(pps)?.unit_type != nal_type::PPS
    {
        return Err(Error::InvalidFormat);
    }
    if vps.len() > usize::from(u16::MAX)
        || sps.len() > usize::from(u16::MAX)
        || pps.len() > usize::from(u16::MAX)
    {
        return Err(Error::InvalidFormat);
    }
    // 23-byte header + 3 * (3-byte array header + 2-byte length) + NAL payloads.
    Ok(23 + 15 + vps.len() + sps.len() + pps.len())
}

/// Writes an `HEVCDecoderConfigurationRecord` (`4`-byte length prefix) into `out`.
///
/// Set `array_completeness` to `true` for `hvc1` (out-of-band parameter sets)
/// and `false` for `hev1` (in-band permitted).
pub fn write_hvcc<'a>(
    vps: &[u8],
    sps: &[u8],
    pps: &[u8],
    array_completeness: bool,
    out: &'a mut [u8],
) -> Result<&'a [u8], Error> {
    let parsed_sps = parse_sps(sps)?;
    let need = hvcc_encoded_len(vps, sps, pps)?;
    if out.len() < need {
        return Err(Error::Capacity { required: need });
    }
    let Some(dst) = out.get_mut(..need) else {
        return Err(Error::Capacity { required: need });
    };
    let (hdr, rest) = dst
        .split_first_chunk_mut::<23>()
        .ok_or(Error::InvalidFormat)?;
    let ptl = parsed_sps.ptl;
    hdr[0] = 1;
    hdr[1] = ((ptl.profile_space & 0x03) << 6)
        | if ptl.tier_flag { 0x20 } else { 0 }
        | (ptl.profile_idc & 0x1f);
    hdr[2..6].copy_from_slice(&ptl.profile_compatibility_flags);
    hdr[6..12].copy_from_slice(&ptl.constraint_indicator_flags);
    hdr[12] = ptl.level_idc;
    hdr[13] = 0xf0;
    hdr[14] = 0x00;
    hdr[15] = 0xfc;
    hdr[16] = 0xfc | (parsed_sps.chroma_format_idc & 0x03);
    hdr[17] = 0xf8 | (parsed_sps.bit_depth_luma_minus8 & 0x07);
    hdr[18] = 0xf8 | (parsed_sps.bit_depth_chroma_minus8 & 0x07);
    hdr[19] = 0x00;
    hdr[20] = 0x00;
    hdr[21] = (((parsed_sps.max_sub_layers_minus1 + 1) & 0x07) << 3)
        | (if parsed_sps.temporal_id_nesting_flag {
            1 << 2
        } else {
            0
        })
        | 0x03; // constantFrameRate=0, lengthSizeMinusOne=3
    hdr[22] = 3;

    let complete = if array_completeness { 0x80u8 } else { 0x00u8 };
    let mut cursor = rest;
    for (kind, nal) in [
        (nal_type::VPS, vps),
        (nal_type::SPS, sps),
        (nal_type::PPS, pps),
    ] {
        let (arr_hdr, tail) = cursor
            .split_first_chunk_mut::<5>()
            .ok_or(Error::InvalidFormat)?;
        *arr_hdr = [
            complete | kind,
            0,
            1,
            (nal.len() >> 8) as u8,
            nal.len() as u8,
        ];
        let (nal_dst, next) = tail.split_at_mut(nal.len());
        nal_dst.copy_from_slice(nal);
        cursor = next;
    }
    Ok(dst)
}

/// Checks whether a complete length-prefixed buffer consists solely of
/// 4-byte-prefixed HEVC slices (`0..=31`) and SEI (`39..=40`) NAL units.
#[must_use]
pub fn is_direct_hvcc(mut data: &[u8], length_size: usize) -> Option<bool> {
    if length_size != 4 {
        return None;
    }
    let mut irap = false;
    let mut vcl = false;
    for _ in 0..32 {
        let (prefix, rest) = data.split_first_chunk::<4>()?;
        let len = u32::from_be_bytes(*prefix) as usize;
        if !(2..=MAX_NAL_BYTES).contains(&len) {
            return None;
        }
        let (nal, tail) = rest.split_at_checked(len)?;
        let hdr = NalHeader::parse(nal).ok()?;
        if hdr.is_vcl() {
            vcl = true;
            if hdr.is_irap() {
                irap = true;
            }
        } else if hdr.unit_type != nal_type::PREFIX_SEI && hdr.unit_type != nal_type::SUFFIX_SEI {
            return None;
        }
        if tail.is_empty() {
            return vcl.then_some(irap);
        }
        data = tail;
    }
    None
}

/// Iterates valid HEVC NAL units from an Annex-B buffer.
#[inline]
pub fn iter_annexb_nals<'a>(buf: &'a [u8]) -> impl Iterator<Item = (NalHeader, &'a [u8])> + 'a {
    AnnexBNals::new(buf).filter_map(|nal| {
        if nal.len() > MAX_NAL_BYTES {
            return None;
        }
        let hdr = NalHeader::parse(nal).ok()?;
        Some((hdr, nal))
    })
}

/// Iterates valid HEVC NAL units from a length-prefixed buffer (`length_size` `1..=4`).
#[inline]
pub fn iter_length_prefixed_nals<'a>(
    buf: &'a [u8],
    length_size: usize,
) -> impl Iterator<Item = (NalHeader, &'a [u8])> + 'a {
    LengthPrefixedNals::new(buf, length_size).filter_map(|nal| {
        let hdr = NalHeader::parse(nal).ok()?;
        Some((hdr, nal))
    })
}
