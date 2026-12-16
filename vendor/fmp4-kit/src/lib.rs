//! A small ISO BMFF writer for H.264 and AAC. All clocks are integer ticks.
//!
//! ```
//! use fmp4_kit::{AudioMode, Fragment, Sample, Track, TrackRun};
//! let frames = [Sample { duration: 1024, cts: 0, sync: true, data: &[1, 2, 3] }];
//! let runs = [TrackRun { track: Track::Audio, base_time: 0, samples: &frames }];
//! let part = Fragment::new(1, &runs, AudioMode::Standard)?;
//! let mut header = [0; 256];
//! let prefix = part.write_header(&mut header)?;
//! // Send prefix followed by part.payloads(), or use write_into for a contiguous part.
//! assert_eq!(prefix.len() + 3, part.encoded_len());
//! # Ok::<(), fmp4_kit::Error>(())
//! ```
#![no_std]
#![forbid(unsafe_code)]

#[cfg(feature = "alloc")]
extern crate alloc;

mod fragment;
mod init;
mod parts;
mod write;

pub use parts::Parts;

#[cfg(feature = "alloc")]
pub use fragment::mixed_header;
pub use fragment::{AudioMode, Fragment, Sample, TrackRun};
pub use init::{Aac, Avc, EDIT_TIMESCALE, Edit, Init, Presentation};

/// Fixed identifiers used in the initialisation segment and each fragment.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
#[repr(u32)]
pub enum Track {
    /// AVC with a 90 kHz clock.
    Video = 1,
    /// AAC at the configured sample rate.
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
    /// Unsupported AAC settings or invalid AVC configuration fields.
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
    #[cfg(feature = "alloc")]
    Allocation,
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
            #[cfg(feature = "alloc")]
            Self::Allocation => f.write_str("cannot reserve output buffer"),
        }
    }
}

impl core::error::Error for Error {}
