#ifndef SAPFLOW_TRANSCODE_H
#define SAPFLOW_TRANSCODE_H

#include <stdbool.h>
#include <stddef.h>
#include <stdint.h>

#ifdef __cplusplus
extern "C" {
#endif

typedef enum SapflowTranscodeStatus {
    SAPFLOW_TRANSCODE_OK = 0,
    SAPFLOW_TRANSCODE_NULL_POINTER = 1,
    SAPFLOW_TRANSCODE_INVALID_CONFIG = 2,
    SAPFLOW_TRANSCODE_INVALID_LADDER = 3,
    SAPFLOW_TRANSCODE_FRAME_TOO_LARGE = 4,
    SAPFLOW_TRANSCODE_UNSUPPORTED_CODEC = 5,
    SAPFLOW_TRANSCODE_UNSUPPORTED_BACKEND = 6,
    SAPFLOW_TRANSCODE_BACKEND_FAILED = 7,
    SAPFLOW_TRANSCODE_PANIC = 8
} SapflowTranscodeStatus;

typedef enum SapflowTranscodeCodec {
    SAPFLOW_TRANSCODE_CODEC_H264 = 1,
    SAPFLOW_TRANSCODE_CODEC_HEVC = 2,
    SAPFLOW_TRANSCODE_CODEC_AV1 = 3
} SapflowTranscodeCodec;

typedef enum SapflowTranscodeBackend {
    SAPFLOW_TRANSCODE_BACKEND_UNAVAILABLE = 0,
    SAPFLOW_TRANSCODE_BACKEND_VIDEOTOOLBOX_METAL = 1,
    SAPFLOW_TRANSCODE_BACKEND_VAAPI_VULKAN = 2,
    SAPFLOW_TRANSCODE_BACKEND_MEDIACODEC_SURFACE = 3
} SapflowTranscodeBackend;

// LIVE is for frames that arrive as they are captured. FILE is for a source that
// is already complete: the job finishes as soon as it can.
typedef enum SapflowTranscodeMode {
    SAPFLOW_TRANSCODE_MODE_LIVE = 0,
    SAPFLOW_TRANSCODE_MODE_FILE = 1
} SapflowTranscodeMode;

typedef struct SapflowTranscodeCapabilities {
    uint8_t backend;
    bool metal_compatible_surfaces;
    bool iosurface_zero_copy;
    bool h264_hw_decode;
    bool hevc_hw_decode;
    bool av1_hw_decode;
    bool h264_hw_encode;
    bool hevc_hw_encode;
} SapflowTranscodeCapabilities;

typedef struct SapflowTranscodeRendition {
    uint8_t id;
    uint8_t codec;
    uint16_t width;
    uint16_t height;
    uint32_t bitrate_bps;
    uint16_t fps;
    uint16_t keyframe_interval_frames;
    // Not ready for use: some samples then have a decode time later than their
    // presentation time.
    bool allow_b_frames;
} SapflowTranscodeRendition;

typedef struct SapflowTranscodeTelemetry {
    uint64_t frames_decoded;
    uint64_t frames_encoded;
    uint64_t backend_calls;
    uint64_t gpu_surface_transfers;
    uint64_t frames_dropped_late;
    bool hardware_accelerated;
    bool zero_copy_surface;
    bool metal_compatible_surfaces;
} SapflowTranscodeTelemetry;

typedef struct SapflowTranscodePacket {
    uint16_t rendition_index;
    uint8_t codec;
    bool keyframe;
    int64_t pts_90khz;
    int64_t dts_90khz;
    uint8_t *config_ptr;
    size_t config_len;
    uint8_t *data_ptr;
    size_t data_len;
} SapflowTranscodePacket;

typedef struct SapflowTranscodeBatch {
    SapflowTranscodePacket *packets_ptr;
    size_t packets_len;
} SapflowTranscodeBatch;

SapflowTranscodeCapabilities sapflow_transcode_probe(void);

// Opens a session in SAPFLOW_TRANSCODE_MODE_LIVE. `out_handle` is overwritten, and
// is null after a failure.
SapflowTranscodeStatus sapflow_transcode_session_create(
    uint8_t source_codec,
    const uint8_t *source_config_ptr,
    size_t source_config_len,
    const SapflowTranscodeRendition *renditions_ptr,
    size_t renditions_len,
    void **out_handle);

// As above, with a SapflowTranscodeMode. An unknown mode is
// SAPFLOW_TRANSCODE_INVALID_CONFIG.
SapflowTranscodeStatus sapflow_transcode_session_create_with_mode(
    uint8_t mode,
    uint8_t source_codec,
    const uint8_t *source_config_ptr,
    size_t source_config_len,
    const SapflowTranscodeRendition *renditions_ptr,
    size_t renditions_len,
    void **out_handle);

// Takes frames in decode order. `dts_90khz` must rise from frame to frame and be
// no later than `pts_90khz`, nor more than a minute earlier. Every rendition comes
// out in presentation order. A frame is held until `dts_90khz` reaches its
// presentation time, and no more than 16 are held.
//
// When the times jump back by more than half a second, or ahead by more than a
// minute, the frame starts a new timeline. Every earlier frame is then finished,
// and the first frame of the new timeline to be shown is a keyframe.
//
// Any other frame that has missed its place is left out of every rendition. So is
// one whose presentation time leaps ahead by more than a minute without its decode
// time, or is over 198 years from zero. The call still succeeds, and
// `frames_dropped_late` counts them.
//
// With `force_keyframe` this frame is a keyframe in every rendition. If it cannot
// be encoded, the next frame that is encoded takes the keyframe over.
//
// Returns the output samples that are ready, which may belong to earlier frames.
// Scaling and encoding continue after this returns, so their failures are
// reported by a later submit or by flush. An encoder that has stopped is waited
// for about five seconds. A failed scale or encode discards the samples that were
// ready. Samples already on their way may then not decode, up to the next
// keyframe, which is the next frame encoded. A frame that does not decode loses
// no samples, but the decoder may refuse later ones until the source's next
// keyframe.
//
// `out_batch` is overwritten, so free the last one first. It is empty after a
// failure.
SapflowTranscodeStatus sapflow_transcode_session_submit(
    void *handle,
    const uint8_t *frame_ptr,
    size_t frame_len,
    int64_t pts_90khz,
    int64_t dts_90khz,
    bool force_keyframe,
    SapflowTranscodeBatch *out_batch);

// Finishes every frame sent so far, however long the encoders take. The next
// frame may have any timestamp, and the first one shown after this is a keyframe.
// After a failure, flush again for any samples that were not lost.
// `out_batch` is overwritten, as in submit.
SapflowTranscodeStatus sapflow_transcode_session_flush(
    void *handle,
    SapflowTranscodeBatch *out_batch);

SapflowTranscodeStatus sapflow_transcode_session_telemetry(
    const void *handle,
    SapflowTranscodeTelemetry *out_telemetry);

void sapflow_transcode_batch_free(SapflowTranscodeBatch batch);

// Waits for the frames already queued, however long the encoders take.
void sapflow_transcode_session_free(void *handle);

#ifdef __cplusplus
}
#endif

#endif
