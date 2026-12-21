//! Zero-copy ISO/IEC 13818-1 PAT and PMT parsers and stream-type classification.

use super::ParseError;
use super::crc::crc32_mpeg2;
use super::ts::Pid;

/// Maximum PSI section size (`3` header bytes + `1021` `section_length` bytes).
pub const MAX_PSI_SECTION_LEN: usize = 1024;

/// Recognised elementary stream codec/container type in a PMT.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
#[non_exhaustive]
pub enum StreamType {
    /// ISO/IEC 11172-2 MPEG-1 video (`0x01`).
    Mpeg1Video,
    /// ISO/IEC 13818-2 MPEG-2 video (`0x02`).
    Mpeg2Video,
    /// ISO/IEC 13818-7 ADTS AAC audio (`0x0f`).
    AdtsAac,
    /// ISO/IEC 14496-2 MPEG-4 part 2 video (`0x10`).
    Mpeg4Video,
    /// ISO/IEC 14496-3 LATM AAC audio (`0x11`).
    LatmAac,
    /// ITU-T H.264 / AVC video (`0x1b`).
    H264,
    /// ITU-T H.265 / HEVC video (`0x24`).
    Hevc,
    /// Opus in MPEG-TS private data (`0x06` + `Opus` registration descriptor `0x05`).
    Opus,
    /// AV1 in MPEG-TS (`0x06` or `0x15` with `AV01` registration descriptor `0x05`).
    Av1,
    /// Unclassified PES private data (`0x06`).
    PrivateData,
    /// Any other ITU-T H.222.0 `stream_type` byte.
    Other(u8),
}

impl StreamType {
    /// Classifies an H.222.0 `stream_type` byte using the stream's PMT descriptors.
    #[must_use]
    pub fn classify(raw: u8, descriptors: &[u8]) -> Self {
        match raw {
            0x01 => Self::Mpeg1Video,
            0x02 => Self::Mpeg2Video,
            0x0f => Self::AdtsAac,
            0x10 => Self::Mpeg4Video,
            0x11 => Self::LatmAac,
            0x1b => Self::H264,
            0x24 => Self::Hevc,
            0x06 | 0x15 => classify_described(raw, descriptors),
            other => Self::Other(other),
        }
    }

    /// Returns the wire `stream_type` code used in PMT descriptors.
    #[must_use]
    pub const fn raw_code(self) -> u8 {
        match self {
            Self::Mpeg1Video => 0x01,
            Self::Mpeg2Video => 0x02,
            Self::AdtsAac => 0x0f,
            Self::Mpeg4Video => 0x10,
            Self::LatmAac => 0x11,
            Self::H264 => 0x1b,
            Self::Hevc => 0x24,
            Self::Opus | Self::Av1 | Self::PrivateData => 0x06,
            Self::Other(code) => code,
        }
    }
}

fn classify_described(raw: u8, descriptors: &[u8]) -> StreamType {
    let mut rest = descriptors;
    while let Some((&tag, after_tag)) = rest.split_first() {
        let Some((&len, after_len)) = after_tag.split_first() else {
            break;
        };
        let Some((body, next)) = after_len.split_at_checked(usize::from(len)) else {
            break;
        };
        if tag == 0x05 {
            if body.starts_with(b"Opus") && raw == 0x06 {
                return StreamType::Opus;
            }
            if body.starts_with(b"AV01") {
                return StreamType::Av1;
            }
        }
        rest = next;
    }
    if raw == 0x06 {
        StreamType::PrivateData
    } else {
        StreamType::Other(raw)
    }
}

/// Validates that `descriptors` consists solely of well-formed `(tag, len, body)` entries.
fn validate_descriptors(mut descriptors: &[u8]) -> Result<(), ParseError> {
    while !descriptors.is_empty() {
        let Some((_, after_tag)) = descriptors.split_first() else {
            return Err(ParseError::InvalidPsiSyntax);
        };
        let Some((&len, after_len)) = after_tag.split_first() else {
            return Err(ParseError::InvalidPsiSyntax);
        };
        let Some((_, next)) = after_len.split_at_checked(usize::from(len)) else {
            return Err(ParseError::InvalidPsiSyntax);
        };
        descriptors = next;
    }
    Ok(())
}

/// One entry in a Program Association Table.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct PatEntry {
    /// Program number (`0` designates the network PID; non-zero designates a PMT PID).
    pub program_number: u16,
    /// PID of the PMT (or network table if `program_number == 0`).
    pub pid: Pid,
}

/// Zero-copy view of a parsed PAT section.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct Pat<'a> {
    /// Transport stream identifier.
    pub transport_stream_id: u16,
    /// 5-bit table version number (`0..=31`).
    pub version_number: u8,
    /// `current_next_indicator` flag.
    pub current_next: bool,
    /// Current section number.
    pub section_number: u8,
    /// Last section number.
    pub last_section_number: u8,
    entries_bytes: &'a [u8],
}

impl<'a> Pat<'a> {
    /// Iterates zero-copy over all entries in this PAT section.
    #[must_use]
    pub const fn entries(&self) -> PatEntries<'a> {
        PatEntries {
            bytes: self.entries_bytes,
        }
    }
}

/// Zero-copy iterator over [`PatEntry`] records.
#[derive(Debug, Clone, Copy)]
pub struct PatEntries<'a> {
    bytes: &'a [u8],
}

impl Iterator for PatEntries<'_> {
    type Item = PatEntry;

    fn next(&mut self) -> Option<Self::Item> {
        let (chunk, rest) = self.bytes.split_first_chunk::<4>()?;
        self.bytes = rest;
        Some(PatEntry {
            program_number: u16::from_be_bytes([chunk[0], chunk[1]]),
            pid: Pid::from_masked(u16::from_be_bytes([chunk[2], chunk[3]])),
        })
    }
}

/// Elementary stream descriptor entry in a PMT.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct PmtStream<'a> {
    /// Classified stream type using `raw_stream_type` and `descriptors`.
    pub stream_type: StreamType,
    /// Raw H.222.0 `stream_type` byte.
    pub raw_stream_type: u8,
    /// Elementary PID carrying this stream.
    pub pid: Pid,
    /// Raw ES info descriptors (`es_info_length` bytes).
    pub descriptors: &'a [u8],
}

impl<'a> PmtStream<'a> {
    /// Convenience constructor deriving `raw_stream_type` from `stream_type`.
    #[must_use]
    pub const fn new(stream_type: StreamType, pid: Pid, descriptors: &'a [u8]) -> Self {
        Self {
            stream_type,
            raw_stream_type: stream_type.raw_code(),
            pid,
            descriptors,
        }
    }
}

/// Zero-copy view of a parsed PMT section.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct Pmt<'a> {
    /// Program number described by this table.
    pub program_number: u16,
    /// 5-bit version number (`0..=31`).
    pub version_number: u8,
    /// `current_next_indicator` flag.
    pub current_next: bool,
    /// PID carrying the Program Clock Reference (`None` when wire value is `0x1fff`).
    pub pcr_pid: Option<Pid>,
    /// Program-level descriptor bytes.
    pub program_info: &'a [u8],
    streams_bytes: &'a [u8],
}

impl<'a> Pmt<'a> {
    /// Iterates zero-copy over elementary stream entries validated when parsing this PMT.
    #[must_use]
    pub const fn streams(&self) -> PmtStreams<'a> {
        PmtStreams {
            bytes: self.streams_bytes,
        }
    }
}

/// Zero-copy iterator over validated [`PmtStream`] entries.
#[derive(Debug, Clone, Copy)]
pub struct PmtStreams<'a> {
    bytes: &'a [u8],
}

impl<'a> Iterator for PmtStreams<'a> {
    type Item = PmtStream<'a>;

    fn next(&mut self) -> Option<Self::Item> {
        let (hdr, rest) = self.bytes.split_first_chunk::<5>()?;
        let desc_len = usize::from(u16::from_be_bytes([hdr[3] & 0x0f, hdr[4]]));
        let (descriptors, after) = rest.split_at_checked(desc_len)?;
        self.bytes = after;
        Some(PmtStream {
            stream_type: StreamType::classify(hdr[0], descriptors),
            raw_stream_type: hdr[0],
            pid: Pid::from_masked(u16::from_be_bytes([hdr[1], hdr[2]])),
            descriptors,
        })
    }
}

/// Strips `pointer_field` when `pusi == true` and returns the aligned section start.
pub fn section_start(payload: &[u8], pusi: bool) -> Result<&[u8], ParseError> {
    if !pusi {
        return Ok(payload);
    }
    let Some((&pointer, rest)) = payload.split_first() else {
        return Err(ParseError::Truncated);
    };
    let Some((_, section)) = rest.split_at_checked(usize::from(pointer)) else {
        return Err(ParseError::Truncated);
    };
    Ok(section)
}

/// Parses a complete PAT section (starting at `table_id == 0x00`), verifying CRC-32/MPEG-2.
pub fn parse_pat_section(section: &[u8]) -> Result<Pat<'_>, ParseError> {
    let Some((hdr, _)) = section.split_first_chunk::<8>() else {
        return Err(ParseError::Truncated);
    };
    if hdr[0] != 0x00 || (hdr[1] & 0x80) == 0 {
        return Err(ParseError::InvalidPsiSyntax);
    }
    let section_length = usize::from(u16::from_be_bytes([hdr[1] & 0x0f, hdr[2]]));
    if !(9..=1021).contains(&section_length) {
        return Err(ParseError::InvalidPsiSyntax);
    }
    let total_len = 3 + section_length;
    let Some((full, _)) = section.split_at_checked(total_len) else {
        return Err(ParseError::Truncated);
    };
    if crc32_mpeg2(full) != 0 {
        return Err(ParseError::InvalidCrc);
    }
    let entries_len = section_length - 9;
    if !entries_len.is_multiple_of(4) {
        return Err(ParseError::InvalidPsiSyntax);
    }
    let Some(entries_bytes) = full.get(8..8 + entries_len) else {
        return Err(ParseError::InvalidPsiSyntax);
    };
    Ok(Pat {
        transport_stream_id: u16::from_be_bytes([hdr[3], hdr[4]]),
        version_number: (hdr[5] >> 1) & 0x1f,
        current_next: (hdr[5] & 0x01) != 0,
        section_number: hdr[6],
        last_section_number: hdr[7],
        entries_bytes,
    })
}

/// Parses a single-packet PAT TS payload (`pusi` handles the leading `pointer_field`).
pub fn parse_pat_payload(payload: &[u8], pusi: bool) -> Result<Pat<'_>, ParseError> {
    let section = section_start(payload, pusi)?;
    parse_pat_section(section)
}

/// Parses a complete PMT section (starting at `table_id == 0x02`), verifying CRC-32/MPEG-2.
pub fn parse_pmt_section(section: &[u8]) -> Result<Pmt<'_>, ParseError> {
    let Some((hdr, _)) = section.split_first_chunk::<12>() else {
        return Err(ParseError::Truncated);
    };
    if hdr[0] != 0x02 || (hdr[1] & 0x80) == 0 {
        return Err(ParseError::InvalidPsiSyntax);
    }
    let section_length = usize::from(u16::from_be_bytes([hdr[1] & 0x0f, hdr[2]]));
    if !(13..=1021).contains(&section_length) {
        return Err(ParseError::InvalidPsiSyntax);
    }
    let total_len = 3 + section_length;
    let Some((full, _)) = section.split_at_checked(total_len) else {
        return Err(ParseError::Truncated);
    };
    if crc32_mpeg2(full) != 0 {
        return Err(ParseError::InvalidCrc);
    }
    let program_info_len = usize::from(u16::from_be_bytes([hdr[10] & 0x0f, hdr[11]]));
    let body_without_crc = total_len - 4;
    let Some(prog_info_end) = 12usize
        .checked_add(program_info_len)
        .filter(|&end| end <= body_without_crc)
    else {
        return Err(ParseError::InvalidPsiSyntax);
    };
    let Some(program_info) = full.get(12..prog_info_end) else {
        return Err(ParseError::InvalidPsiSyntax);
    };
    validate_descriptors(program_info)?;
    let Some(streams_bytes) = full.get(prog_info_end..body_without_crc) else {
        return Err(ParseError::InvalidPsiSyntax);
    };
    // Validate elementary stream loop bounds eagerly so PmtStreams cannot truncate.
    let mut scan = streams_bytes;
    while !scan.is_empty() {
        let Some((es_hdr, rest)) = scan.split_first_chunk::<5>() else {
            return Err(ParseError::InvalidPsiSyntax);
        };
        let desc_len = usize::from(u16::from_be_bytes([es_hdr[3] & 0x0f, es_hdr[4]]));
        let Some((descs, next)) = rest.split_at_checked(desc_len) else {
            return Err(ParseError::InvalidPsiSyntax);
        };
        validate_descriptors(descs)?;
        scan = next;
    }
    let raw_pcr_pid = Pid::from_masked(u16::from_be_bytes([hdr[8], hdr[9]]));
    let pcr_pid = (raw_pcr_pid != Pid::NULL).then_some(raw_pcr_pid);
    Ok(Pmt {
        program_number: u16::from_be_bytes([hdr[3], hdr[4]]),
        version_number: (hdr[5] >> 1) & 0x1f,
        current_next: (hdr[5] & 0x01) != 0,
        pcr_pid,
        program_info,
        streams_bytes,
    })
}

/// Parses a single-packet PMT TS payload (`pusi` handles the leading `pointer_field`).
pub fn parse_pmt_payload(payload: &[u8], pusi: bool) -> Result<Pmt<'_>, ParseError> {
    let section = section_start(payload, pusi)?;
    parse_pmt_section(section)
}
