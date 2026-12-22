#![allow(unsafe_code)]
#![allow(missing_docs)]

use std::ffi::c_void;
use std::panic::{AssertUnwindSafe, catch_unwind};
use std::ptr;
use std::slice;
use std::time::Instant;

use crate::ladder::ValidatedSourceConfig;
use crate::pipeline::{Backend, Picture};
use crate::{
    BackendKind, CodecKind, HardwareCapabilities, MAX_CONFIG_BYTES, MAX_FRAME_BYTES,
    MAX_RENDITIONS, RenditionSpec, SessionMode, SessionTelemetry, TranscodeError, TranscodeSession,
    TranscodedSample,
};

#[repr(C)]
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum SapflowTranscodeStatus {
    Ok = 0,
    NullPointer = 1,
    InvalidConfig = 2,
    InvalidLadder = 3,
    FrameTooLarge = 4,
    UnsupportedCodec = 5,
    UnsupportedBackend = 6,
    BackendFailed = 7,
    Panic = 8,
}

#[repr(C)]
#[derive(Debug, Clone, Copy, Default)]
pub struct SapflowTranscodeCapabilities {
    pub backend: u8,
    pub metal_compatible_surfaces: bool,
    pub iosurface_zero_copy: bool,
    pub h264_hw_decode: bool,
    pub hevc_hw_decode: bool,
    pub av1_hw_decode: bool,
    pub h264_hw_encode: bool,
    pub hevc_hw_encode: bool,
}

#[repr(C)]
#[derive(Debug, Clone, Copy, Default)]
pub struct SapflowTranscodeRendition {
    pub id: u8,
    pub codec: u8,
    pub width: u16,
    pub height: u16,
    pub bitrate_bps: u32,
    pub fps: u16,
    pub keyframe_interval_frames: u16,
    pub allow_b_frames: bool,
}

#[repr(C)]
#[derive(Debug, Clone, Copy, Default)]
pub struct SapflowTranscodeTelemetry {
    pub frames_decoded: u64,
    pub frames_encoded: u64,
    pub backend_calls: u64,
    pub gpu_surface_transfers: u64,
    pub frames_dropped_late: u64,
    pub hardware_accelerated: bool,
    pub zero_copy_surface: bool,
    pub metal_compatible_surfaces: bool,
}

#[repr(C)]
#[derive(Debug, Clone, Copy)]
pub struct SapflowTranscodePacket {
    pub rendition_index: u16,
    pub codec: u8,
    pub keyframe: bool,
    pub pts_90khz: i64,
    pub dts_90khz: i64,
    pub config_ptr: *mut u8,
    pub config_len: usize,
    pub data_ptr: *mut u8,
    pub data_len: usize,
}

#[repr(C)]
#[derive(Debug, Clone, Copy)]
pub struct SapflowTranscodeBatch {
    pub packets_ptr: *mut SapflowTranscodePacket,
    pub packets_len: usize,
}

impl From<TranscodeError> for SapflowTranscodeStatus {
    fn from(err: TranscodeError) -> Self {
        match err {
            TranscodeError::NullPointer => Self::NullPointer,
            TranscodeError::EmptyConfig
            | TranscodeError::ConfigTooLarge
            | TranscodeError::InvalidConfig => Self::InvalidConfig,
            TranscodeError::InvalidLadder => Self::InvalidLadder,
            TranscodeError::EmptyFrame | TranscodeError::FrameTooLarge => Self::FrameTooLarge,
            TranscodeError::UnsupportedCodec => Self::UnsupportedCodec,
            TranscodeError::UnsupportedBackend => Self::UnsupportedBackend,
            TranscodeError::BackendInitFailed | TranscodeError::BackendExecutionFailed => {
                Self::BackendFailed
            }
            TranscodeError::PanicTrapped => Self::Panic,
        }
    }
}

fn guard<F>(f: F) -> SapflowTranscodeStatus
where
    F: FnOnce() -> Result<(), TranscodeError>,
{
    match catch_unwind(AssertUnwindSafe(f)) {
        Ok(Ok(())) => SapflowTranscodeStatus::Ok,
        Ok(Err(e)) => e.into(),
        Err(_) => SapflowTranscodeStatus::Panic,
    }
}

fn alloc_boxed_slice(bytes: Vec<u8>) -> (*mut u8, usize) {
    if bytes.is_empty() {
        return (ptr::null_mut(), 0);
    }
    let boxed = bytes.into_boxed_slice();
    let len = boxed.len();
    let raw = Box::into_raw(boxed) as *mut u8;
    (raw, len)
}

fn free_boxed_slice(ptr_raw: *mut u8, len: usize) {
    if ptr_raw.is_null() || len == 0 {
        return;
    }
    let slice_ptr = ptr::slice_from_raw_parts_mut(ptr_raw, len);
    // Safety: allocated exclusively by `alloc_boxed_slice` via `Box::into_raw`.
    unsafe {
        drop(Box::from_raw(slice_ptr));
    }
}

fn batch_into_c(samples: Vec<TranscodedSample>) -> SapflowTranscodeBatch {
    if samples.is_empty() {
        return SapflowTranscodeBatch {
            packets_ptr: ptr::null_mut(),
            packets_len: 0,
        };
    }
    let mut packets = Vec::with_capacity(samples.len());
    for s in samples {
        let (config_ptr, config_len) = match s.config_record {
            Some(cfg) => alloc_boxed_slice(cfg),
            None => (ptr::null_mut(), 0),
        };
        let (data_ptr, data_len) = alloc_boxed_slice(s.sample_data);
        packets.push(SapflowTranscodePacket {
            rendition_index: s.rendition_index,
            codec: s.codec.to_wire(),
            keyframe: s.keyframe,
            pts_90khz: s.pts_90khz,
            dts_90khz: s.dts_90khz,
            config_ptr,
            config_len,
            data_ptr,
            data_len,
        });
    }
    let boxed = packets.into_boxed_slice();
    let packets_len = boxed.len();
    let packets_ptr = Box::into_raw(boxed) as *mut SapflowTranscodePacket;
    SapflowTranscodeBatch {
        packets_ptr,
        packets_len,
    }
}

#[unsafe(no_mangle)]
pub extern "C" fn sapflow_transcode_probe() -> SapflowTranscodeCapabilities {
    let caps = match catch_unwind(AssertUnwindSafe(crate::probe_capabilities)) {
        Ok(c) => c,
        Err(_) => HardwareCapabilities {
            backend: BackendKind::Unavailable,
            metal_compatible_surfaces: false,
            iosurface_zero_copy: false,
            h264_hw_decode: false,
            hevc_hw_decode: false,
            av1_hw_decode: false,
            h264_hw_encode: false,
            hevc_hw_encode: false,
        },
    };
    SapflowTranscodeCapabilities {
        backend: caps.backend.to_wire(),
        metal_compatible_surfaces: caps.metal_compatible_surfaces,
        iosurface_zero_copy: caps.iosurface_zero_copy,
        h264_hw_decode: caps.h264_hw_decode,
        hevc_hw_decode: caps.hevc_hw_decode,
        av1_hw_decode: caps.av1_hw_decode,
        h264_hw_encode: caps.h264_hw_encode,
        hevc_hw_encode: caps.hevc_hw_encode,
    }
}

/// Opens a live session. See [`sapflow_transcode_session_create_with_mode`].
#[unsafe(no_mangle)]
#[allow(clippy::not_unsafe_ptr_arg_deref)]
pub extern "C" fn sapflow_transcode_session_create(
    source_codec: u8,
    source_config_ptr: *const u8,
    source_config_len: usize,
    renditions_ptr: *const SapflowTranscodeRendition,
    renditions_len: usize,
    out_handle: *mut *mut c_void,
) -> SapflowTranscodeStatus {
    sapflow_transcode_session_create_with_mode(
        SessionMode::Live.to_wire(),
        source_codec,
        source_config_ptr,
        source_config_len,
        renditions_ptr,
        renditions_len,
        out_handle,
    )
}

#[unsafe(no_mangle)]
#[allow(clippy::not_unsafe_ptr_arg_deref)]
pub extern "C" fn sapflow_transcode_session_create_with_mode(
    mode: u8,
    source_codec: u8,
    source_config_ptr: *const u8,
    source_config_len: usize,
    renditions_ptr: *const SapflowTranscodeRendition,
    renditions_len: usize,
    out_handle: *mut *mut c_void,
) -> SapflowTranscodeStatus {
    guard(|| {
        if out_handle.is_null() {
            return Err(TranscodeError::NullPointer);
        }
        // Safety: non-null, and the caller owns a pointer there.
        unsafe {
            out_handle.write(ptr::null_mut());
        }
        if source_config_ptr.is_null() || renditions_ptr.is_null() {
            return Err(TranscodeError::NullPointer);
        }
        if source_config_len == 0 || source_config_len > MAX_CONFIG_BYTES {
            return Err(if source_config_len == 0 {
                TranscodeError::EmptyConfig
            } else {
                TranscodeError::ConfigTooLarge
            });
        }
        if renditions_len == 0 || renditions_len > MAX_RENDITIONS {
            return Err(TranscodeError::InvalidLadder);
        }
        let mode = SessionMode::from_wire(mode).ok_or(TranscodeError::InvalidConfig)?;
        let codec = CodecKind::from_wire(source_codec).ok_or(TranscodeError::UnsupportedCodec)?;
        // Safety: pointers and lengths validated non-null and bounded above.
        let cfg = unsafe { slice::from_raw_parts(source_config_ptr, source_config_len) };
        let raw_renditions = unsafe { slice::from_raw_parts(renditions_ptr, renditions_len) };

        let mut renditions = Vec::with_capacity(renditions_len);
        for r in raw_renditions {
            let rc = CodecKind::from_wire(r.codec).ok_or(TranscodeError::UnsupportedCodec)?;
            renditions.push(RenditionSpec {
                id: r.id,
                codec: rc,
                width: r.width,
                height: r.height,
                bitrate_bps: r.bitrate_bps,
                fps: r.fps,
                keyframe_interval_frames: r.keyframe_interval_frames,
                allow_b_frames: r.allow_b_frames,
            });
        }

        let session = TranscodeSession::with_mode(mode, codec, cfg, &renditions)?;
        let raw_handle = Box::into_raw(Box::new(session)) as *mut c_void;
        unsafe {
            *out_handle = raw_handle;
        }
        Ok(())
    })
}

/// Empties the caller's batch, so that freeing it after a failure does nothing.
fn empty_batch(out_batch: *mut SapflowTranscodeBatch) -> Result<(), TranscodeError> {
    if out_batch.is_null() {
        return Err(TranscodeError::NullPointer);
    }
    // Safety: non-null, and the caller owns a batch there. `write` reads nothing.
    unsafe {
        out_batch.write(SapflowTranscodeBatch {
            packets_ptr: ptr::null_mut(),
            packets_len: 0,
        });
    }
    Ok(())
}

#[unsafe(no_mangle)]
#[allow(clippy::not_unsafe_ptr_arg_deref)]
pub extern "C" fn sapflow_transcode_session_submit(
    handle: *mut c_void,
    frame_ptr: *const u8,
    frame_len: usize,
    pts_90khz: i64,
    dts_90khz: i64,
    force_keyframe: bool,
    out_batch: *mut SapflowTranscodeBatch,
) -> SapflowTranscodeStatus {
    guard(|| {
        empty_batch(out_batch)?;
        if handle.is_null() {
            return Err(TranscodeError::NullPointer);
        }
        // Safety: handle owned by caller until `sapflow_transcode_session_free`.
        let session = unsafe { &mut *(handle as *mut TranscodeSession) };
        let refused = if frame_ptr.is_null() {
            Some(TranscodeError::NullPointer)
        } else if frame_len == 0 {
            Some(TranscodeError::EmptyFrame)
        } else if frame_len > MAX_FRAME_BYTES {
            Some(TranscodeError::FrameTooLarge)
        } else {
            None
        };
        if let Some(refused) = refused {
            if force_keyframe {
                session.pipeline.owe_keyframe();
            }
            return Err(refused);
        }
        let frame = unsafe { slice::from_raw_parts(frame_ptr, frame_len) };
        let out = session.submit_frame(frame, pts_90khz, dts_90khz, force_keyframe)?;
        unsafe {
            *out_batch = batch_into_c(out);
        }
        Ok(())
    })
}

#[unsafe(no_mangle)]
#[allow(clippy::not_unsafe_ptr_arg_deref)]
pub extern "C" fn sapflow_transcode_session_flush(
    handle: *mut c_void,
    out_batch: *mut SapflowTranscodeBatch,
) -> SapflowTranscodeStatus {
    guard(|| {
        empty_batch(out_batch)?;
        if handle.is_null() {
            return Err(TranscodeError::NullPointer);
        }
        // Safety: handle owned by caller until `sapflow_transcode_session_free`.
        let session = unsafe { &mut *(handle as *mut TranscodeSession) };
        let out = session.flush()?;
        unsafe {
            *out_batch = batch_into_c(out);
        }
        Ok(())
    })
}

#[unsafe(no_mangle)]
#[allow(clippy::not_unsafe_ptr_arg_deref)]
pub extern "C" fn sapflow_transcode_session_telemetry(
    handle: *const c_void,
    out_telemetry: *mut SapflowTranscodeTelemetry,
) -> SapflowTranscodeStatus {
    guard(|| {
        if handle.is_null() || out_telemetry.is_null() {
            return Err(TranscodeError::NullPointer);
        }
        // Safety: handle owned by caller until `sapflow_transcode_session_free`.
        let session = unsafe { &*(handle as *const TranscodeSession) };
        let t: SessionTelemetry = session.telemetry();
        unsafe {
            *out_telemetry = SapflowTranscodeTelemetry {
                frames_decoded: t.frames_decoded,
                frames_encoded: t.frames_encoded,
                backend_calls: t.backend_calls,
                gpu_surface_transfers: t.gpu_surface_transfers,
                frames_dropped_late: t.frames_dropped_late,
                hardware_accelerated: t.hardware_accelerated,
                zero_copy_surface: t.zero_copy_surface,
                metal_compatible_surfaces: t.metal_compatible_surfaces,
            };
        }
        Ok(())
    })
}

#[unsafe(no_mangle)]
pub extern "C" fn sapflow_transcode_batch_free(batch: SapflowTranscodeBatch) {
    if batch.packets_ptr.is_null() || batch.packets_len == 0 {
        return;
    }
    let slice_ptr = ptr::slice_from_raw_parts_mut(batch.packets_ptr, batch.packets_len);
    // Safety: allocated exclusively by `batch_into_c`.
    let boxed = unsafe { Box::from_raw(slice_ptr) };
    for p in boxed.iter() {
        free_boxed_slice(p.config_ptr, p.config_len);
        free_boxed_slice(p.data_ptr, p.data_len);
    }
}

#[unsafe(no_mangle)]
#[allow(clippy::not_unsafe_ptr_arg_deref)]
pub extern "C" fn sapflow_transcode_session_free(handle: *mut c_void) {
    if handle.is_null() {
        return;
    }
    // Safety: allocated exclusively by `sapflow_transcode_session_create`.
    unsafe {
        drop(Box::from_raw(handle as *mut TranscodeSession));
    }
}

// ---------------------------------------------------------------------------
// Internal macOS VideoToolbox + IOSurface + Metal C bridge
// ---------------------------------------------------------------------------

#[cfg(target_os = "macos")]
mod macos_vt {
    use super::*;

    #[repr(C)]
    #[derive(Clone, Copy, Default)]
    struct SapflowVtProbe {
        metal_device: bool,
        h264_hw_decode: bool,
        hevc_hw_decode: bool,
        av1_hw_decode: bool,
        h264_hw_encode: bool,
        hevc_hw_encode: bool,
    }

    #[repr(C)]
    #[derive(Clone, Copy)]
    struct SapflowVtRenditionSpec {
        codec: u8,
        width: u16,
        height: u16,
        bitrate_bps: u32,
        fps: u16,
        keyframe_interval_frames: u16,
        allow_b_frames: bool,
    }

    #[repr(C)]
    #[derive(Clone, Copy)]
    struct SapflowVtEncodedPacket {
        rendition_index: u16,
        codec: u8,
        keyframe: bool,
        pts_90khz: i64,
        dts_90khz: i64,
        config_ptr: *mut u8,
        config_len: usize,
        data_ptr: *mut u8,
        data_len: usize,
    }

    #[repr(C)]
    #[derive(Clone, Copy, Default)]
    struct SapflowVtStats {
        frames_decoded: u64,
        frames_encoded: u64,
        backend_calls: u64,
        gpu_surface_transfers: u64,
        hardware_accelerated: bool,
        zero_copy_surface: bool,
        metal_compatible_surfaces: bool,
        real_time_encoding: bool,
    }

    unsafe extern "C" {
        fn sapflow_vt_probe(out_probe: *mut SapflowVtProbe);
        fn sapflow_vt_create(
            real_time: bool,
            source_codec: u8,
            sps_ptr: *const u8,
            sps_len: usize,
            pps_ptr: *const u8,
            pps_len: usize,
            vps_ptr: *const u8,
            vps_len: usize,
            renditions_ptr: *const SapflowVtRenditionSpec,
            renditions_len: usize,
            out_ctx: *mut *mut c_void,
        ) -> i32;
        fn sapflow_vt_decode(
            ctx_ptr: *mut c_void,
            frame_ptr: *const u8,
            frame_len: usize,
            pts_90khz: i64,
            dts_90khz: i64,
            token: u64,
            out_has_picture: *mut bool,
        ) -> i32;
        fn sapflow_vt_encode(
            ctx_ptr: *mut c_void,
            token: u64,
            pts_90khz: i64,
            clock_offset: i64,
            force_keyframe: bool,
            wait_ns: i64,
        ) -> bool;
        fn sapflow_vt_discard(ctx_ptr: *mut c_void, token: u64);
        fn sapflow_vt_collect(
            ctx_ptr: *mut c_void,
            out_packets_ptr: *mut *mut SapflowVtEncodedPacket,
            out_packets_len: *mut usize,
        ) -> i32;
        fn sapflow_vt_flush(
            ctx_ptr: *mut c_void,
            wait_ns: i64,
            out_packets_ptr: *mut *mut SapflowVtEncodedPacket,
            out_packets_len: *mut usize,
        ) -> i32;
        fn sapflow_vt_stats(ctx_ptr: *mut c_void, out_stats: *mut SapflowVtStats) -> i32;
        fn sapflow_vt_packets_free(packets_ptr: *mut SapflowVtEncodedPacket, packets_len: usize);
        fn sapflow_vt_destroy(ctx_ptr: *mut c_void);
    }

    pub(crate) fn probe() -> HardwareCapabilities {
        let mut raw = SapflowVtProbe::default();
        // Safety: writes only to stack-owned `raw`.
        unsafe { sapflow_vt_probe(&mut raw) };
        let iosurface_zero_copy = raw.h264_hw_decode || raw.hevc_hw_decode;
        HardwareCapabilities {
            backend: if iosurface_zero_copy && (raw.h264_hw_encode || raw.hevc_hw_encode) {
                BackendKind::VideoToolboxMetal
            } else {
                BackendKind::Unavailable
            },
            metal_compatible_surfaces: raw.metal_device && iosurface_zero_copy,
            iosurface_zero_copy,
            h264_hw_decode: raw.h264_hw_decode,
            hevc_hw_decode: raw.hevc_hw_decode,
            av1_hw_decode: raw.av1_hw_decode,
            h264_hw_encode: raw.h264_hw_encode,
            hevc_hw_encode: raw.hevc_hw_encode,
        }
    }

    fn status_err(code: i32, init: bool) -> TranscodeError {
        match code {
            1 => TranscodeError::NullPointer,
            2 => TranscodeError::InvalidConfig,
            3 => TranscodeError::InvalidLadder,
            4 => TranscodeError::FrameTooLarge,
            5 => TranscodeError::UnsupportedCodec,
            6 => TranscodeError::UnsupportedBackend,
            _ if init => TranscodeError::BackendInitFailed,
            _ => TranscodeError::BackendExecutionFailed,
        }
    }

    fn convert_packets(
        ptr_raw: *mut SapflowVtEncodedPacket,
        len: usize,
    ) -> Result<Vec<TranscodedSample>, TranscodeError> {
        if ptr_raw.is_null() || len == 0 {
            return Ok(Vec::new());
        }
        // Safety: `ptr_raw` points to `len` elements allocated by `vt_drain_packets`
        // and freed immediately afterward via `sapflow_vt_packets_free`.
        let slice_raw = unsafe { slice::from_raw_parts(ptr_raw, len) };
        let mut out = Vec::with_capacity(len);
        for p in slice_raw {
            let codec = CodecKind::from_wire(p.codec).ok_or(TranscodeError::UnsupportedCodec)?;
            let config_record = if !p.config_ptr.is_null() && p.config_len > 0 {
                if p.config_len > MAX_CONFIG_BYTES {
                    unsafe { sapflow_vt_packets_free(ptr_raw, len) };
                    return Err(TranscodeError::ConfigTooLarge);
                }
                let s = unsafe { slice::from_raw_parts(p.config_ptr, p.config_len) };
                Some(s.to_vec())
            } else {
                None
            };
            if p.data_ptr.is_null() || p.data_len == 0 || p.data_len > MAX_FRAME_BYTES {
                unsafe { sapflow_vt_packets_free(ptr_raw, len) };
                return Err(TranscodeError::BackendExecutionFailed);
            }
            let sample_data = unsafe { slice::from_raw_parts(p.data_ptr, p.data_len) }.to_vec();
            out.push(TranscodedSample {
                rendition_index: p.rendition_index,
                codec,
                config_record,
                sample_data,
                pts_90khz: p.pts_90khz,
                dts_90khz: p.dts_90khz,
                keyframe: p.keyframe,
            });
        }
        unsafe { sapflow_vt_packets_free(ptr_raw, len) };
        Ok(out)
    }

    pub(crate) struct VtBridgeHandle {
        raw: *mut c_void,
    }

    // Safety: `SapflowVtCtx` synchronises internal state via `@synchronized(ctx)`,
    // `sapflow_vt_destroy` stops its queues and callbacks before releasing it,
    // and Rust requires `&mut TranscodeSession` for all mutating operations.
    unsafe impl Send for VtBridgeHandle {}

    impl Drop for VtBridgeHandle {
        fn drop(&mut self) {
            if !self.raw.is_null() {
                unsafe { sapflow_vt_destroy(self.raw) };
                self.raw = ptr::null_mut();
            }
        }
    }

    impl VtBridgeHandle {
        pub(crate) fn create(
            mode: SessionMode,
            src: &ValidatedSourceConfig,
            renditions: &[RenditionSpec],
        ) -> Result<Self, TranscodeError> {
            let specs: Vec<SapflowVtRenditionSpec> = renditions
                .iter()
                .map(|r| SapflowVtRenditionSpec {
                    codec: r.codec.to_wire(),
                    width: r.width,
                    height: r.height,
                    bitrate_bps: r.bitrate_bps,
                    fps: r.fps,
                    keyframe_interval_frames: r.keyframe_interval_frames,
                    allow_b_frames: r.allow_b_frames,
                })
                .collect();
            let (vps_ptr, vps_len) = match src.vps.as_ref() {
                Some(v) => (v.as_ptr(), v.len()),
                None => (ptr::null(), 0),
            };
            let mut raw = ptr::null_mut();
            let rc = unsafe {
                sapflow_vt_create(
                    mode == SessionMode::Live,
                    src.codec.to_wire(),
                    src.sps.as_ptr(),
                    src.sps.len(),
                    src.pps.as_ptr(),
                    src.pps.len(),
                    vps_ptr,
                    vps_len,
                    specs.as_ptr(),
                    specs.len(),
                    &mut raw,
                )
            };
            if rc != 0 || raw.is_null() {
                return Err(status_err(rc, true));
            }
            Ok(Self { raw })
        }
    }

    /// The time left until `deadline`, or a negative number to wait for ever.
    fn wait_ns(deadline: Option<Instant>) -> i64 {
        deadline.map_or(-1, |deadline| {
            let left = deadline.saturating_duration_since(Instant::now());
            i64::try_from(left.as_nanos()).unwrap_or(i64::MAX)
        })
    }

    impl Backend for VtBridgeHandle {
        fn decode(
            &mut self,
            frame: &[u8],
            pts_90khz: i64,
            dts_90khz: i64,
            token: u64,
        ) -> Result<bool, TranscodeError> {
            let mut has_picture = false;
            let rc = unsafe {
                sapflow_vt_decode(
                    self.raw,
                    frame.as_ptr(),
                    frame.len(),
                    pts_90khz,
                    dts_90khz,
                    token,
                    &mut has_picture,
                )
            };
            if rc != 0 {
                return Err(status_err(rc, false));
            }
            Ok(has_picture)
        }

        fn encode(&mut self, picture: Picture, deadline: Option<Instant>) -> bool {
            unsafe {
                sapflow_vt_encode(
                    self.raw,
                    picture.token,
                    picture.pts_90khz,
                    picture.clock_offset,
                    picture.force_keyframe,
                    wait_ns(deadline),
                )
            }
        }

        fn discard(&mut self, token: u64) {
            unsafe { sapflow_vt_discard(self.raw, token) };
        }

        fn collect(&mut self) -> Result<Vec<TranscodedSample>, TranscodeError> {
            let mut pkt_ptr = ptr::null_mut();
            let mut pkt_len = 0usize;
            let rc = unsafe { sapflow_vt_collect(self.raw, &mut pkt_ptr, &mut pkt_len) };
            let packets = convert_packets(pkt_ptr, pkt_len)?;
            if rc != 0 {
                return Err(status_err(rc, false));
            }
            Ok(packets)
        }

        fn flush(
            &mut self,
            deadline: Option<Instant>,
        ) -> Result<Vec<TranscodedSample>, TranscodeError> {
            let mut pkt_ptr = ptr::null_mut();
            let mut pkt_len = 0usize;
            let wait_ns = wait_ns(deadline);
            let rc = unsafe { sapflow_vt_flush(self.raw, wait_ns, &mut pkt_ptr, &mut pkt_len) };
            let packets = convert_packets(pkt_ptr, pkt_len)?;
            if rc != 0 {
                return Err(status_err(rc, false));
            }
            Ok(packets)
        }

        fn telemetry(&self) -> SessionTelemetry {
            let mut st = SapflowVtStats::default();
            let rc = unsafe { sapflow_vt_stats(self.raw, &mut st) };
            if rc != 0 {
                return SessionTelemetry::default();
            }
            SessionTelemetry {
                frames_decoded: st.frames_decoded,
                frames_encoded: st.frames_encoded,
                backend_calls: st.backend_calls,
                gpu_surface_transfers: st.gpu_surface_transfers,
                hardware_accelerated: st.hardware_accelerated,
                zero_copy_surface: st.zero_copy_surface,
                metal_compatible_surfaces: st.metal_compatible_surfaces,
                real_time_encoding: st.real_time_encoding,
                ..SessionTelemetry::default()
            }
        }
    }
}

#[cfg(target_os = "macos")]
pub(crate) use macos_vt::VtBridgeHandle;

#[cfg(target_os = "macos")]
pub(crate) fn probe_macos_capabilities() -> HardwareCapabilities {
    macos_vt::probe()
}

#[cfg(not(target_os = "macos"))]
pub(crate) struct VtBridgeHandle;

#[cfg(not(target_os = "macos"))]
impl VtBridgeHandle {
    pub(crate) fn create(
        _mode: SessionMode,
        _src: &ValidatedSourceConfig,
        _renditions: &[RenditionSpec],
    ) -> Result<Self, TranscodeError> {
        Err(TranscodeError::UnsupportedBackend)
    }
}

#[cfg(not(target_os = "macos"))]
impl Backend for VtBridgeHandle {
    fn decode(
        &mut self,
        _frame: &[u8],
        _pts_90khz: i64,
        _dts_90khz: i64,
        _token: u64,
    ) -> Result<bool, TranscodeError> {
        Err(TranscodeError::UnsupportedBackend)
    }

    fn encode(&mut self, _picture: Picture, _deadline: Option<Instant>) -> bool {
        false
    }

    fn discard(&mut self, _token: u64) {}

    fn collect(&mut self) -> Result<Vec<TranscodedSample>, TranscodeError> {
        Err(TranscodeError::UnsupportedBackend)
    }

    fn flush(
        &mut self,
        _deadline: Option<Instant>,
    ) -> Result<Vec<TranscodedSample>, TranscodeError> {
        Err(TranscodeError::UnsupportedBackend)
    }

    fn telemetry(&self) -> SessionTelemetry {
        SessionTelemetry::default()
    }
}

#[cfg(all(test, target_os = "macos"))]
mod tests {
    use super::*;

    /// An `avcC` record for a small Main profile source.
    const AVCC: [u8; 40] = [
        1, 0x4d, 0x40, 0x0d, 0xff, 0xe1, 0, 25, 0x67, 0x4d, 0x40, 0x0d, 0xec, 0xa0, 0xa0, 0xcf,
        0xcf, 0x80, 0x88, 0x00, 0x00, 0x03, 0x00, 0x08, 0x00, 0x00, 0x03, 0x01, 0xe0, 0x78, 0xa1,
        0x4c, 0xb0, 1, 0, 4, 0x68, 0xef, 0xbc, 0x80,
    ];

    /// Whether to run a hardware test. `SAPFLOW_REQUIRE_HARDWARE` turns a skip
    /// into a failure.
    fn has_hardware() -> bool {
        let found = crate::probe_capabilities().backend == BackendKind::VideoToolboxMetal;
        assert!(
            found || std::env::var_os("SAPFLOW_REQUIRE_HARDWARE").is_none(),
            "SAPFLOW_REQUIRE_HARDWARE set but hardware transcoding is unavailable"
        );
        found
    }

    /// One rendition the size of the source.
    fn rendition() -> SapflowTranscodeRendition {
        let source = crate::validate_source_config(CodecKind::H264, &AVCC).expect("valid avcC");
        SapflowTranscodeRendition {
            id: 0,
            codec: CodecKind::H264.to_wire(),
            width: source.width,
            height: source.height,
            bitrate_bps: 1_000_000,
            fps: 30,
            keyframe_interval_frames: 60,
            allow_b_frames: false,
        }
    }

    /// What a caller has left after freeing an earlier batch.
    fn freed_batch() -> SapflowTranscodeBatch {
        SapflowTranscodeBatch {
            packets_ptr: ptr::dangling_mut(),
            packets_len: 1,
        }
    }

    #[test]
    fn a_missing_session_empties_the_batch() {
        let frame = [0u8; 4];
        let submit = |batch: &mut SapflowTranscodeBatch| {
            let none = ptr::null_mut();
            sapflow_transcode_session_submit(none, frame.as_ptr(), 4, 0, 0, false, batch)
        };
        let flush = |batch: &mut SapflowTranscodeBatch| {
            sapflow_transcode_session_flush(ptr::null_mut(), batch)
        };
        for call in [&submit as &dyn Fn(&mut _) -> _, &flush] {
            let mut batch = freed_batch();
            assert_eq!(call(&mut batch), SapflowTranscodeStatus::NullPointer);
            assert!(batch.packets_ptr.is_null() && batch.packets_len == 0);
        }
    }

    #[test]
    fn macos_a_refused_frame_empties_the_batch_and_passes_on_its_keyframe() {
        if !has_hardware() {
            return;
        }
        let frame = [0u8; 4];
        for (frame_ptr, len, refusal) in [
            (ptr::null(), 0, SapflowTranscodeStatus::NullPointer),
            (frame.as_ptr(), 0, SapflowTranscodeStatus::FrameTooLarge),
            (
                frame.as_ptr(),
                MAX_FRAME_BYTES + 1,
                SapflowTranscodeStatus::FrameTooLarge,
            ),
        ] {
            let mut handle = ptr::null_mut();
            let opened = sapflow_transcode_session_create(
                CodecKind::H264.to_wire(),
                AVCC.as_ptr(),
                AVCC.len(),
                &rendition(),
                1,
                &mut handle,
            );
            assert_eq!(opened, SapflowTranscodeStatus::Ok);
            // Safety: the call above returned a live session, which is freed below.
            let session = || unsafe { &*handle.cast::<TranscodeSession>() };
            for force in [false, true] {
                let mut batch = freed_batch();
                let status = sapflow_transcode_session_submit(
                    handle, frame_ptr, len, 0, 0, force, &mut batch,
                );
                assert_eq!(status, refusal);
                assert!(batch.packets_ptr.is_null() && batch.packets_len == 0);
                assert_eq!(session().pipeline.owes_keyframe(), force);
            }
            sapflow_transcode_session_free(handle);
        }
    }

    /// Whether the encoders of a session opened by `open` run in real time.
    fn real_time_after(
        open: impl FnOnce(*const SapflowTranscodeRendition, *mut *mut c_void) -> SapflowTranscodeStatus,
    ) -> bool {
        let mut handle = ptr::null_mut();
        assert_eq!(open(&rendition(), &mut handle), SapflowTranscodeStatus::Ok);
        // Safety: the call above returned a live session, which is freed below.
        let telemetry = unsafe { &*handle.cast::<TranscodeSession>() }.telemetry();
        sapflow_transcode_session_free(handle);
        telemetry.real_time_encoding
    }

    #[test]
    fn macos_c_callers_choose_the_mode() {
        if !has_hardware() {
            return;
        }
        let codec = CodecKind::H264.to_wire();
        assert!(real_time_after(|rendition, out| {
            sapflow_transcode_session_create(codec, AVCC.as_ptr(), AVCC.len(), rendition, 1, out)
        }));
        for (mode, real_time) in [(0, true), (1, false)] {
            let opened = real_time_after(|rendition, out| {
                sapflow_transcode_session_create_with_mode(
                    mode,
                    codec,
                    AVCC.as_ptr(),
                    AVCC.len(),
                    rendition,
                    1,
                    out,
                )
            });
            assert_eq!(opened, real_time, "mode {mode}");
        }
    }
}
