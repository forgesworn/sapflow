//! MPEG-4 Audio / AAC headers: ADTS frame iteration and `AudioSpecificConfig`.

use super::Error;

/// Standard MPEG-4 sampling frequencies indexed by `sampling_frequency_index` (`0..=12`).
pub const SAMPLE_RATES: [u32; 13] = [
    96_000, 88_200, 64_000, 48_000, 44_100, 32_000, 24_000, 22_050, 16_000, 12_000, 11_025, 8_000,
    7_350,
];

/// Fixed sample count per AAC-LC raw data block.
pub const AAC_FRAME_SAMPLES: u32 = 1024;

/// AAC stream configuration parsed from an ADTS header or `AudioSpecificConfig`.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct AacConfig {
    /// MPEG-4 Audio Object Type (`2` = AAC-LC).
    pub object_type: u8,
    /// Sampling frequency table index (`0..=12`).
    pub sample_rate_index: u8,
    /// Sample rate in Hz.
    pub sample_rate: u32,
    /// MPEG-4 channel configuration (`1` = mono, `2` = stereo).
    pub channels: u8,
}

impl AacConfig {
    /// Constructs the canonical two-byte `AudioSpecificConfig`.
    #[must_use]
    pub const fn audio_specific_config(self) -> [u8; 2] {
        let v = ((self.object_type as u16) << 11)
            | ((self.sample_rate_index as u16) << 7)
            | ((self.channels as u16) << 3);
        v.to_be_bytes()
    }

    /// Parses a two-byte `AudioSpecificConfig`. Rejects escaped object types (`0` or `31`),
    /// explicit frequencies (`sample_rate_index >= 13`) and channel configuration `0`.
    pub fn from_audio_specific_config(asc: &[u8]) -> Result<Self, Error> {
        let [a, b, ..] = *asc else {
            return Err(Error::Truncated);
        };
        let object_type = a >> 3;
        let sample_rate_index = ((a & 0x07) << 1) | (b >> 7);
        let channels = (b >> 3) & 0x0f;
        if object_type == 0 || object_type == 31 || channels == 0 {
            return Err(Error::Unsupported);
        }
        let Some(&sample_rate) = SAMPLE_RATES.get(usize::from(sample_rate_index)) else {
            return Err(Error::Unsupported);
        };
        Ok(Self {
            object_type,
            sample_rate_index,
            sample_rate,
            channels,
        })
    }

    /// Writes the RFC 6381 codec string (for example `mp4a.40.2`) into `out`.
    pub fn format_codec_string(self, out: &mut [u8; 10]) -> &str {
        out[..8].copy_from_slice(b"mp4a.40.");
        if self.object_type >= 10 {
            out[8] = b'0' + (self.object_type / 10);
            out[9] = b'0' + (self.object_type % 10);
            core::str::from_utf8(out).unwrap_or("mp4a.40.2")
        } else {
            out[8] = b'0' + self.object_type;
            core::str::from_utf8(&out[..9]).unwrap_or("mp4a.40.2")
        }
    }

    /// Allocates the RFC 6381 codec string (for example `mp4a.40.2`).
    #[must_use]
    pub fn codec_string(self) -> String {
        let mut buf = [0u8; 10];
        String::from(self.format_codec_string(&mut buf))
    }
}

/// Parsed ADTS fixed + variable header.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct AdtsHeader {
    /// Decoded AAC configuration from the ADTS fixed header.
    pub config: AacConfig,
    /// ADTS header length in bytes (`7` when CRC absent, `9` when present).
    pub header_len: usize,
    /// Total ADTS frame length including header and payload.
    pub frame_len: usize,
    /// Whether MPEG-2/4 protection absent bit is clear (2-byte CRC follows).
    pub has_crc: bool,
    /// Number of raw AAC data blocks in this ADTS frame (`1..=4`).
    pub raw_data_blocks: u8,
}

/// Parses one ADTS header from the start of `data`.
pub fn parse_adts_header(data: &[u8]) -> Result<AdtsHeader, Error> {
    let Some((fixed, _)) = data.split_first_chunk::<7>() else {
        return Err(Error::Truncated);
    };
    if fixed[0] != 0xff || (fixed[1] & 0xf6) != 0xf0 {
        return Err(Error::InvalidFormat);
    }
    let crc_absent = (fixed[1] & 0x01) != 0;
    let header_len = if crc_absent { 7 } else { 9 };
    let profile_minus_1 = (fixed[2] >> 6) & 0x03;
    let object_type = profile_minus_1 + 1;
    let sample_rate_index = (fixed[2] >> 2) & 0x0f;
    let Some(&sample_rate) = SAMPLE_RATES.get(usize::from(sample_rate_index)) else {
        return Err(Error::Unsupported);
    };
    let channels = ((fixed[2] & 0x01) << 2) | (fixed[3] >> 6);
    let frame_len = (usize::from(fixed[3] & 0x03) << 11)
        | (usize::from(fixed[4]) << 3)
        | usize::from(fixed[5] >> 5);
    if frame_len < header_len {
        return Err(Error::InvalidFormat);
    }
    if data.len() < frame_len {
        return Err(Error::Truncated);
    }
    let raw_data_blocks = (fixed[6] & 0x03) + 1;
    Ok(AdtsHeader {
        config: AacConfig {
            object_type,
            sample_rate_index,
            sample_rate,
            channels,
        },
        header_len,
        frame_len,
        has_crc: !crc_absent,
        raw_data_blocks,
    })
}

/// Zero-copy iterator over complete ADTS frames in a buffer.
///
/// Matches Sapflow's live ingest rule: stops cleanly on a malformed or
/// truncated frame or any frame with `raw_data_blocks != 1`.
#[derive(Debug, Clone, Copy)]
pub struct AdtsFrames<'a> {
    buf: &'a [u8],
    truncated: bool,
}

impl<'a> AdtsFrames<'a> {
    /// Starts iterating over `buf`.
    #[must_use]
    pub const fn new(buf: &'a [u8]) -> Self {
        Self {
            buf,
            truncated: false,
        }
    }

    /// Remaining unconsumed bytes after iteration stops.
    #[must_use]
    pub const fn remaining(&self) -> &'a [u8] {
        self.buf
    }

    /// Whether iteration stopped due to a syntax error or incomplete trailing frame.
    #[must_use]
    pub const fn stopped_on_error(&self) -> bool {
        self.truncated || !self.buf.is_empty()
    }
}

impl<'a> Iterator for AdtsFrames<'a> {
    type Item = (AdtsHeader, &'a [u8]);

    #[inline]
    fn next(&mut self) -> Option<Self::Item> {
        if self.buf.is_empty() {
            return None;
        }
        let Ok(header) = parse_adts_header(self.buf) else {
            self.truncated = true;
            return None;
        };
        if header.raw_data_blocks != 1 {
            self.truncated = true;
            return None;
        }
        let Some((frame, rest)) = self.buf.split_at_checked(header.frame_len) else {
            self.truncated = true;
            return None;
        };
        let Some(payload) = frame.get(header.header_len..) else {
            self.truncated = true;
            return None;
        };
        self.buf = rest;
        Some((header, payload))
    }
}

/// Writes a 7-byte ADTS header (CRC absent, 1 raw data block) for `payload_len`.
pub fn write_adts_header(
    config: AacConfig,
    payload_len: usize,
    out: &mut [u8; 7],
) -> Result<(), Error> {
    if !(1..=4).contains(&config.object_type)
        || config.sample_rate_index > 12
        || config.channels > 7
    {
        return Err(Error::Unsupported);
    }
    let total_len = payload_len.checked_add(7).ok_or(Error::LimitExceeded)?;
    if total_len > 0x1fff {
        return Err(Error::LimitExceeded);
    }
    let profile = (config.object_type - 1) & 0x03;
    let len = total_len as u16;
    out[0] = 0xff;
    out[1] = 0xf1;
    out[2] =
        (profile << 6) | ((config.sample_rate_index & 0x0f) << 2) | ((config.channels >> 2) & 0x01);
    out[3] = ((config.channels & 0x03) << 6) | ((len >> 11) as u8 & 0x03);
    out[4] = (len >> 3) as u8;
    out[5] = (((len & 0x07) as u8) << 5) | 0x1f;
    out[6] = 0xfc;
    Ok(())
}
