//! The ForgeSworn mpegts-kit demuxer and 188-byte packet writer.
//! Source <https://github.com/forgesworn/mpegts-kit/tree/474deb3c75941f80f09241c00b6234b0112949f4>
//! Regenerate with scripts/sync-mpegts-kit.py.
#![forbid(unsafe_code)]
#![deny(missing_docs)]

pub mod crc;
pub mod demux;
pub mod pes;
pub mod psi;
pub mod ts;

pub use demux::{
    DemuxConfig, DemuxError, DemuxEvent, Demuxer, FinishReport, PesPacket, ProgramStream,
    ProgramTable,
};
pub use pes::{ParsedPesStart, PesHeader, StreamId};
pub use psi::{Pat, PatEntries, PatEntry, Pmt, PmtStream, PmtStreams, StreamType};
pub use ts::{
    AdaptationField, ClockUnwrapper, ContinuityCounter, NULL_PID, PAT_PID, Packet, PacketHeader,
    Pcr, Pid, SYNC_BYTE, ScramblingControl, StartAdaptation, TS_PACKET_SIZE, Timestamp,
    signed_delta, write_null_packet, write_pat, write_pcr, write_pes_continuation, write_pes_start,
    write_pmt,
};
pub use ts::{push_pes_continuation, push_pes_start};

/// Errors reported while parsing MPEG-TS, PSI or PES bytes.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
#[non_exhaustive]
pub enum ParseError {
    /// Missing `0x47` sync byte.
    InvalidSyncByte,
    /// Invalid or truncated adaptation field control/length.
    InvalidAdaptationField,
    /// Truncated input slice or section.
    Truncated,
    /// Invalid PID, table ID or section syntax.
    InvalidPsiSyntax,
    /// CRC-32/MPEG-2 mismatch on a PSI section.
    InvalidCrc,
    /// Invalid PES start code, marker bits or header length.
    InvalidPesHeader,
    /// Declared PES packet length disagrees with header or initial payload.
    PesLengthMismatch,
    /// Timestamp or PCR field exceeds H.222.0 bounds.
    InvalidTimestamp,
}

impl core::fmt::Display for ParseError {
    fn fmt(&self, f: &mut core::fmt::Formatter<'_>) -> core::fmt::Result {
        match self {
            Self::InvalidSyncByte => f.write_str("missing MPEG-TS 0x47 sync byte"),
            Self::InvalidAdaptationField => f.write_str("invalid MPEG-TS adaptation field"),
            Self::Truncated => f.write_str("truncated MPEG-TS input"),
            Self::InvalidPsiSyntax => f.write_str("invalid PSI table syntax"),
            Self::InvalidCrc => f.write_str("PSI CRC-32 mismatch"),
            Self::InvalidPesHeader => f.write_str("invalid PES header"),
            Self::PesLengthMismatch => f.write_str("PES length disagrees with header or payload"),
            Self::InvalidTimestamp => f.write_str("invalid MPEG-TS timestamp or PCR"),
        }
    }
}

impl core::error::Error for ParseError {}

/// Errors reported while writing 188-byte MPEG-TS packets.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
#[non_exhaustive]
pub enum WriteError {
    /// Field exceeds what fits in one 188-byte transport packet or PSI section.
    CapacityExceeded,
    /// Payload length is zero or exceeds the single-packet limit.
    InvalidPayloadLength,
    /// Header, descriptor, or table field is invalid for H.222.0 encoding.
    InvalidField,
}

impl core::fmt::Display for WriteError {
    fn fmt(&self, f: &mut core::fmt::Formatter<'_>) -> core::fmt::Result {
        match self {
            Self::CapacityExceeded => f.write_str("data exceeds 188-byte packet capacity"),
            Self::InvalidPayloadLength => f.write_str("invalid packet payload length"),
            Self::InvalidField => f.write_str("invalid H.222.0 header or section field"),
        }
    }
}

impl core::error::Error for WriteError {}
