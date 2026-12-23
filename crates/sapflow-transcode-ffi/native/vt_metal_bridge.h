#ifndef SAPFLOW_VT_METAL_BRIDGE_H
#define SAPFLOW_VT_METAL_BRIDGE_H

#include <stdbool.h>
#include <stddef.h>
#include <stdint.h>

typedef struct SapflowVtProbe {
    bool metal_device;
    bool h264_hw_decode;
    bool hevc_hw_decode;
    bool av1_hw_decode;
    bool h264_hw_encode;
    bool hevc_hw_encode;
} SapflowVtProbe;

typedef struct SapflowVtRenditionSpec {
    uint8_t codec; /* 1 = H264, 2 = HEVC */
    uint16_t width;
    uint16_t height;
    uint32_t bitrate_bps;
    uint16_t fps;
    uint16_t keyframe_interval_frames;
    bool allow_b_frames;
} SapflowVtRenditionSpec;

typedef struct SapflowVtEncodedPacket {
    uint16_t rendition_index;
    uint8_t codec;
    bool keyframe;
    int64_t pts_90khz;
    int64_t dts_90khz;
    uint8_t *config_ptr;
    size_t config_len;
    uint8_t *data_ptr;
    size_t data_len;
} SapflowVtEncodedPacket;

typedef struct SapflowVtStats {
    uint64_t frames_decoded;
    uint64_t frames_encoded;
    uint64_t backend_calls;
    uint64_t gpu_surface_transfers;
    bool hardware_accelerated;
    bool zero_copy_surface;
    bool metal_compatible_surfaces;
    bool real_time_encoding;
} SapflowVtStats;

void sapflow_vt_probe(SapflowVtProbe *out_probe);

/* `real_time` asks every encoder to pace itself for live frames. Clear it when
   the whole source is already available. */
int32_t sapflow_vt_create(
    bool real_time,
    uint8_t source_codec,
    const uint8_t *sps_ptr,
    size_t sps_len,
    const uint8_t *pps_ptr,
    size_t pps_len,
    const uint8_t *vps_ptr,
    size_t vps_len,
    const SapflowVtRenditionSpec *renditions_ptr,
    size_t renditions_len,
    void **out_ctx);

/* Decodes one frame before returning. If `out_has_picture` is set, the surface
   is kept under `token` until sapflow_vt_encode or sapflow_vt_discard takes it. */
int32_t sapflow_vt_decode(
    void *ctx_ptr,
    const uint8_t *frame_ptr,
    size_t frame_len,
    int64_t pts_90khz,
    int64_t dts_90khz,
    uint64_t token,
    bool *out_has_picture);

/* Queues a kept surface on every rendition. The encoders are given `pts_90khz`
   plus `clock_offset`, which must rise from call to call, and the offset is taken
   off again from the packet's times. Waits up to `wait_ns` in all for room, or
   without limit if it is negative. Returns false if any rendition could not take
   the surface, and the next collect or flush then reports the failure. */
bool sapflow_vt_encode(
    void *ctx_ptr,
    uint64_t token,
    int64_t pts_90khz,
    int64_t clock_offset,
    bool force_keyframe,
    int64_t wait_ns);

/* Releases a kept surface without encoding it. */
void sapflow_vt_discard(void *ctx_ptr, uint64_t token);

int32_t sapflow_vt_collect(
    void *ctx_ptr,
    SapflowVtEncodedPacket **out_packets_ptr,
    size_t *out_packets_len);

/* Finishes every queued surface and takes the packets. A rendition that is not
   done after `wait_ns` is reported as a failure. A negative wait has no limit. */
int32_t sapflow_vt_flush(
    void *ctx_ptr,
    int64_t wait_ns,
    SapflowVtEncodedPacket **out_packets_ptr,
    size_t *out_packets_len);

int32_t sapflow_vt_stats(void *ctx_ptr, SapflowVtStats *out_stats);

void sapflow_vt_packets_free(SapflowVtEncodedPacket *packets_ptr, size_t packets_len);

void sapflow_vt_destroy(void *ctx_ptr);

#endif
