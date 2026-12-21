//! ISO/IEC 13818-1 PES header parser and writer with exact `header_data_length` stuffing accounting.

use super::ts::Timestamp;
use super::{ParseError, WriteError};

/// 8-bit PES `stream_id`.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
pub struct StreamId(u8);

impl StreamId {
    /// Default MPEG-1/2/4/ADTS-AAC audio stream ID (`0xc0`).
    pub const AUDIO_MAIN: Self = Self(0xc0);
    /// Default H.264/HEVC video stream ID (`0xe0`).
    pub const VIDEO_MAIN: Self = Self(0xe0);
    /// `private_stream_1` (`0xbd`), used for Opus and AC-3 in MPEG-TS.
    pub const PRIVATE_1: Self = Self(0xbd);

    /// Wraps a raw 8-bit stream ID.
    #[must_use]
    pub const fn new(raw: u8) -> Self {
        Self(raw)
    }

    /// Returns the raw byte value.
    #[must_use]
    pub const fn as_u8(self) -> u8 {
        self.0
    }

    /// True for MPEG audio stream IDs (`0xc0..=0xdf`).
    #[must_use]
    pub const fn is_audio(self) -> bool {
        matches!(self.0, 0xc0..=0xdf)
    }

    /// True for MPEG/AVC/HEVC video stream IDs (`0xe0..=0xef`).
    #[must_use]
    pub const fn is_video(self) -> bool {
        matches!(self.0, 0xe0..=0xef)
    }

    /// True for `private_stream_1` (`0xbd`).
    #[must_use]
    pub const fn is_private_1(self) -> bool {
        self.0 == 0xbd
    }

    /// True when H.222.0 Table 2-21 places an optional PES header after `pes_packet_length`.
    #[must_use]
    pub const fn has_optional_header(self) -> bool {
        !matches!(
            self.0,
            0xbc | 0xbe | 0xbf | 0xf0 | 0xf1 | 0xf2 | 0xf8 | 0xff
        )
    }
}

/// Decoded PES header metadata.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct PesHeader {
    /// 8-bit stream identifier.
    pub stream_id: StreamId,
    /// `PES_priority` flag.
    pub priority: bool,
    /// `data_alignment_indicator` flag.
    pub data_alignment_indicator: bool,
    /// `copyright` flag.
    pub copyright: bool,
    /// `original_or_copy` flag.
    pub original_or_copy: bool,
    /// Optional 33-bit 90 kHz Presentation Time Stamp.
    pub pts: Option<Timestamp>,
    /// Optional 33-bit 90 kHz Decoding Time Stamp.
    pub dts: Option<Timestamp>,
    /// Optional 42-bit Elementary Stream Clock Reference (`base * 300 + ext`).
    pub escr: Option<u64>,
    /// Raw `PES_header_data_length` byte when optional header is present (including stuffing).
    pub header_data_length: u8,
}

impl PesHeader {
    /// Returns the number of wire bytes required to encode this PES header.
    #[must_use]
    pub const fn encoded_len(&self) -> usize {
        if !self.stream_id.has_optional_header() {
            return 6;
        }
        let min_optional = self.min_header_data_len();
        let data_len = if (self.header_data_length as usize) > min_optional {
            self.header_data_length as usize
        } else {
            min_optional
        };
        9 + data_len
    }

    /// Returns the minimum `PES_header_data_length` needed for the active timestamp fields.
    #[must_use]
    pub const fn min_header_data_len(&self) -> usize {
        if !self.stream_id.has_optional_header() {
            return 0;
        }
        let pts_bytes = if self.pts.is_some() || self.dts.is_some() {
            5
        } else {
            0
        };
        let dts_bytes = if self.dts.is_some() { 5 } else { 0 };
        let escr_bytes = if self.escr.is_some() { 6 } else { 0 };
        pts_bytes + dts_bytes + escr_bytes
    }

    /// Parses a PES start packet payload (`PUSI = 1`) zero-copy.
    pub fn parse(data: &[u8]) -> Result<ParsedPesStart<'_>, ParseError> {
        let Some((prefix, rest)) = data.split_first_chunk::<6>() else {
            return Err(ParseError::Truncated);
        };
        if prefix[0] != 0x00 || prefix[1] != 0x00 || prefix[2] != 0x01 {
            return Err(ParseError::InvalidPesHeader);
        }
        let stream_id = StreamId(prefix[3]);
        let pes_packet_len = u16::from_be_bytes([prefix[4], prefix[5]]);

        if !stream_id.has_optional_header() {
            if pes_packet_len != 0 && rest.len() > usize::from(pes_packet_len) {
                return Err(ParseError::PesLengthMismatch);
            }
            let expected_payload = (pes_packet_len != 0).then_some(usize::from(pes_packet_len));
            return Ok(ParsedPesStart {
                header: Self {
                    stream_id,
                    priority: false,
                    data_alignment_indicator: false,
                    copyright: false,
                    original_or_copy: false,
                    pts: None,
                    dts: None,
                    escr: None,
                    header_data_length: 0,
                },
                expected_payload,
                payload: rest,
            });
        }

        let Some((opt, after_opt)) = rest.split_first_chunk::<3>() else {
            return Err(ParseError::Truncated);
        };
        if (opt[0] & 0xc0) != 0x80 {
            return Err(ParseError::InvalidPesHeader);
        }
        let priority = (opt[0] & 0x08) != 0;
        let data_alignment_indicator = (opt[0] & 0x04) != 0;
        let copyright = (opt[0] & 0x02) != 0;
        let original_or_copy = (opt[0] & 0x01) != 0;

        let pts_dts_flags = (opt[1] >> 6) & 0x03;
        if pts_dts_flags == 0x01 {
            return Err(ParseError::InvalidPesHeader);
        }
        let escr_flag = (opt[1] & 0x20) != 0;
        let es_rate_flag = (opt[1] & 0x10) != 0;
        let dsm_trick_flag = (opt[1] & 0x08) != 0;
        let additional_copy_flag = (opt[1] & 0x04) != 0;
        let crc_flag = (opt[1] & 0x02) != 0;
        let extension_flag = (opt[1] & 0x01) != 0;
        let header_data_length = opt[2];

        let hdl = usize::from(header_data_length);
        let Some((mut cursor, payload)) = after_opt.split_at_checked(hdl) else {
            return Err(ParseError::Truncated);
        };

        // Ensure pes_packet_len can cover the 3-byte flags header + header_data_length.
        let total_optional_header = 3 + hdl;
        let expected_payload = if pes_packet_len != 0 {
            let Some(payload_len) = usize::from(pes_packet_len).checked_sub(total_optional_header)
            else {
                return Err(ParseError::PesLengthMismatch);
            };
            if payload.len() > payload_len {
                return Err(ParseError::PesLengthMismatch);
            }
            Some(payload_len)
        } else {
            None
        };

        let (pts, dts) = match pts_dts_flags {
            0b00 => (None, None),
            0b10 => {
                let Some((bytes, next)) = cursor.split_first_chunk::<5>() else {
                    return Err(ParseError::InvalidPesHeader);
                };
                cursor = next;
                (Some(parse_pts_dts(*bytes, 0x02)?), None)
            }
            0b11 => {
                let Some((pts_bytes, after_pts)) = cursor.split_first_chunk::<5>() else {
                    return Err(ParseError::InvalidPesHeader);
                };
                let Some((dts_bytes, next)) = after_pts.split_first_chunk::<5>() else {
                    return Err(ParseError::InvalidPesHeader);
                };
                cursor = next;
                (
                    Some(parse_pts_dts(*pts_bytes, 0x03)?),
                    Some(parse_pts_dts(*dts_bytes, 0x01)?),
                )
            }
            _ => return Err(ParseError::InvalidPesHeader),
        };

        let escr = if escr_flag {
            let Some((escr_bytes, next)) = cursor.split_first_chunk::<6>() else {
                return Err(ParseError::InvalidPesHeader);
            };
            cursor = next;
            Some(parse_escr(*escr_bytes)?)
        } else {
            None
        };

        if es_rate_flag {
            let Some((_, next)) = cursor.split_first_chunk::<3>() else {
                return Err(ParseError::InvalidPesHeader);
            };
            cursor = next;
        }
        if dsm_trick_flag {
            let Some((_, next)) = cursor.split_first() else {
                return Err(ParseError::InvalidPesHeader);
            };
            cursor = next;
        }
        if additional_copy_flag {
            let Some((_, next)) = cursor.split_first() else {
                return Err(ParseError::InvalidPesHeader);
            };
            cursor = next;
        }
        if crc_flag {
            let Some((_, next)) = cursor.split_first_chunk::<2>() else {
                return Err(ParseError::InvalidPesHeader);
            };
            cursor = next;
        }
        if extension_flag {
            let Some((&ext_flags, mut next)) = cursor.split_first() else {
                return Err(ParseError::InvalidPesHeader);
            };
            if (ext_flags & 0x80) != 0 {
                let Some((_, after)) = next.split_first_chunk::<16>() else {
                    return Err(ParseError::InvalidPesHeader);
                };
                next = after;
            }
            if (ext_flags & 0x40) != 0 {
                let Some((&len, after)) = next.split_first() else {
                    return Err(ParseError::InvalidPesHeader);
                };
                let Some((_, after_pack)) = after.split_at_checked(usize::from(len)) else {
                    return Err(ParseError::InvalidPesHeader);
                };
                next = after_pack;
            }
            if (ext_flags & 0x20) != 0 {
                let Some((_, after)) = next.split_first_chunk::<2>() else {
                    return Err(ParseError::InvalidPesHeader);
                };
                next = after;
            }
            if (ext_flags & 0x10) != 0 {
                let Some((_, after)) = next.split_first_chunk::<2>() else {
                    return Err(ParseError::InvalidPesHeader);
                };
                next = after;
            }
            if (ext_flags & 0x01) != 0 {
                let Some((&ext2, after)) = next.split_first() else {
                    return Err(ParseError::InvalidPesHeader);
                };
                let ext2_len = usize::from(ext2 & 0x7f);
                let Some((_, after_ext2)) = after.split_at_checked(ext2_len) else {
                    return Err(ParseError::InvalidPesHeader);
                };
                next = after_ext2;
            }
            let _ = next;
        }

        Ok(ParsedPesStart {
            header: Self {
                stream_id,
                priority,
                data_alignment_indicator,
                copyright,
                original_or_copy,
                pts,
                dts,
                escr,
                header_data_length,
            },
            expected_payload,
            payload,
        })
    }

    /// Writes the PES header into `out`, returning the number of bytes written.
    pub fn write_into(&self, pes_packet_len: u16, out: &mut [u8]) -> Result<usize, WriteError> {
        let len_bytes = pes_packet_len.to_be_bytes();
        if !self.stream_id.has_optional_header() {
            let Some((dst, _)) = out.split_first_chunk_mut::<6>() else {
                return Err(WriteError::CapacityExceeded);
            };
            *dst = [
                0x00,
                0x00,
                0x01,
                self.stream_id.as_u8(),
                len_bytes[0],
                len_bytes[1],
            ];
            return Ok(6);
        }

        if self.dts.is_some() && self.pts.is_none() {
            return Err(WriteError::InvalidField);
        }
        let min_data = self.min_header_data_len();
        let data_len = if (self.header_data_length as usize) > min_data {
            self.header_data_length as usize
        } else {
            min_data
        };
        let total = 9 + data_len;
        let Some((dst, _)) = out.split_at_mut_checked(total) else {
            return Err(WriteError::CapacityExceeded);
        };
        let pts_dts_flags = match (self.pts, self.dts) {
            (Some(_), Some(_)) => 0x03u8,
            (Some(_), None) => 0x02u8,
            (None, None) => 0x00u8,
            (None, Some(_)) => return Err(WriteError::InvalidField),
        };
        let escr_flag = u8::from(self.escr.is_some());
        let Some((fixed, mut cursor)) = dst.split_first_chunk_mut::<9>() else {
            return Err(WriteError::CapacityExceeded);
        };
        *fixed = [
            0x00,
            0x00,
            0x01,
            self.stream_id.as_u8(),
            len_bytes[0],
            len_bytes[1],
            0x80 | (u8::from(self.priority) << 3)
                | (u8::from(self.data_alignment_indicator) << 2)
                | (u8::from(self.copyright) << 1)
                | u8::from(self.original_or_copy),
            (pts_dts_flags << 6) | (escr_flag << 5),
            data_len as u8,
        ];
        if let Some(pts) = self.pts {
            let tag = if self.dts.is_some() { 0x03 } else { 0x02 };
            let Some((slot, next)) = cursor.split_first_chunk_mut::<5>() else {
                return Err(WriteError::CapacityExceeded);
            };
            *slot = encode_pts_dts(pts, tag);
            cursor = next;
        }
        if let Some(dts) = self.dts {
            let Some((slot, next)) = cursor.split_first_chunk_mut::<5>() else {
                return Err(WriteError::CapacityExceeded);
            };
            *slot = encode_pts_dts(dts, 0x01);
            cursor = next;
        }
        if let Some(escr) = self.escr {
            if escr > (Timestamp::MAX * 300 + 299) {
                return Err(WriteError::InvalidField);
            }
            let Some((slot, next)) = cursor.split_first_chunk_mut::<6>() else {
                return Err(WriteError::CapacityExceeded);
            };
            *slot = encode_escr(escr);
            cursor = next;
        }
        cursor.fill(0xff);
        Ok(total)
    }
}

/// Zero-copy result of parsing a PES start packet payload.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct ParsedPesStart<'a> {
    /// Decoded PES header metadata.
    pub header: PesHeader,
    /// `Some(n)` for bounded PES packets (`pes_packet_len != 0`), `None` for unbounded video.
    pub expected_payload: Option<usize>,
    /// Elementary stream bytes carried inside this PES start packet.
    pub payload: &'a [u8],
}

const fn parse_pts_dts(b: [u8; 5], expected_prefix: u8) -> Result<Timestamp, ParseError> {
    if (b[0] >> 4) != expected_prefix
        || (b[0] & 0x01) == 0
        || (b[2] & 0x01) == 0
        || (b[4] & 0x01) == 0
    {
        return Err(ParseError::InvalidPesHeader);
    }
    let val = (((b[0] >> 1) & 0x07) as u64) << 30
        | ((b[1] as u64) << 22)
        | (((b[2] >> 1) as u64) << 15)
        | ((b[3] as u64) << 7)
        | ((b[4] >> 1) as u64);
    Ok(Timestamp::from_wrapped(val))
}

const fn encode_pts_dts(ts: Timestamp, tag: u8) -> [u8; 5] {
    let v = ts.as_u64();
    [
        (tag << 4) | (((v >> 29) as u8) & 0x0e) | 0x01,
        (v >> 22) as u8,
        (((v >> 14) as u8) & 0xfe) | 0x01,
        (v >> 7) as u8,
        (((v << 1) as u8) & 0xfe) | 0x01,
    ]
}

const fn parse_escr(b: [u8; 6]) -> Result<u64, ParseError> {
    if (b[0] & 0x04) == 0 || (b[2] & 0x04) == 0 || (b[4] & 0x04) == 0 || (b[5] & 0x01) == 0 {
        return Err(ParseError::InvalidPesHeader);
    }
    let base = (((b[0] >> 3) & 0x07) as u64) << 30
        | (((b[0] & 0x03) as u64) << 28)
        | ((b[1] as u64) << 20)
        | (((b[2] >> 3) as u64) << 15)
        | (((b[2] & 0x03) as u64) << 13)
        | ((b[3] as u64) << 5)
        | ((b[4] >> 3) as u64);
    let ext = (((b[4] & 0x03) as u64) << 7) | ((b[5] >> 1) as u64);
    if ext >= 300 {
        return Err(ParseError::InvalidTimestamp);
    }
    Ok(base * 300 + ext)
}

const fn encode_escr(escr: u64) -> [u8; 6] {
    let base = (escr / 300) & Timestamp::MAX;
    let ext = escr % 300;
    [
        0xc0 | (((base >> 27) as u8) & 0x38) | 0x04 | (((base >> 28) as u8) & 0x03),
        (base >> 20) as u8,
        (((base >> 12) as u8) & 0xf8) | 0x04 | (((base >> 13) as u8) & 0x03),
        (base >> 5) as u8,
        (((base as u8) & 0x1f) << 3) | 0x04 | (((ext >> 7) as u8) & 0x03),
        (((ext as u8) & 0x7f) << 1) | 0x01,
    ]
}
