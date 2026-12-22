#[cfg(not(target_os = "macos"))]
use crate::BackendKind;
use crate::HardwareCapabilities;

/// Probes the local host's hardware transcoding capabilities.
pub fn probe_capabilities() -> HardwareCapabilities {
    #[cfg(target_os = "macos")]
    {
        crate::capi::probe_macos_capabilities()
    }
    #[cfg(target_os = "linux")]
    {
        // Linux VA-API / Vulkan Video probe entry point (planned Stage 2b).
        HardwareCapabilities {
            backend: BackendKind::VaapiVulkan,
            metal_compatible_surfaces: false,
            iosurface_zero_copy: false,
            h264_hw_decode: false,
            hevc_hw_decode: false,
            av1_hw_decode: false,
            h264_hw_encode: false,
            hevc_hw_encode: false,
        }
    }
    #[cfg(target_os = "android")]
    {
        // Android AMediaCodec + AHardwareBuffer surface probe entry point (planned Stage 2c).
        HardwareCapabilities {
            backend: BackendKind::MediaCodecSurface,
            metal_compatible_surfaces: false,
            iosurface_zero_copy: false,
            h264_hw_decode: false,
            hevc_hw_decode: false,
            av1_hw_decode: false,
            h264_hw_encode: false,
            hevc_hw_encode: false,
        }
    }
    #[cfg(not(any(target_os = "macos", target_os = "linux", target_os = "android")))]
    {
        HardwareCapabilities {
            backend: BackendKind::Unavailable,
            metal_compatible_surfaces: false,
            iosurface_zero_copy: false,
            h264_hw_decode: false,
            hevc_hw_decode: false,
            av1_hw_decode: false,
            h264_hw_encode: false,
            hevc_hw_encode: false,
        }
    }
}
