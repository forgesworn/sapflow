//! The ForgeSworn bitstream-kit framing and parameter-set parsers.
//! Source <https://github.com/forgesworn/bitstream-kit/tree/9125ddb4ac2dc9a4a96fd9a0cd4cc3e246149607>
//! Regenerate with scripts/sync-bitstream-kit.py.
#![forbid(unsafe_code)]
#![deny(missing_docs)]

pub mod aac;
pub mod annexb;
pub mod av1;
pub mod bits;
pub mod h264;
pub mod hevc;
pub mod opus;

/// Errors returned while parsing or writing codec bitstreams and headers.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
#[non_exhaustive]
pub enum Error {
    /// Input ended before a required header, length or bit field finished.
    Truncated,
    /// Bitstream syntax or header field is invalid.
    InvalidFormat,
    /// Valid syntax whose codec profile, extension or mode is unsupported.
    Unsupported,
    /// Input exceeds bounded parser or writer limits.
    LimitExceeded,
    /// Caller buffer is too small for the requested output.
    Capacity {
        /// Minimum output capacity in bytes.
        required: usize,
    },
    /// Output allocation failed.
    Allocation,
}

impl core::fmt::Display for Error {
    fn fmt(&self, f: &mut core::fmt::Formatter<'_>) -> core::fmt::Result {
        match self {
            Self::Truncated => f.write_str("truncated bitstream input"),
            Self::InvalidFormat => f.write_str("invalid bitstream syntax"),
            Self::Unsupported => f.write_str("unsupported bitstream profile or feature"),
            Self::LimitExceeded => f.write_str("input exceeds bounded bitstream limits"),
            Self::Capacity { required } => write!(f, "need {required} output bytes"),
            Self::Allocation => f.write_str("bitstream allocation failed"),
        }
    }
}

impl core::error::Error for Error {}
