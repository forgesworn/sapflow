//! Opus framing, TOC duration inspection, `OpusHead`/`dOps` headers and
//! ETSI TS 103 428 MPEG-TS Opus access-unit headers.

use super::Error;

/// Fixed 48 kHz Opus clock used across RFC 6716, RFC 7587, RFC 7845 and ISOBMFF.
pub const OPUS_SAMPLE_RATE: u32 = 48_000;

/// Longest valid Opus packet duration in 48 kHz samples (`120 ms`).
pub const OPUS_MAX_PACKET_SAMPLES: u32 = 5_760;

/// Maximum encoded bytes in a single Opus frame (RFC 6716 section 3.4, R2).
pub const OPUS_MAX_FRAME_BYTES: usize = 1_275;

/// Parsed Opus packet TOC summary (RFC 6716 sections 3.1 and 3.2).
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct OpusPacket {
    /// TOC stereo flag.
    pub stereo: bool,
    /// Number of frames inside this packet (`1..=48`).
    pub frames: u8,
    /// Duration of each frame in 48 kHz samples (`120..=2880`).
    pub frame_samples: u32,
}

impl OpusPacket {
    /// Returns the total duration in 48 kHz samples (`<= 5760`).
    #[must_use]
    pub const fn samples(self) -> u32 {
        (self.frames as u32) * self.frame_samples
    }
}

/// Frame duration in 48 kHz samples for a 5-bit TOC configuration (`0..=31`).
#[must_use]
pub const fn toc_frame_samples(config: u8) -> u32 {
    match config & 0x1f {
        0..=11 => match config & 0x03 {
            0 => 480,
            1 => 960,
            2 => 1920,
            _ => 2880,
        },
        12..=15 => match config & 0x01 {
            0 => 480,
            _ => 960,
        },
        c => match c & 0x03 {
            0 => 120,
            1 => 240,
            2 => 480,
            _ => 960,
        },
    }
}

#[inline]
fn opus_frame_length(buf: &[u8]) -> Result<(usize, usize), Error> {
    let first = usize::from(*buf.first().ok_or(Error::Truncated)?);
    if first < 252 {
        return Ok((first, 1));
    }
    let second = usize::from(*buf.get(1).ok_or(Error::Truncated)?);
    Ok((4 * second + first, 2))
}

/// Validates an Opus packet against RFC 6716 section 3.4 rules R1..R7 and
/// extracts its duration and frame count without decoding audio samples.
pub fn parse_opus_packet(packet: &[u8]) -> Result<OpusPacket, Error> {
    let (&toc, rest) = packet.split_first().ok_or(Error::InvalidFormat)?;
    let frame_samples = toc_frame_samples(toc >> 3);
    let frames = match toc & 0x03 {
        0 => {
            if rest.len() > OPUS_MAX_FRAME_BYTES {
                return Err(Error::InvalidFormat);
            }
            1
        }
        1 => {
            if !rest.len().is_multiple_of(2) || rest.len() / 2 > OPUS_MAX_FRAME_BYTES {
                return Err(Error::InvalidFormat);
            }
            2
        }
        2 => {
            let (first, used) = opus_frame_length(rest)?;
            let remaining = rest.len() - used;
            if first > remaining
                || first > OPUS_MAX_FRAME_BYTES
                || remaining - first > OPUS_MAX_FRAME_BYTES
            {
                return Err(Error::InvalidFormat);
            }
            2
        }
        _ => {
            let (&count, mut rest) = rest.split_first().ok_or(Error::Truncated)?;
            let vbr = (count & 0x80) != 0;
            let frames = count & 0x3f;
            if frames == 0 || u32::from(frames) * frame_samples > OPUS_MAX_PACKET_SAMPLES {
                return Err(Error::InvalidFormat);
            }
            let mut padding = 0usize;
            if (count & 0x40) != 0 {
                loop {
                    let (&p, tail) = rest.split_first().ok_or(Error::Truncated)?;
                    rest = tail;
                    if p == 255 {
                        padding = padding.saturating_add(254);
                    } else {
                        padding = padding.saturating_add(usize::from(p));
                        break;
                    }
                    if padding > rest.len() {
                        return Err(Error::InvalidFormat);
                    }
                }
            }
            let body_len = rest
                .len()
                .checked_sub(padding)
                .ok_or(Error::InvalidFormat)?;
            let body = rest.get(..body_len).ok_or(Error::InvalidFormat)?;
            let frames_usize = usize::from(frames);
            if vbr {
                let (mut at, mut coded) = (0usize, 0usize);
                for _ in 1..frames {
                    let tail = body.get(at..).ok_or(Error::InvalidFormat)?;
                    let (len, used) = opus_frame_length(tail)?;
                    if len > OPUS_MAX_FRAME_BYTES {
                        return Err(Error::InvalidFormat);
                    }
                    at += used;
                    coded = coded.saturating_add(len);
                }
                let data = body.len().checked_sub(at).ok_or(Error::InvalidFormat)?;
                if coded > data || data - coded > OPUS_MAX_FRAME_BYTES {
                    return Err(Error::InvalidFormat);
                }
            } else if !body.len().is_multiple_of(frames_usize)
                || body.len() / frames_usize > OPUS_MAX_FRAME_BYTES
            {
                return Err(Error::InvalidFormat);
            }
            frames
        }
    };
    Ok(OpusPacket {
        stereo: (toc & 0x04) != 0,
        frames,
        frame_samples,
    })
}

/// Opus Identification Header (`OpusHead`, RFC 7845 section 5.1) for channel mapping family 0.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct OpusHead {
    /// Output channel count (`1..=255`, typically `1` or `2`).
    pub channels: u8,
    /// Decoder pre-skip in 48 kHz samples.
    pub pre_skip: u16,
    /// Original input sample rate in Hz (informational).
    pub input_sample_rate: u32,
    /// Output gain in Q7.8 dB.
    pub output_gain: i16,
    /// Channel mapping family (`0` for mono/stereo RTP/live).
    pub channel_mapping_family: u8,
}

/// Parses an RFC 7845 `OpusHead` (`Opus` Enhanced RTMP / Ogg sequence start).
pub fn parse_opus_head(data: &[u8]) -> Result<OpusHead, Error> {
    let Some((hdr, _rest)) = data.split_first_chunk::<19>() else {
        return Err(Error::Truncated);
    };
    if &hdr[..8] != b"OpusHead" {
        return Err(Error::InvalidFormat);
    }
    let version = hdr[8];
    if version != 1 {
        return Err(Error::Unsupported);
    }
    let channels = hdr[9];
    if channels == 0 {
        return Err(Error::InvalidFormat);
    }
    let pre_skip = u16::from_le_bytes([hdr[10], hdr[11]]);
    let input_sample_rate = u32::from_le_bytes([hdr[12], hdr[13], hdr[14], hdr[15]]);
    let output_gain = i16::from_le_bytes([hdr[16], hdr[17]]);
    let channel_mapping_family = hdr[18];
    Ok(OpusHead {
        channels,
        pre_skip,
        input_sample_rate,
        output_gain,
        channel_mapping_family,
    })
}

/// Writes an 19-byte RFC 7845 mapping-family-0 `OpusHead` into `out`.
pub fn write_opus_head(head: OpusHead, out: &mut [u8; 19]) -> Result<(), Error> {
    if head.channels == 0 || head.channel_mapping_family != 0 {
        return Err(Error::Unsupported);
    }
    out[..8].copy_from_slice(b"OpusHead");
    out[8] = 1;
    out[9] = head.channels;
    out[10..12].copy_from_slice(&head.pre_skip.to_le_bytes());
    out[12..16].copy_from_slice(&head.input_sample_rate.to_le_bytes());
    out[16..18].copy_from_slice(&head.output_gain.to_le_bytes());
    out[18] = 0;
    Ok(())
}

/// ISO BMFF `OpusSpecificBox` (`dOps`, big-endian header).
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct OpusDops {
    /// Output channel count (`1..=255`).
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

impl From<OpusHead> for OpusDops {
    fn from(h: OpusHead) -> Self {
        Self {
            channels: h.channels,
            pre_skip: h.pre_skip,
            input_sample_rate: h.input_sample_rate,
            output_gain: h.output_gain,
            channel_mapping_family: h.channel_mapping_family,
        }
    }
}

impl From<OpusDops> for OpusHead {
    fn from(d: OpusDops) -> Self {
        Self {
            channels: d.channels,
            pre_skip: d.pre_skip,
            input_sample_rate: d.input_sample_rate,
            output_gain: d.output_gain,
            channel_mapping_family: d.channel_mapping_family,
        }
    }
}

/// Parses an ISO BMFF `dOps` box payload (`Version` 0).
pub fn parse_dops(data: &[u8]) -> Result<OpusDops, Error> {
    let Some((hdr, _rest)) = data.split_first_chunk::<11>() else {
        return Err(Error::Truncated);
    };
    if hdr[0] != 0 {
        return Err(Error::Unsupported);
    }
    let channels = hdr[1];
    if channels == 0 {
        return Err(Error::InvalidFormat);
    }
    let pre_skip = u16::from_be_bytes([hdr[2], hdr[3]]);
    let input_sample_rate = u32::from_be_bytes([hdr[4], hdr[5], hdr[6], hdr[7]]);
    let output_gain = i16::from_be_bytes([hdr[8], hdr[9]]);
    let channel_mapping_family = hdr[10];
    Ok(OpusDops {
        channels,
        pre_skip,
        input_sample_rate,
        output_gain,
        channel_mapping_family,
    })
}

/// Writes an 11-byte ISO BMFF mapping-family-0 `dOps` payload into `out`.
pub fn write_dops(dops: OpusDops, out: &mut [u8; 11]) -> Result<(), Error> {
    if dops.channels == 0 || dops.channel_mapping_family != 0 {
        return Err(Error::Unsupported);
    }
    out[0] = 0;
    out[1] = dops.channels;
    out[2..4].copy_from_slice(&dops.pre_skip.to_be_bytes());
    out[4..8].copy_from_slice(&dops.input_sample_rate.to_be_bytes());
    out[8..10].copy_from_slice(&dops.output_gain.to_be_bytes());
    out[10] = 0;
    Ok(())
}

/// Extracts mono or stereo channel configuration from an MPEG-TS PMT extension
/// descriptor (`descriptor_tag == 0x7f`, `ext_tag == 0x80` per ETSI TS 103 428).
#[must_use]
pub fn parse_opus_ts_descriptor(descriptors: &[u8]) -> Option<u8> {
    let mut rest = descriptors;
    while let Some((&tag, after_tag)) = rest.split_first() {
        let &len = after_tag.first()?;
        let after_len = after_tag.get(1..)?;
        let (body, next) = after_len.split_at_checked(usize::from(len))?;
        if tag == 0x7f
            && let [0x80, channel_cfg, ..] = body
        {
            let channel_cfg = *channel_cfg;
            if (1..=2).contains(&channel_cfg) {
                return Some(channel_cfg);
            }
        }
        rest = next;
    }
    None
}

/// Zero-copy iterator over Opus access units inside an MPEG-TS PES payload
/// formatted per ETSI TS 103 428 (`opus_access_unit()`).
#[derive(Debug, Clone, Copy)]
pub struct OpusTsAus<'a> {
    buf: &'a [u8],
    error: bool,
}

impl<'a> OpusTsAus<'a> {
    /// Creates an iterator over `pes_payload`.
    #[must_use]
    pub const fn new(pes_payload: &'a [u8]) -> Self {
        Self {
            buf: pes_payload,
            error: false,
        }
    }

    /// Whether iteration terminated early because of malformed framing or truncation.
    #[must_use]
    pub const fn had_error(&self) -> bool {
        self.error || !self.buf.is_empty()
    }
}

impl<'a> Iterator for OpusTsAus<'a> {
    type Item = &'a [u8];

    fn next(&mut self) -> Option<Self::Item> {
        if self.buf.is_empty() {
            return None;
        }
        // Parse 2-byte prefix: 11-bit sync (0x3ff), start_trim(1), end_trim(1), ctrl_ext(1), reserved(2).
        let Some((hdr, mut rest)) = self.buf.split_first_chunk::<2>() else {
            self.error = true;
            return None;
        };
        let sync = (u16::from(hdr[0]) << 3) | (u16::from(hdr[1]) >> 5);
        if sync != 0x3ff {
            self.error = true;
            return None;
        }
        let start_trim_flag = (hdr[1] & 0x10) != 0;
        let end_trim_flag = (hdr[1] & 0x08) != 0;
        let control_extension_flag = (hdr[1] & 0x04) != 0;

        // Read `au_size`: sequence of 0xff bytes followed by final < 255 byte.
        let mut au_size = 0usize;
        loop {
            let Some((&b, tail)) = rest.split_first() else {
                self.error = true;
                return None;
            };
            rest = tail;
            au_size = au_size.saturating_add(usize::from(b));
            if au_size > 16 * 1024 {
                self.error = true;
                return None;
            }
            if b != 0xff {
                break;
            }
        }
        if start_trim_flag {
            let Some((_, tail)) = rest.split_first_chunk::<2>() else {
                self.error = true;
                return None;
            };
            rest = tail;
        }
        if end_trim_flag {
            let Some((_, tail)) = rest.split_first_chunk::<2>() else {
                self.error = true;
                return None;
            };
            rest = tail;
        }
        if control_extension_flag {
            let Some((&ext_len, tail)) = rest.split_first() else {
                self.error = true;
                return None;
            };
            let Some((_, after_ext)) = tail.split_at_checked(usize::from(ext_len)) else {
                self.error = true;
                return None;
            };
            rest = after_ext;
        }
        let Some((au, tail)) = rest.split_at_checked(au_size) else {
            self.error = true;
            return None;
        };
        self.buf = tail;
        Some(au)
    }
}
