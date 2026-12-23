//! Hardware-first zero-copy live ABR transcoding boundary for Sapflow.
//!
//! `sapflow-transcode-ffi` validates compressed parameter sets and ladder
//! bounds in pure safe Rust and delegates compressed-in / compressed-out GPU
//! decode, surface scaling and hardware encode to the platform backend
//! (`VideoToolbox` + `IOSurface` + `Metal`-compatible buffers on macOS).
//! Raw pixels never cross the FFI boundary.

#![warn(missing_docs)]

use std::borrow::Cow;
use std::fmt;

use sapflow_hls::codec::{access_unit_avcc, hevc_access_unit_hvcc};

use pipeline::Pipeline;

mod capi;
mod ladder;
mod pipeline;
mod probe;
mod reorder;

pub use capi::{
    SapflowTranscodeBatch, SapflowTranscodeCapabilities, SapflowTranscodePacket,
    SapflowTranscodeRendition, SapflowTranscodeStatus, SapflowTranscodeTelemetry,
    sapflow_transcode_batch_free, sapflow_transcode_probe, sapflow_transcode_session_create,
    sapflow_transcode_session_create_with_mode, sapflow_transcode_session_flush,
    sapflow_transcode_session_free, sapflow_transcode_session_submit,
    sapflow_transcode_session_telemetry,
};
pub use ladder::{
    ValidatedSourceConfig, decode_wire_ladder, validate_ladder, validate_source_config,
};
pub use probe::probe_capabilities;

/// Maximum number of simultaneous ABR output renditions per session.
pub const MAX_RENDITIONS: usize = 8;
/// Maximum accepted compressed source frame size (`16 MiB`).
pub const MAX_FRAME_BYTES: usize = 16 * 1024 * 1024;
/// Maximum accepted decoder configuration record size (`64 KiB`).
pub const MAX_CONFIG_BYTES: usize = 64 * 1024;
/// Minimum picture width in pixels.
pub const MIN_WIDTH: u16 = 16;
/// Minimum picture height in pixels.
pub const MIN_HEIGHT: u16 = 16;
/// Maximum picture width in pixels (8K UHD).
pub const MAX_WIDTH: u16 = 7680;
/// Maximum picture height in pixels (8K UHD).
pub const MAX_HEIGHT: u16 = 4320;

/// Supported compressed video codecs at the boundary.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum CodecKind {
    /// ITU-T H.264 / AVC (`avcC` / `avc1`).
    H264,
    /// ITU-T H.265 / HEVC (`hvcC` / `hvc1`).
    Hevc,
    /// AOMedia Video 1 (`av1C` / `av01`).
    Av1,
}

impl CodecKind {
    /// Converts a compact wire codec tag into [`CodecKind`].
    pub fn from_wire(tag: u8) -> Option<Self> {
        match tag {
            1 => Some(Self::H264),
            2 => Some(Self::Hevc),
            3 => Some(Self::Av1),
            _ => None,
        }
    }

    /// Converts [`CodecKind`] into its wire tag.
    pub fn to_wire(self) -> u8 {
        match self {
            Self::H264 => 1,
            Self::Hevc => 2,
            Self::Av1 => 3,
        }
    }
}

/// What a session is for, which decides how its encoders are scheduled.
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq)]
pub enum SessionMode {
    /// Frames arrive as they are captured. The encoders run in real-time mode.
    #[default]
    Live,
    /// The whole source is already available. The encoders are told not to pace
    /// themselves for real time, so the job finishes as soon as it can.
    File,
}

impl SessionMode {
    /// Converts a wire mode tag into [`SessionMode`].
    pub fn from_wire(tag: u8) -> Option<Self> {
        match tag {
            0 => Some(Self::Live),
            1 => Some(Self::File),
            _ => None,
        }
    }

    /// Converts [`SessionMode`] into its wire tag.
    pub fn to_wire(self) -> u8 {
        match self {
            Self::Live => 0,
            Self::File => 1,
        }
    }
}

/// Hardware backend implementation available on the current host.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum BackendKind {
    /// No verified hardware transcoding backend is available on this host.
    Unavailable,
    /// Apple VideoToolbox hardware codecs backed by IOSurface and Metal compatibility.
    VideoToolboxMetal,
    /// Linux VA-API + Vulkan Video zero-copy path (planned).
    VaapiVulkan,
    /// Android MediaCodec + AHardwareBuffer surface path (planned).
    MediaCodecSurface,
}

impl BackendKind {
    /// Wire identifier for C callers.
    pub fn to_wire(self) -> u8 {
        match self {
            Self::Unavailable => 0,
            Self::VideoToolboxMetal => 1,
            Self::VaapiVulkan => 2,
            Self::MediaCodecSurface => 3,
        }
    }
}

/// Probe report describing actual host hardware transcode support.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct HardwareCapabilities {
    /// Identified backend target for this operating system.
    pub backend: BackendKind,
    /// Whether decoded/scaled `CVPixelBuffer`s carry `Metal` compatibility flags.
    pub metal_compatible_surfaces: bool,
    /// Whether frames stay on shared `IOSurface` GPU memory between decode and encode.
    pub iosurface_zero_copy: bool,
    /// Whether H.264 hardware decoding is supported.
    pub h264_hw_decode: bool,
    /// Whether HEVC hardware decoding is supported.
    pub hevc_hw_decode: bool,
    /// Whether AV1 hardware decoding is supported.
    pub av1_hw_decode: bool,
    /// Whether H.264 hardware encoding is available.
    pub h264_hw_encode: bool,
    /// Whether HEVC hardware encoding is available.
    pub hevc_hw_encode: bool,
}

/// Configuration for one ABR output rendition.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct RenditionSpec {
    /// Caller-assigned unique rendition identifier.
    pub id: u8,
    /// Output video codec.
    pub codec: CodecKind,
    /// Target width in pixels (even, `<= source_width`).
    pub width: u16,
    /// Target height in pixels (even, `<= source_height`).
    pub height: u16,
    /// Target average bitrate in bits per second (`64_000..=200_000_000`).
    pub bitrate_bps: u32,
    /// Expected output frame rate in frames per second (`1..=240`).
    pub fps: u16,
    /// Maximum frames between IDRs (`1..=600`).
    pub keyframe_interval_frames: u16,
    /// Whether B-frame reordering is permitted (disable for minimal latency).
    ///
    /// Not ready for use: VideoToolbox then gives some samples a decode time later
    /// than their presentation time, and this crate does not correct it.
    pub allow_b_frames: bool,
}

/// One compressed encoded sample produced for a rendition.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct TranscodedSample {
    /// Zero-based index into the configured rendition slice.
    pub rendition_index: u16,
    /// Output sample codec.
    pub codec: CodecKind,
    /// Canonical decoder configuration record (`avcC` or `hvcC`) when updated.
    pub config_record: Option<Vec<u8>>,
    /// Four-byte length-prefixed AVCC/HVCC compressed sample bytes.
    pub sample_data: Vec<u8>,
    /// Presentation timestamp on the 90 kHz clock.
    pub pts_90khz: i64,
    /// Decode timestamp on the 90 kHz clock.
    pub dts_90khz: i64,
    /// Whether this frame is an IDR / sync keyframe.
    pub keyframe: bool,
}

/// Cumulative hardware execution and surface-residency telemetry.
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq)]
pub struct SessionTelemetry {
    /// Compressed frames decoded by the hardware decoder.
    pub frames_decoded: u64,
    /// Compressed frames produced across all output renditions.
    pub frames_encoded: u64,
    /// Total decode and encode calls issued to the native backend.
    pub backend_calls: u64,
    /// Hardware surface scalings / transfers executed between IOSurfaces.
    pub gpu_surface_transfers: u64,
    /// True only when both decode and all encode sessions verified hardware acceleration.
    pub hardware_accelerated: bool,
    /// True when decoded buffers were backed by zero-copy `IOSurface` allocations.
    pub zero_copy_surface: bool,
    /// True when those `IOSurface` allocations carry `Metal` compatibility flags.
    pub metal_compatible_surfaces: bool,
    /// Decoded frames left out of every rendition because their presentation
    /// time had passed, repeated a held frame's, or could not be right.
    pub frames_dropped_late: u64,
    /// True when every encoder reports that it is in real-time mode, which is
    /// what [`SessionMode::Live`] asks for.
    pub real_time_encoding: bool,
}

/// Typed boundary and backend errors returned without panicking.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum TranscodeError {
    /// Caller passed a null FFI pointer.
    NullPointer,
    /// Source decoder configuration buffer was empty.
    EmptyConfig,
    /// Source decoder configuration exceeded [`MAX_CONFIG_BYTES`].
    ConfigTooLarge,
    /// Source decoder configuration was malformed or out of bounds.
    InvalidConfig,
    /// ABR rendition slice was empty, oversized or out of bounds.
    InvalidLadder,
    /// Submitted frame buffer was empty.
    EmptyFrame,
    /// Submitted frame buffer exceeded [`MAX_FRAME_BYTES`].
    FrameTooLarge,
    /// Requested codec is not supported by the active hardware backend.
    UnsupportedCodec,
    /// No real hardware transcoding backend exists on this host/configuration.
    UnsupportedBackend,
    /// Hardware backend rejected session initialization.
    BackendInitFailed,
    /// Hardware backend failed while decoding, scaling or encoding a frame.
    BackendExecutionFailed,
    /// A panic was caught at the C ABI boundary.
    PanicTrapped,
}

impl fmt::Display for TranscodeError {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        let msg = match self {
            Self::NullPointer => "null pointer at transcode FFI boundary",
            Self::EmptyConfig => "empty source decoder configuration",
            Self::ConfigTooLarge => "source decoder configuration exceeds 64 KiB limit",
            Self::InvalidConfig => "invalid source decoder configuration",
            Self::InvalidLadder => "invalid ABR rendition ladder",
            Self::EmptyFrame => "empty compressed video frame",
            Self::FrameTooLarge => "compressed video frame exceeds 16 MiB limit",
            Self::UnsupportedCodec => "unsupported video codec for hardware transcoding",
            Self::UnsupportedBackend => "no supported hardware transcode backend available",
            Self::BackendInitFailed => "hardware transcode backend initialisation failed",
            Self::BackendExecutionFailed => "hardware transcode backend execution failed",
            Self::PanicTrapped => "internal panic caught at FFI boundary",
        };
        f.write_str(msg)
    }
}

impl std::error::Error for TranscodeError {}

/// Safe multi-rendition compressed-in / compressed-out transcode session.
pub struct TranscodeSession {
    source_codec: CodecKind,
    source_nal_length_size: usize,
    rendition_count: usize,
    pipeline: Pipeline<capi::VtBridgeHandle>,
}

impl TranscodeSession {
    /// Opens a live hardware transcode session for the given source codec record
    /// (`avcC` or `hvcC`) and target ABR ladder (`1..=8` renditions).
    pub fn new(
        source_codec: CodecKind,
        source_config: &[u8],
        renditions: &[RenditionSpec],
    ) -> Result<Self, TranscodeError> {
        Self::with_mode(SessionMode::Live, source_codec, source_config, renditions)
    }

    /// Opens a hardware transcode session as [`new`](Self::new) does, for live
    /// frames or for a source that is already complete.
    pub fn with_mode(
        mode: SessionMode,
        source_codec: CodecKind,
        source_config: &[u8],
        renditions: &[RenditionSpec],
    ) -> Result<Self, TranscodeError> {
        let validated = validate_source_config(source_codec, source_config)?;
        validate_ladder(validated.width, validated.height, renditions)?;
        let backend = capi::VtBridgeHandle::create(mode, &validated, renditions)?;
        Ok(Self {
            source_codec,
            source_nal_length_size: validated.nal_length_size,
            rendition_count: renditions.len(),
            pipeline: Pipeline::new(backend),
        })
    }

    /// Number of configured output renditions.
    pub fn rendition_count(&self) -> usize {
        self.rendition_count
    }

    /// Submits one compressed access unit (wire length-prefixed AVCC/HVCC).
    ///
    /// Frames go in decode order and every rendition comes out in presentation
    /// order. `dts_90khz` must rise from frame to frame and be no later than
    /// `pts_90khz`, or B-frames cannot be put back in order. It must also be no more
    /// than a minute earlier, or frames can be left out as late. A frame is held
    /// until `dts_90khz` reaches its presentation time, so a source whose two
    /// times are equal gains no delay. No more than 16 frames are held.
    ///
    /// When the times jump back by more than half a second, or ahead by more than a
    /// minute, the frame starts a new timeline. Every earlier frame is then finished,
    /// and the first frame of the new timeline to be shown is a keyframe.
    ///
    /// Any other frame that has missed its place is left out of every rendition and
    /// counted in [`SessionTelemetry::frames_dropped_late`]. So is one whose
    /// presentation time leaps ahead by more than a minute without its decode time,
    /// or is over 198 years from zero.
    ///
    /// With `force_keyframe` this frame is a keyframe in every rendition. If it
    /// cannot be encoded, the next frame that is encoded takes the keyframe over.
    ///
    /// Returns the output samples that are ready, which may belong to earlier
    /// frames. Scaling and encoding continue after this returns, so their
    /// failures are reported by a later call or by [`flush`](Self::flush). An
    /// encoder that has stopped is waited for about five seconds.
    ///
    /// A failed scale or encode discards the samples that were ready. Samples
    /// already on their way may then not decode, up to the next keyframe, which
    /// is the next frame encoded. A frame that does not decode loses no samples,
    /// but the decoder may refuse later ones until the source's next keyframe.
    pub fn submit_frame(
        &mut self,
        frame_bytes: &[u8],
        pts_90khz: i64,
        dts_90khz: i64,
        force_keyframe: bool,
    ) -> Result<Vec<TranscodedSample>, TranscodeError> {
        let payload = self.wire_payload(frame_bytes).inspect_err(|_| {
            if force_keyframe {
                self.pipeline.owe_keyframe();
            }
        })?;
        self.pipeline
            .submit(&payload, pts_90khz, dts_90khz, force_keyframe)
    }

    /// Checks an access unit and gives its NAL units 4-byte lengths, which is what
    /// the decoder was told to expect.
    fn wire_payload<'a>(&self, frame_bytes: &'a [u8]) -> Result<Cow<'a, [u8]>, TranscodeError> {
        if frame_bytes.is_empty() {
            return Err(TranscodeError::EmptyFrame);
        }
        if frame_bytes.len() > MAX_FRAME_BYTES {
            return Err(TranscodeError::FrameTooLarge);
        }
        if self.source_nal_length_size == 4 {
            return Ok(Cow::Borrowed(frame_bytes));
        }
        let normalised = match self.source_codec {
            CodecKind::H264 => access_unit_avcc(frame_bytes, self.source_nal_length_size).data,
            CodecKind::Hevc => hevc_access_unit_hvcc(frame_bytes, self.source_nal_length_size).data,
            CodecKind::Av1 => return Err(TranscodeError::UnsupportedCodec),
        };
        if normalised.is_empty() {
            return Err(TranscodeError::InvalidConfig);
        }
        Ok(Cow::Owned(normalised))
    }

    /// Flushes any remaining frames held in the hardware decode/encode pipeline.
    ///
    /// The next frame may start again from any timestamp, and the first one shown
    /// after this is a keyframe. This waits for the encoders however long they
    /// take. After a failure, flush again for any samples that were not lost.
    pub fn flush(&mut self) -> Result<Vec<TranscodedSample>, TranscodeError> {
        self.pipeline.flush()
    }

    /// Returns measured hardware execution and surface-residency counters.
    pub fn telemetry(&self) -> SessionTelemetry {
        self.pipeline.telemetry()
    }
}
