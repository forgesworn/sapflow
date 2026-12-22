//! AV1 OBU framing, Sequence Header parsing, keyframe inspection, `av1C` and RFC 6381 strings.

use super::Error;
use super::bits::BitReader;

/// Maximum OBUs scanned inside a single temporal unit (`MAX_OBUS_PER_TU`).
pub const MAX_OBUS_PER_TU: usize = 64;
/// Maximum payload bytes of a single OBU (`4 MiB`).
pub const MAX_OBU_BYTES: usize = 4 * 1024 * 1024;

/// AV1 OBU type constants (AV1 section 6.2.2).
pub mod obu_type {
    /// Sequence Header OBU (`1`).
    pub const SEQUENCE_HEADER: u8 = 1;
    /// Temporal Delimiter OBU (`2`).
    pub const TEMPORAL_DELIMITER: u8 = 2;
    /// Frame Header OBU (`3`).
    pub const FRAME_HEADER: u8 = 3;
    /// Tile Group OBU (`4`).
    pub const TILE_GROUP: u8 = 4;
    /// Metadata OBU (`5`).
    pub const METADATA: u8 = 5;
    /// Frame OBU (`6`).
    pub const FRAME: u8 = 6;
    /// Redundant Frame Header OBU (`7`).
    pub const REDUNDANT_FRAME_HEADER: u8 = 7;
    /// Padding OBU (`15`).
    pub const PADDING: u8 = 15;
}

/// Reads an AV1 unsigned LEB128 integer (up to 8 bytes, value `<= u32::MAX` per AV1 section 4.10.5).
pub fn read_leb128(buf: &[u8]) -> Result<(u32, usize), Error> {
    let mut value = 0u64;
    for i in 0..8usize {
        let Some(&b) = buf.get(i) else {
            return Err(Error::Truncated);
        };
        value |= u64::from(b & 0x7f) << (i * 7);
        if (b & 0x80) == 0 {
            let val = u32::try_from(value).map_err(|_| Error::InvalidFormat)?;
            return Ok((val, i + 1));
        }
    }
    Err(Error::InvalidFormat)
}

/// Parsed AV1 OBU header (`1` or `2` bytes).
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct ObuHeader {
    /// 4-bit `obu_type` (`0..=15`).
    pub obu_type: u8,
    /// `obu_extension_flag`.
    pub extension_flag: bool,
    /// `obu_has_size_field`.
    pub has_size_field: bool,
    /// `temporal_id` (`0..=7`, `0` when extension header is absent).
    pub temporal_id: u8,
    /// `spatial_id` (`0..=3`, `0` when extension header is absent).
    pub spatial_id: u8,
    /// Header byte length (`1` or `2`).
    pub header_len: usize,
}

impl ObuHeader {
    /// Parses the OBU header at the start of `data`.
    pub fn parse(data: &[u8]) -> Result<Self, Error> {
        let Some(&first) = data.first() else {
            return Err(Error::Truncated);
        };
        if (first & 0x80) != 0 {
            return Err(Error::InvalidFormat);
        }
        let obu_type = (first >> 3) & 0x0f;
        let extension_flag = (first & 0x04) != 0;
        let has_size_field = (first & 0x02) != 0;
        let (temporal_id, spatial_id, header_len) = if extension_flag {
            let Some(&ext) = data.get(1) else {
                return Err(Error::Truncated);
            };
            ((ext >> 5) & 0x07, (ext >> 3) & 0x03, 2usize)
        } else {
            (0, 0, 1usize)
        };
        Ok(Self {
            obu_type,
            extension_flag,
            has_size_field,
            temporal_id,
            spatial_id,
            header_len,
        })
    }
}

/// Zero-copy view of one OBU inside a temporal unit.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct Obu<'a> {
    /// Parsed header.
    pub header: ObuHeader,
    /// Complete raw OBU bytes (header, optional LEB128 size, and payload).
    pub raw: &'a [u8],
    /// Payload slice after the OBU header and optional LEB128 size field.
    pub payload: &'a [u8],
}

/// Zero-copy iterator over OBUs inside a low-overhead bitstream (sized OBUs).
///
/// Stops if an unsized OBU lacks trailing EOF length, exceeds `MAX_OBU_BYTES`,
/// exceeds `MAX_OBUS_PER_TU`, or is truncated. Check [`Obus::had_error`] afterwards.
#[derive(Debug, Clone, Copy)]
pub struct Obus<'a> {
    buf: &'a [u8],
    count: usize,
    error: bool,
}

impl<'a> Obus<'a> {
    /// Creates an OBU iterator over `buf`.
    #[must_use]
    pub const fn new(buf: &'a [u8]) -> Self {
        Self {
            buf,
            count: 0,
            error: false,
        }
    }

    /// Whether iteration stopped due to malformed OBU syntax, truncation or bounds.
    #[must_use]
    pub const fn had_error(&self) -> bool {
        self.error || !self.buf.is_empty()
    }
}

impl<'a> Iterator for Obus<'a> {
    type Item = Obu<'a>;

    fn next(&mut self) -> Option<Self::Item> {
        if self.buf.is_empty() {
            return None;
        }
        if self.count >= MAX_OBUS_PER_TU {
            self.error = true;
            return None;
        }
        let Ok(header) = ObuHeader::parse(self.buf) else {
            self.error = true;
            return None;
        };
        let after_hdr = self.buf.get(header.header_len..)?;
        let (total_len, payload_offset) = if header.has_size_field {
            let Ok((size, leb_len)) = read_leb128(after_hdr) else {
                self.error = true;
                return None;
            };
            let size = size as usize;
            if size > MAX_OBU_BYTES {
                self.error = true;
                return None;
            }
            let payload_off = header.header_len + leb_len;
            let Some(total) = payload_off.checked_add(size) else {
                self.error = true;
                return None;
            };
            (total, payload_off)
        } else {
            if self.buf.len() > MAX_OBU_BYTES {
                self.error = true;
                return None;
            }
            (self.buf.len(), header.header_len)
        };
        let Some((raw, rest)) = self.buf.split_at_checked(total_len) else {
            self.error = true;
            return None;
        };
        let Some(payload) = raw.get(payload_offset..) else {
            self.error = true;
            return None;
        };
        self.count += 1;
        self.buf = rest;
        Some(Obu {
            header,
            raw,
            payload,
        })
    }
}

/// Parsed AV1 Sequence Header OBU summary (AV1 sections 5.5.1 and 5.5.2).
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct SequenceHeader {
    /// `seq_profile` (`0..=7`).
    pub seq_profile: u8,
    /// `seq_level_idx[0]` (`0..=31`).
    pub seq_level_idx_0: u8,
    /// `seq_tier[0]`.
    pub seq_tier_0: bool,
    /// `reduced_still_picture_header`.
    pub reduced_still_picture_header: bool,
    /// `frame_id_numbers_present_flag`.
    pub frame_id_numbers_present_flag: bool,
    /// `decoder_model_info_present_flag`.
    pub decoder_model_info_present_flag: bool,
    /// `buffer_delay_length_minus_1` (when `decoder_model_info_present_flag`).
    pub buffer_delay_length_minus_1: u8,
    /// `max_frame_width_minus_1 + 1`.
    pub width: u32,
    /// `max_frame_height_minus_1 + 1`.
    pub height: u32,
    /// Output bit depth (`8`, `10` or `12`).
    pub bit_depth: u8,
    /// `high_bitdepth` flag for `av1C`.
    pub high_bitdepth: bool,
    /// `twelve_bit` flag for `av1C`.
    pub twelve_bit: bool,
    /// `mono_chrome`.
    pub monochrome: bool,
    /// `subsampling_x`.
    pub chroma_subsampling_x: bool,
    /// `subsampling_y`.
    pub chroma_subsampling_y: bool,
    /// `chroma_sample_position` (`0..=3`).
    pub chroma_sample_position: u8,
    /// `color_primaries`.
    pub color_primaries: u8,
    /// `transfer_characteristics`.
    pub transfer_characteristics: u8,
    /// `matrix_coefficients`.
    pub matrix_coefficients: u8,
    /// `color_range`.
    pub color_range: bool,
    /// `film_grain_params_present`.
    pub film_grain_params_present: bool,
}

impl SequenceHeader {
    /// Formats the RFC 6381 codec string (for example `av01.0.00M.08`) into `out`.
    pub fn format_codec_string<'a>(&self, out: &'a mut [u8; 16]) -> &'a str {
        let lvl = self.seq_level_idx_0;
        let tier = if self.seq_tier_0 && lvl > 7 {
            b'H'
        } else {
            b'M'
        };
        out[..5].copy_from_slice(b"av01.");
        out[5] = b'0' + (self.seq_profile & 0x07);
        out[6] = b'.';
        out[7] = b'0' + (lvl / 10);
        out[8] = b'0' + (lvl % 10);
        out[9] = tier;
        out[10] = b'.';
        out[11] = b'0' + (self.bit_depth / 10);
        out[12] = b'0' + (self.bit_depth % 10);
        out.get(..13)
            .and_then(|s| core::str::from_utf8(s).ok())
            .unwrap_or("av01.0.00M.08")
    }

    /// Allocates the RFC 6381 codec string (for example `av01.0.00M.08`).
    #[must_use]
    pub fn codec_string(&self) -> String {
        let mut buf = [0u8; 16];
        String::from(self.format_codec_string(&mut buf))
    }
}

/// Parses an AV1 `OBU_SEQUENCE_HEADER` payload (excluding the OBU header and size).
pub fn parse_sequence_header(payload: &[u8]) -> Result<SequenceHeader, Error> {
    let mut r = BitReader::new(payload);
    let seq_profile = r.read_bits(3)? as u8;
    if seq_profile > 2 {
        return Err(Error::Unsupported);
    }
    let _still_picture = r.read_bit()?;
    let reduced_still_picture_header = r.read_bit()?;

    let mut decoder_model_info_present_flag = false;
    let mut buffer_delay_length_minus_1 = 0u8;
    let mut frame_id_numbers_present_flag = false;
    let seq_level_idx_0: u8;
    let mut seq_tier_0 = false;

    if reduced_still_picture_header {
        seq_level_idx_0 = r.read_bits(5)? as u8;
    } else {
        let timing_info_present_flag = r.read_bit()?;
        if timing_info_present_flag {
            r.skip_bits(64)?; // num_units_in_display_tick(32) + time_scale(32)
            if r.read_bit()? {
                let _ = r.read_uvlc()?;
            }
            decoder_model_info_present_flag = r.read_bit()?;
            if decoder_model_info_present_flag {
                buffer_delay_length_minus_1 = r.read_bits(5)? as u8;
                r.skip_bits(32)?; // num_units_in_decoding_tick
                r.skip_bits(10)?; // 5 + 5 bits
            }
        }
        let initial_display_delay_present = r.read_bit()?;
        let operating_points_cnt_minus_1 = r.read_bits(5)? as u8;
        let mut first_level = 0u8;
        let mut first_tier = false;
        for i in 0..=operating_points_cnt_minus_1 {
            r.skip_bits(12)?; // operating_point_idc
            let lvl = r.read_bits(5)? as u8;
            let tier = if lvl > 7 { r.read_bit()? } else { false };
            if i == 0 {
                first_level = lvl;
                first_tier = tier;
            }
            if decoder_model_info_present_flag && r.read_bit()? {
                let bits = (usize::from(buffer_delay_length_minus_1) + 1) * 2 + 1;
                r.skip_bits(bits)?;
            }
            if initial_display_delay_present && r.read_bit()? {
                r.skip_bits(4)?;
            }
        }
        seq_level_idx_0 = first_level;
        seq_tier_0 = first_tier;
    }

    let frame_width_bits_minus_1 = r.read_bits(4)? as u8 + 1;
    let frame_height_bits_minus_1 = r.read_bits(4)? as u8 + 1;
    let width = r
        .read_bits(frame_width_bits_minus_1)?
        .checked_add(1)
        .ok_or(Error::InvalidFormat)?;
    let height = r
        .read_bits(frame_height_bits_minus_1)?
        .checked_add(1)
        .ok_or(Error::InvalidFormat)?;

    if !reduced_still_picture_header {
        frame_id_numbers_present_flag = r.read_bit()?;
        if frame_id_numbers_present_flag {
            r.skip_bits(7)?; // delta_frame_id_length_minus_2(4) + additional_frame_id_length_minus_1(3)
        }
    }
    let _use_128x128_superblock = r.read_bit()?;
    let _enable_filter_intra = r.read_bit()?;
    let _enable_intra_edge_filter = r.read_bit()?;
    if !reduced_still_picture_header {
        r.skip_bits(4)?; // interintra, masked_compound, warped_motion, dual_filter
        let enable_order_hint = r.read_bit()?;
        if enable_order_hint {
            r.skip_bits(2)?;
        }
        let seq_choose_screen_content_tools = r.read_bit()?;
        let seq_force_screen_content_tools = if seq_choose_screen_content_tools {
            2u32
        } else {
            u32::from(r.read_bit()?)
        };
        if seq_force_screen_content_tools > 0 && !r.read_bit()? {
            let _ = r.read_bit()?;
        }
        if enable_order_hint {
            r.skip_bits(3)?;
        }
    }
    r.skip_bits(3)?; // enable_superres, enable_cdef, enable_restoration

    // color_config() (AV1 section 5.5.2)
    let high_bitdepth = r.read_bit()?;
    let (bit_depth, twelve_bit) = if seq_profile == 2 && high_bitdepth {
        let tb = r.read_bit()?;
        (if tb { 12 } else { 10 }, tb)
    } else {
        (if high_bitdepth { 10 } else { 8 }, false)
    };
    let monochrome = if seq_profile == 1 {
        false
    } else {
        r.read_bit()?
    };
    let (color_primaries, transfer_characteristics, matrix_coefficients) = if r.read_bit()? {
        (
            r.read_bits(8)? as u8,
            r.read_bits(8)? as u8,
            r.read_bits(8)? as u8,
        )
    } else {
        (2, 2, 2)
    };
    let (color_range, chroma_subsampling_x, chroma_subsampling_y, chroma_sample_position) =
        if monochrome {
            (r.read_bit()?, true, true, 0u8)
        } else if color_primaries == 1 && transfer_characteristics == 13 && matrix_coefficients == 0
        {
            (true, false, false, 0u8)
        } else {
            let cr = r.read_bit()?;
            let (sx, sy) = match seq_profile {
                0 => (true, true),
                1 => (false, false),
                _ => {
                    if bit_depth == 12 {
                        let sx = r.read_bit()?;
                        let sy = if sx { r.read_bit()? } else { false };
                        (sx, sy)
                    } else {
                        (true, false)
                    }
                }
            };
            let csp = if sx && sy { r.read_bits(2)? as u8 } else { 0 };
            (cr, sx, sy, csp)
        };
    if !monochrome {
        let _separate_uv_delta_q = r.read_bit()?;
    }
    let film_grain_params_present = r.read_bit()?;

    Ok(SequenceHeader {
        seq_profile,
        seq_level_idx_0,
        seq_tier_0,
        reduced_still_picture_header,
        frame_id_numbers_present_flag,
        decoder_model_info_present_flag,
        buffer_delay_length_minus_1,
        width,
        height,
        bit_depth,
        high_bitdepth,
        twelve_bit,
        monochrome,
        chroma_subsampling_x,
        chroma_subsampling_y,
        chroma_sample_position,
        color_primaries,
        transfer_characteristics,
        matrix_coefficients,
        color_range,
        film_grain_params_present,
    })
}

/// Checks whether an `OBU_FRAME_HEADER` or `OBU_FRAME` payload represents a shown
/// AV1 `KEY_FRAME` suitable as a sync sample.
pub fn is_keyframe_frame_header(payload: &[u8], seq: &SequenceHeader) -> Result<bool, Error> {
    if seq.reduced_still_picture_header {
        return Ok(true);
    }
    let mut r = BitReader::new(payload);
    let show_existing_frame = r.read_bit()?;
    if show_existing_frame {
        return Ok(false);
    }
    let frame_type = r.read_bits(2)?;
    let show_frame = r.read_bit()?;
    Ok(frame_type == 0 && show_frame)
}

/// Summary extracted from one AV1 temporal unit (`Obus`).
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct TemporalUnitInfo<'a> {
    /// Sequence Header parsed from an embedded `OBU_SEQUENCE_HEADER`, if present.
    pub sequence_header: Option<SequenceHeader>,
    /// Raw OBU bytes (header + optional size + payload) of the embedded Sequence Header.
    pub sequence_header_obu: Option<&'a [u8]>,
    /// Whether the temporal unit contains at least one coded Frame or Frame Header.
    pub has_frame: bool,
    /// Whether the temporal unit is a sync sample (`KEY_FRAME` with `show_frame`).
    pub keyframe: bool,
}

/// Inspects all OBUs in a temporal unit using `known_seq` (or any Sequence Header
/// embedded inside `data`) to locate sequence headers and detect sync keyframes.
pub fn inspect_temporal_unit<'a>(
    data: &'a [u8],
    known_seq: Option<&SequenceHeader>,
) -> Result<TemporalUnitInfo<'a>, Error> {
    let mut info = TemporalUnitInfo {
        sequence_header: None,
        sequence_header_obu: None,
        has_frame: false,
        keyframe: false,
    };
    let mut active_seq = known_seq.copied();
    let mut iter = Obus::new(data);
    for obu in &mut iter {
        match obu.header.obu_type {
            obu_type::SEQUENCE_HEADER => {
                let parsed = parse_sequence_header(obu.payload)?;
                active_seq = Some(parsed);
                if info.sequence_header.is_none() {
                    info.sequence_header = Some(parsed);
                    info.sequence_header_obu = Some(obu.raw);
                }
            }
            obu_type::FRAME | obu_type::FRAME_HEADER => {
                info.has_frame = true;
                if let Some(seq) = active_seq.as_ref()
                    && is_keyframe_frame_header(obu.payload, seq)?
                {
                    info.keyframe = true;
                }
            }
            _ => {}
        }
    }
    if iter.had_error() {
        return Err(Error::InvalidFormat);
    }
    Ok(info)
}

/// Zero-copy view of an `AV1CodecConfigurationRecord` (`av1C`).
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct Av1DecoderConfig<'a> {
    /// Parsed `SequenceHeader` from `configOBUs`.
    pub sequence_header: SequenceHeader,
    /// Raw `SequenceHeader` OBU bytes (`header + size + payload`) inside `configOBUs`.
    pub sequence_header_obu: &'a [u8],
    /// Raw `configOBUs` slice following the 4-byte `av1C` header.
    pub config_obus: &'a [u8],
}

/// Parses an `AV1CodecConfigurationRecord` (`av1C`) per AV1 ISOBMFF section 2.3.3.
pub fn parse_av1c(record: &[u8]) -> Result<Av1DecoderConfig<'_>, Error> {
    let Some((hdr, config_obus)) = record.split_first_chunk::<4>() else {
        return Err(Error::Truncated);
    };
    // marker = 1, version = 1 -> 0x81
    if hdr[0] != 0x81 {
        return Err(Error::InvalidFormat);
    }
    let mut seq_hdr: Option<(SequenceHeader, &[u8])> = None;
    let mut iter = Obus::new(config_obus);
    for obu in &mut iter {
        if obu.header.obu_type == obu_type::SEQUENCE_HEADER && seq_hdr.is_none() {
            seq_hdr = Some((parse_sequence_header(obu.payload)?, obu.raw));
        }
    }
    if iter.had_error() {
        return Err(Error::InvalidFormat);
    }
    let (sequence_header, sequence_header_obu) = seq_hdr.ok_or(Error::InvalidFormat)?;
    Ok(Av1DecoderConfig {
        sequence_header,
        sequence_header_obu,
        config_obus,
    })
}

/// Exact encoded length of an `av1C` box payload for `sequence_header_obu`.
pub fn av1c_encoded_len(sequence_header_obu: &[u8]) -> Result<usize, Error> {
    if sequence_header_obu.is_empty() || sequence_header_obu.len() > usize::from(u16::MAX) {
        return Err(Error::InvalidFormat);
    }
    let mut iter = Obus::new(sequence_header_obu);
    let obu = iter.next().ok_or(Error::InvalidFormat)?;
    if iter.next().is_some() || iter.had_error() || obu.header.obu_type != obu_type::SEQUENCE_HEADER
    {
        return Err(Error::InvalidFormat);
    }
    Ok(4 + sequence_header_obu.len())
}

/// Writes an `AV1CodecConfigurationRecord` (`av1C`) into `out`.
pub fn write_av1c<'a>(
    seq: &SequenceHeader,
    sequence_header_obu: &[u8],
    out: &'a mut [u8],
) -> Result<&'a [u8], Error> {
    let need = av1c_encoded_len(sequence_header_obu)?;
    if out.len() < need {
        return Err(Error::Capacity { required: need });
    }
    let Some(dst) = out.get_mut(..need) else {
        return Err(Error::Capacity { required: need });
    };
    let (hdr, body) = dst
        .split_first_chunk_mut::<4>()
        .ok_or(Error::InvalidFormat)?;
    let tier = u8::from(seq.seq_tier_0 && seq.seq_level_idx_0 > 7);
    hdr[0] = 0x81;
    hdr[1] = ((seq.seq_profile & 0x07) << 5) | (seq.seq_level_idx_0 & 0x1f);
    hdr[2] = (tier << 7)
        | (u8::from(seq.high_bitdepth) << 6)
        | (u8::from(seq.twelve_bit) << 5)
        | (u8::from(seq.monochrome) << 4)
        | (u8::from(seq.chroma_subsampling_x) << 3)
        | (u8::from(seq.chroma_subsampling_y) << 2)
        | (seq.chroma_sample_position & 0x03);
    hdr[3] = 0; // initial_presentation_delay_present=0
    body.copy_from_slice(sequence_header_obu);
    Ok(dst)
}

/// Strips `OBU_TEMPORAL_DELIMITER` (`2`) OBUs from an AV1 temporal unit to
/// form a compliant AV1-ISOBMFF sample (AV1 ISOBMFF section 2.4).
pub fn strip_temporal_delimiters(data: &[u8]) -> Result<Vec<u8>, Error> {
    let mut keep_len = 0usize;
    let mut iter = Obus::new(data);
    for obu in &mut iter {
        if obu.header.obu_type != obu_type::TEMPORAL_DELIMITER {
            keep_len = keep_len.saturating_add(obu.raw.len());
        }
    }
    if iter.had_error() {
        return Err(Error::InvalidFormat);
    }
    let mut out = Vec::new();
    out.try_reserve_exact(keep_len)
        .map_err(|_| Error::Allocation)?;
    for obu in Obus::new(data) {
        if obu.header.obu_type != obu_type::TEMPORAL_DELIMITER {
            out.extend_from_slice(obu.raw);
        }
    }
    Ok(out)
}
