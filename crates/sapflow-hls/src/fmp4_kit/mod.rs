//! The ForgeSworn fmp4-kit writer and demuxer with allocation enabled.
//! Source <https://github.com/forgesworn/fmp4-kit/tree/b1eb7d4ef019dd92c179cbd972b67639029484de>
//! Regenerate with scripts/sync-fmp4-kit.py.
#![forbid(unsafe_code)]

#[allow(clippy::unwrap_used)]
mod fragment;
mod init;
#[allow(clippy::unwrap_used)]
mod parts;
pub mod read;
#[allow(clippy::unwrap_used)]
mod write;

pub use parts::Parts;

pub use fragment::mixed_header;
pub use fragment::{AudioMode, Fragment, Sample, TrackRun};
pub use init::{
    Aac, AudioConfig, Av1, Avc, EDIT_TIMESCALE, Edit, Hevc, HevcSampleEntry, Init, Presentation,
    VideoConfig,
};

/// Fixed identifiers used in the initialisation segment and each fragment.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
#[repr(u32)]
pub enum Track {
    /// AVC with a 90 kHz clock.
    Video = 1,
    /// AAC at the configured rate or Opus at 48 kHz.
    Audio = 2,
}

/// Refusal before output is changed.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
#[non_exhaustive]
pub enum Error {
    /// No tracks or no non-empty runs.
    Empty,
    /// More than one run for the same track.
    DuplicateTrack,
    /// Unsupported audio settings or invalid AVC configuration fields.
    Config,
    /// Invalid edit or final AAC duration.
    Timing,
    /// A box size, data offset or clock value cannot be represented.
    Overflow,
    /// The destination reported more bytes than remain in the fragment.
    Progress,
    /// Caller storage is too small.
    Capacity {
        /// Minimum buffer length in bytes.
        required: usize,
    },
    /// The requested output storage could not be reserved.
    Allocation,
    /// Malformed ISO BMFF box or unsupported wire layout.
    InvalidFormat,
    /// Input ends before the declared box or field.
    Truncated,
    /// Input exceeds bounded parser limits.
    LimitExceeded,
}

impl core::fmt::Display for Error {
    fn fmt(&self, f: &mut core::fmt::Formatter<'_>) -> core::fmt::Result {
        match self {
            Self::Empty => f.write_str("no media tracks"),
            Self::DuplicateTrack => f.write_str("duplicate track run"),
            Self::Config => f.write_str("unsupported codec configuration"),
            Self::Timing => f.write_str("inconsistent media timing"),
            Self::Overflow => f.write_str("field exceeds its wire representation"),
            Self::Progress => f.write_str("advance exceeds remaining fragment length"),
            Self::Capacity { required } => write!(f, "need {required} output bytes"),
            Self::Allocation => f.write_str("cannot reserve output buffer"),
            Self::InvalidFormat => f.write_str("malformed ISO BMFF box or unsupported layout"),
            Self::Truncated => f.write_str("truncated ISO BMFF input"),
            Self::LimitExceeded => f.write_str("input exceeds bounded parser limits"),
        }
    }
}

impl core::error::Error for Error {}
