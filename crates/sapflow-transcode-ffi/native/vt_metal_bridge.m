#import "vt_metal_bridge.h"

#import <CoreFoundation/CoreFoundation.h>
#import <CoreMedia/CoreMedia.h>
#import <CoreVideo/CoreVideo.h>
#import <Foundation/Foundation.h>
#import <IOSurface/IOSurface.h>
#import <Metal/Metal.h>
#import <VideoToolbox/VideoToolbox.h>

#include <stdlib.h>
#include <string.h>

static const int32_t VT_STATUS_OK = 0;
static const int32_t VT_STATUS_NULL = 1;
static const int32_t VT_STATUS_INVALID_CONFIG = 2;
static const int32_t VT_STATUS_INVALID_LADDER = 3;
static const int32_t VT_STATUS_INVALID_FRAME = 4;
static const int32_t VT_STATUS_UNSUPPORTED_CODEC = 5;
static const int32_t VT_STATUS_UNSUPPORTED_BACKEND = 6;
static const int32_t VT_STATUS_BACKEND_FAILED = 7;

// Each output size scales and encodes on its own serial queue. The depth bounds
// how many decoded surfaces a slow output can hold.
static const intptr_t VT_SLOT_QUEUE_DEPTH = 4;

static dispatch_time_t vt_deadline(int64_t wait_ns) {
    return wait_ns < 0 ? DISPATCH_TIME_FOREVER : dispatch_time(DISPATCH_TIME_NOW, wait_ns);
}

static CMVideoCodecType vt_codec_type(uint8_t codec) {
    if (codec == 1) {
        return kCMVideoCodecType_H264;
    }
    if (codec == 2) {
        return kCMVideoCodecType_HEVC;
    }
    return 0;
}

static bool vt_has_hw_encoder_for(CMVideoCodecType target_codec) {
    CFArrayRef list = NULL;
    OSStatus err = VTCopyVideoEncoderList(NULL, &list);
    if (err != noErr || list == NULL) {
        return false;
    }
    bool found = false;
    CFIndex count = CFArrayGetCount(list);
    for (CFIndex i = 0; i < count; i++) {
        CFDictionaryRef entry = (CFDictionaryRef)CFArrayGetValueAtIndex(list, i);
        if (entry == NULL || CFGetTypeID(entry) != CFDictionaryGetTypeID()) {
            continue;
        }
        CFNumberRef codecNum = (CFNumberRef)CFDictionaryGetValue(entry, kVTVideoEncoderList_CodecType);
        if (codecNum == NULL) {
            continue;
        }
        int32_t codecVal = 0;
        if (!CFNumberGetValue(codecNum, kCFNumberSInt32Type, &codecVal)) {
            continue;
        }
        if ((CMVideoCodecType)codecVal != target_codec) {
            continue;
        }
        CFBooleanRef hwFlag = (CFBooleanRef)CFDictionaryGetValue(entry, kVTVideoEncoderList_IsHardwareAccelerated);
        if (hwFlag != NULL && CFBooleanGetValue(hwFlag)) {
            found = true;
            break;
        }
    }
    CFRelease(list);
    return found;
}

static CFMutableDictionaryRef vt_create_iosurface_metal_attrs(int32_t width, int32_t height, bool include_dims) {
    CFMutableDictionaryRef dict = CFDictionaryCreateMutable(
        kCFAllocatorDefault,
        0,
        &kCFTypeDictionaryKeyCallBacks,
        &kCFTypeDictionaryValueCallBacks);
    if (dict == NULL) {
        return NULL;
    }
    OSType nv12 = kCVPixelFormatType_420YpCbCr8BiPlanarVideoRange;
    CFNumberRef pixFmt = CFNumberCreate(kCFAllocatorDefault, kCFNumberSInt32Type, &nv12);
    CFDictionaryRef emptySurfaceProps = CFDictionaryCreate(
        kCFAllocatorDefault,
        NULL,
        NULL,
        0,
        &kCFTypeDictionaryKeyCallBacks,
        &kCFTypeDictionaryValueCallBacks);
    if (pixFmt != NULL) {
        CFDictionarySetValue(dict, kCVPixelBufferPixelFormatTypeKey, pixFmt);
        CFRelease(pixFmt);
    }
    if (emptySurfaceProps != NULL) {
        CFDictionarySetValue(dict, kCVPixelBufferIOSurfacePropertiesKey, emptySurfaceProps);
        CFRelease(emptySurfaceProps);
    }
    CFDictionarySetValue(dict, kCVPixelBufferMetalCompatibilityKey, kCFBooleanTrue);
    if (include_dims && width > 0 && height > 0) {
        CFNumberRef wNum = CFNumberCreate(kCFAllocatorDefault, kCFNumberSInt32Type, &width);
        CFNumberRef hNum = CFNumberCreate(kCFAllocatorDefault, kCFNumberSInt32Type, &height);
        if (wNum != NULL) {
            CFDictionarySetValue(dict, kCVPixelBufferWidthKey, wNum);
            CFRelease(wNum);
        }
        if (hNum != NULL) {
            CFDictionarySetValue(dict, kCVPixelBufferHeightKey, hNum);
            CFRelease(hNum);
        }
    }
    return dict;
}

static bool vt_session_bool_property(VTSessionRef session, CFStringRef key) {
    CFBooleanRef val = NULL;
    OSStatus err = VTSessionCopyProperty(session, key, kCFAllocatorDefault, &val);
    if (err != noErr || val == NULL) {
        return false;
    }
    bool res = (CFGetTypeID(val) == CFBooleanGetTypeID()) && CFBooleanGetValue(val);
    CFRelease(val);
    return res;
}

static NSData *vt_extract_sample_config(CMSampleBufferRef sampleBuffer, uint8_t codec) {
    CMFormatDescriptionRef fmt = CMSampleBufferGetFormatDescription(sampleBuffer);
    if (fmt == NULL) {
        return nil;
    }
    NSDictionary *ext = (__bridge NSDictionary *)CMFormatDescriptionGetExtensions(fmt);
    NSDictionary *atoms = ext[(__bridge NSString *)kCMFormatDescriptionExtension_SampleDescriptionExtensionAtoms];
    if ([atoms isKindOfClass:[NSDictionary class]]) {
        NSString *atomKey = (codec == 1) ? @"avcC" : @"hvcC";
        NSData *atomData = atoms[atomKey];
        if ([atomData isKindOfClass:[NSData class]] && atomData.length > 0) {
            return atomData;
        }
    }
    return nil;
}

@class SapflowVtCtx;

@interface SapflowVtEncoderSlot : NSObject
@property (nonatomic, assign) uint16_t index;
@property (nonatomic, assign) uint8_t codec;
@property (nonatomic, assign) uint16_t width;
@property (nonatomic, assign) uint16_t height;
@property (nonatomic, assign) VTCompressionSessionRef encoder;
@property (nonatomic, assign) CVPixelBufferPoolRef fallbackPool;
@property (nonatomic, assign) VTPixelTransferSessionRef transfer;
@property (nonatomic, strong) dispatch_queue_t queue;
@property (nonatomic, strong) dispatch_semaphore_t queueSpace;
@property (nonatomic, assign) bool hwAccelerated;
// Frames between scheduled keyframes, and frames queued since the last one.
@property (nonatomic, assign) uint32_t keyframeInterval;
@property (nonatomic, assign) uint32_t framesSinceKeyframe;
@property (nonatomic, strong) NSData *lastConfig;
@property (nonatomic, weak) SapflowVtCtx *owner;
@end

@implementation SapflowVtEncoderSlot
- (void)dealloc {
    if (_fallbackPool != NULL) {
        CVPixelBufferPoolRelease(_fallbackPool);
        _fallbackPool = NULL;
    }
    if (_transfer != NULL) {
        VTPixelTransferSessionInvalidate(_transfer);
        CFRelease(_transfer);
        _transfer = NULL;
    }
    if (_encoder != NULL) {
        VTCompressionSessionInvalidate(_encoder);
        CFRelease(_encoder);
        _encoder = NULL;
    }
}
@end

@interface SapflowVtCtx : NSObject
@property (nonatomic, assign) uint8_t sourceCodec;
@property (nonatomic, assign) uint16_t sourceWidth;
@property (nonatomic, assign) uint16_t sourceHeight;
@property (nonatomic, assign) CMVideoFormatDescriptionRef sourceFormat;
@property (nonatomic, assign) VTDecompressionSessionRef decoder;
@property (nonatomic, strong) NSMutableArray<SapflowVtEncoderSlot *> *slots;
@property (nonatomic, strong) NSMutableArray<NSValue *> *pendingPackets;
// Decoded surfaces waiting for their turn, keyed by the caller's token.
@property (nonatomic, strong) NSMutableDictionary<NSNumber *, id> *decodedSurfaces;
@property (nonatomic, assign) uint64_t framesDecoded;
@property (nonatomic, assign) uint64_t framesEncoded;
@property (nonatomic, assign) uint64_t backendCalls;
@property (nonatomic, assign) uint64_t gpuSurfaceTransfers;
@property (nonatomic, assign) bool hwDecode;
@property (nonatomic, assign) bool hwEncodeAll;
@property (nonatomic, assign) bool realTimeEncodeAll;
@property (nonatomic, assign) bool metalDevicePresent;
@property (nonatomic, assign) bool zeroCopySeen;
@property (nonatomic, assign) bool lastCallbackFailed;
@property (nonatomic, assign) bool lastDecodeFailed;
@end

@implementation SapflowVtCtx
- (instancetype)init {
    self = [super init];
    if (self) {
        _slots = [NSMutableArray array];
        _pendingPackets = [NSMutableArray array];
        _decodedSurfaces = [NSMutableDictionary dictionary];
    }
    return self;
}

- (void)dealloc {
    if (_decoder != NULL) {
        VTDecompressionSessionInvalidate(_decoder);
        CFRelease(_decoder);
        _decoder = NULL;
    }
    if (_sourceFormat != NULL) {
        CFRelease(_sourceFormat);
        _sourceFormat = NULL;
    }
    for (NSValue *val in _pendingPackets) {
        SapflowVtEncodedPacket *pkt = (SapflowVtEncodedPacket *)val.pointerValue;
        if (pkt != NULL) {
            free(pkt->config_ptr);
            free(pkt->data_ptr);
            free(pkt);
        }
    }
    [_pendingPackets removeAllObjects];
}
@end

static void vt_compression_output_cb(
    void *outputCallbackRefCon,
    void *sourceFrameRefCon,
    OSStatus status,
    VTEncodeInfoFlags infoFlags,
    CMSampleBufferRef sampleBuffer)
{
    SapflowVtEncoderSlot *slot = (__bridge SapflowVtEncoderSlot *)outputCallbackRefCon;
    if (slot == nil) {
        return;
    }
    SapflowVtCtx *ctx = slot.owner;
    if (ctx == nil) {
        return;
    }
    if (status != noErr || sampleBuffer == NULL || !CMSampleBufferDataIsReady(sampleBuffer)) {
        @synchronized(ctx) {
            ctx.lastCallbackFailed = true;
        }
        return;
    }

    bool keyframe = true;
    CFArrayRef attachments = CMSampleBufferGetSampleAttachmentsArray(sampleBuffer, false);
    if (attachments != NULL && CFArrayGetCount(attachments) > 0) {
        CFDictionaryRef dict = (CFDictionaryRef)CFArrayGetValueAtIndex(attachments, 0);
        if (dict != NULL && CFDictionaryContainsKey(dict, kCMSampleAttachmentKey_NotSync)) {
            CFBooleanRef notSync = (CFBooleanRef)CFDictionaryGetValue(dict, kCMSampleAttachmentKey_NotSync);
            if (notSync != NULL && CFBooleanGetValue(notSync)) {
                keyframe = false;
            }
        }
    }

    CMBlockBufferRef block = CMSampleBufferGetDataBuffer(sampleBuffer);
    size_t dataLen = block != NULL ? CMBlockBufferGetDataLength(block) : 0;
    if (dataLen == 0) {
        @synchronized(ctx) {
            ctx.lastCallbackFailed = true;
        }
        return;
    }

    uint8_t *dataBuf = (uint8_t *)malloc(dataLen);
    if (dataBuf == NULL) {
        @synchronized(ctx) {
            ctx.lastCallbackFailed = true;
        }
        return;
    }
    OSStatus copyErr = CMBlockBufferCopyDataBytes(block, 0, dataLen, dataBuf);
    if (copyErr != noErr) {
        free(dataBuf);
        @synchronized(ctx) {
            ctx.lastCallbackFailed = true;
        }
        return;
    }

    NSData *configData = nil;
    NSData *extracted = vt_extract_sample_config(sampleBuffer, slot.codec);
    if (extracted != nil && (slot.lastConfig == nil || ![slot.lastConfig isEqualToData:extracted] || keyframe)) {
        slot.lastConfig = extracted;
        configData = extracted;
    }

    uint8_t *cfgBuf = NULL;
    size_t cfgLen = 0;
    if (configData != nil && configData.length > 0) {
        cfgLen = configData.length;
        cfgBuf = (uint8_t *)malloc(cfgLen);
        if (cfgBuf == NULL) {
            free(dataBuf);
            @synchronized(ctx) {
                ctx.lastCallbackFailed = true;
            }
            return;
        }
        memcpy(cfgBuf, configData.bytes, cfgLen);
    }

    CMTime pts = CMSampleBufferGetPresentationTimeStamp(sampleBuffer);
    CMTime dts = CMSampleBufferGetDecodeTimeStamp(sampleBuffer);
    CMTime pts90 = CMTimeConvertScale(pts, 90000, kCMTimeRoundingMethod_RoundHalfAwayFromZero);
    CMTime dts90 = (CMTIME_IS_VALID(dts) && CMTIME_IS_NUMERIC(dts))
        ? CMTimeConvertScale(dts, 90000, kCMTimeRoundingMethod_RoundHalfAwayFromZero)
        : pts90;

    SapflowVtEncodedPacket *pkt = (SapflowVtEncodedPacket *)calloc(1, sizeof(SapflowVtEncodedPacket));
    if (pkt == NULL) {
        free(cfgBuf);
        free(dataBuf);
        @synchronized(ctx) {
            ctx.lastCallbackFailed = true;
        }
        return;
    }
    pkt->rendition_index = slot.index;
    pkt->codec = slot.codec;
    pkt->keyframe = keyframe;
    // Unsigned, because corrupt source times can be large enough to overflow.
    uint64_t clockOffset = (uint64_t)(intptr_t)sourceFrameRefCon;
    pkt->pts_90khz = (int64_t)((uint64_t)pts90.value - clockOffset);
    pkt->dts_90khz = (int64_t)((uint64_t)dts90.value - clockOffset);
    pkt->config_ptr = cfgBuf;
    pkt->config_len = cfgLen;
    pkt->data_ptr = dataBuf;
    pkt->data_len = dataLen;

    @synchronized(ctx) {
        [ctx.pendingPackets addObject:[NSValue valueWithPointer:pkt]];
        ctx.framesEncoded += 1;
    }
}

static void vt_mark_failed(SapflowVtCtx *ctx) {
    @synchronized(ctx) {
        ctx.lastCallbackFailed = true;
    }
}

// Scales one decoded surface to the slot's size, if needed, and submits it for
// encoding. Runs only on `slot.queue`. The output callback receives `clockOffset`.
static void vt_encode_slot(
    SapflowVtCtx *ctx,
    SapflowVtEncoderSlot *slot,
    CVImageBufferRef imageBuffer,
    CMTime encoderTimeStamp,
    int64_t clockOffset,
    bool forceKey)
{
    CVPixelBufferRef scaled = NULL;
    if ((size_t)slot.width != CVPixelBufferGetWidth(imageBuffer)
        || (size_t)slot.height != CVPixelBufferGetHeight(imageBuffer)) {
        CVPixelBufferPoolRef pool = VTCompressionSessionGetPixelBufferPool(slot.encoder);
        if (pool == NULL) {
            pool = slot.fallbackPool;
        }
        if (pool == NULL
            || CVPixelBufferPoolCreatePixelBuffer(kCFAllocatorDefault, pool, &scaled) != kCVReturnSuccess
            || scaled == NULL) {
            vt_mark_failed(ctx);
            return;
        }
        if (VTPixelTransferSessionTransferImage(slot.transfer, imageBuffer, scaled) != noErr
            || CVPixelBufferGetIOSurface(scaled) == NULL) {
            CVPixelBufferRelease(scaled);
            vt_mark_failed(ctx);
            return;
        }
        @synchronized(ctx) {
            ctx.gpuSurfaceTransfers += 1;
        }
    }

    NSDictionary *encFrameProps = forceKey
        ? @{(__bridge NSString *)kVTEncodeFrameOptionKey_ForceKeyFrame: @YES}
        : nil;
    VTEncodeInfoFlags encInfo = 0;
    OSStatus encErr = VTCompressionSessionEncodeFrame(
        slot.encoder,
        scaled != NULL ? scaled : imageBuffer,
        encoderTimeStamp,
        kCMTimeInvalid,
        (__bridge CFDictionaryRef)encFrameProps,
        (void *)(intptr_t)clockOffset,
        &encInfo);
    @synchronized(ctx) {
        ctx.backendCalls += 1;
        if (encErr != noErr) {
            ctx.lastCallbackFailed = true;
        }
    }
    CVPixelBufferRelease(scaled);
}

// Decoding is synchronous, so the surface is stored before `sapflow_vt_decode`
// returns. `sourceFrameRefCon` carries the caller's token, not a pointer.
static void vt_decompression_output_cb(
    void *decompressionOutputRefCon,
    void *sourceFrameRefCon,
    OSStatus status,
    VTDecodeInfoFlags infoFlags,
    CVImageBufferRef imageBuffer,
    CMTime presentationTimeStamp,
    CMTime presentationDuration)
{
    SapflowVtCtx *ctx = (__bridge SapflowVtCtx *)decompressionOutputRefCon;
    if (ctx == nil || status != noErr || imageBuffer == NULL) {
        if (ctx != nil && status != noErr) {
            @synchronized(ctx) {
                ctx.lastDecodeFailed = true;
            }
        }
        return;
    }

    bool hasIoSurface = (CVPixelBufferGetIOSurface(imageBuffer) != NULL);
    NSNumber *token = @((uint64_t)(uintptr_t)sourceFrameRefCon);

    @synchronized(ctx) {
        ctx.framesDecoded += 1;
        if (hasIoSurface) {
            ctx.zeroCopySeen = true;
        }
        ctx.decodedSurfaces[token] = (__bridge id)imageBuffer;
    }
}

static id vt_take_surface(SapflowVtCtx *ctx, uint64_t token) {
    @synchronized(ctx) {
        id surface = ctx.decodedSurfaces[@(token)];
        [ctx.decodedSurfaces removeObjectForKey:@(token)];
        return surface;
    }
}

// Whether the next frame for the slot is a scheduled keyframe. The schedule is
// counted here because a busy encoder working in file mode adds keyframes and
// then counts its own interval from those, which would leave each rendition with
// keyframes on different frames.
static bool vt_next_frame_is_key(SapflowVtEncoderSlot *slot, bool forceKey) {
    bool key = forceKey || slot.framesSinceKeyframe >= slot.keyframeInterval;
    slot.framesSinceKeyframe = key ? 1 : slot.framesSinceKeyframe + 1;
    return key;
}

// Hands one decoded surface to every slot queue. Calls come from one thread, so
// each queue receives frames in the order of the calls.
static bool vt_queue_surface(
    SapflowVtCtx *ctx,
    id surface,
    CMTime encoderTimeStamp,
    int64_t clockOffset,
    bool forceKey,
    dispatch_time_t deadline)
{
    bool queued = true;
    for (SapflowVtEncoderSlot *slot in ctx.slots) {
        bool key = vt_next_frame_is_key(slot, forceKey);
        if (dispatch_semaphore_wait(slot.queueSpace, deadline) != 0) {
            vt_mark_failed(ctx);
            queued = false;
            if (key) {
                // This size lost its keyframe, so its next frame has to be one.
                slot.framesSinceKeyframe = slot.keyframeInterval;
            }
            continue;
        }
        dispatch_async(slot.queue, ^{
            @autoreleasepool {
                vt_encode_slot(
                    ctx,
                    slot,
                    (__bridge CVImageBufferRef)surface,
                    encoderTimeStamp,
                    clockOffset,
                    key);
            }
            dispatch_semaphore_signal(slot.queueSpace);
        });
    }
    return queued;
}

// Waits until every surface already queued for the slot has been submitted to
// its encoder.
static void vt_drain_slot_queue(SapflowVtEncoderSlot *slot) {
    dispatch_sync(slot.queue, ^{});
}

// Finishes every surface queued on every slot. A slot that is not done by the
// deadline is marked as failed and left to finish on its own queue.
static void vt_finish_slots(SapflowVtCtx *ctx, dispatch_time_t deadline) {
    NSMutableArray<dispatch_semaphore_t> *finished = [NSMutableArray array];
    for (SapflowVtEncoderSlot *slot in ctx.slots) {
        dispatch_semaphore_t done = dispatch_semaphore_create(0);
        [finished addObject:done];
        dispatch_async(slot.queue, ^{
            @autoreleasepool {
                if (VTCompressionSessionCompleteFrames(slot.encoder, kCMTimeInvalid) != noErr) {
                    vt_mark_failed(ctx);
                }
            }
            dispatch_semaphore_signal(done);
        });
    }
    for (dispatch_semaphore_t done in finished) {
        if (dispatch_semaphore_wait(done, deadline) != 0) {
            vt_mark_failed(ctx);
        }
    }
}

void sapflow_vt_probe(SapflowVtProbe *out_probe) {
    if (out_probe == NULL) {
        return;
    }
    memset(out_probe, 0, sizeof(*out_probe));
    @autoreleasepool {
        id<MTLDevice> device = MTLCreateSystemDefaultDevice();
        out_probe->metal_device = (device != nil);
        out_probe->h264_hw_decode = VTIsHardwareDecodeSupported(kCMVideoCodecType_H264);
        out_probe->hevc_hw_decode = VTIsHardwareDecodeSupported(kCMVideoCodecType_HEVC);
        out_probe->av1_hw_decode = VTIsHardwareDecodeSupported((CMVideoCodecType)0x61763031);
        out_probe->h264_hw_encode = vt_has_hw_encoder_for(kCMVideoCodecType_H264);
        out_probe->hevc_hw_encode = vt_has_hw_encoder_for(kCMVideoCodecType_HEVC);
    }
}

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
    void **out_ctx)
{
    if (out_ctx == NULL || sps_ptr == NULL || pps_ptr == NULL || renditions_ptr == NULL) {
        return VT_STATUS_NULL;
    }
    *out_ctx = NULL;
    if (renditions_len == 0 || renditions_len > 8) {
        return VT_STATUS_INVALID_LADDER;
    }

    @autoreleasepool {
        CMFormatDescriptionRef fmt = NULL;
        if (source_codec == 1) {
            const uint8_t *const sets[2] = { sps_ptr, pps_ptr };
            const size_t sizes[2] = { sps_len, pps_len };
            OSStatus err = CMVideoFormatDescriptionCreateFromH264ParameterSets(
                kCFAllocatorDefault,
                2,
                sets,
                sizes,
                4,
                &fmt);
            if (err != noErr || fmt == NULL) {
                return VT_STATUS_INVALID_CONFIG;
            }
        } else if (source_codec == 2) {
            if (vps_ptr == NULL || vps_len == 0) {
                return VT_STATUS_INVALID_CONFIG;
            }
            const uint8_t *const sets[3] = { vps_ptr, sps_ptr, pps_ptr };
            const size_t sizes[3] = { vps_len, sps_len, pps_len };
            OSStatus err = CMVideoFormatDescriptionCreateFromHEVCParameterSets(
                kCFAllocatorDefault,
                3,
                sets,
                sizes,
                4,
                NULL,
                &fmt);
            if (err != noErr || fmt == NULL) {
                return VT_STATUS_INVALID_CONFIG;
            }
        } else {
            return VT_STATUS_UNSUPPORTED_CODEC;
        }

        CMVideoDimensions srcDims = CMVideoFormatDescriptionGetDimensions(fmt);
        if (srcDims.width <= 0 || srcDims.height <= 0) {
            CFRelease(fmt);
            return VT_STATUS_INVALID_CONFIG;
        }

        SapflowVtCtx *ctx = [[SapflowVtCtx alloc] init];
        ctx.sourceCodec = source_codec;
        ctx.sourceWidth = (uint16_t)srcDims.width;
        ctx.sourceHeight = (uint16_t)srcDims.height;
        ctx.sourceFormat = fmt;

        CFMutableDictionaryRef decSpec = CFDictionaryCreateMutable(
            kCFAllocatorDefault,
            1,
            &kCFTypeDictionaryKeyCallBacks,
            &kCFTypeDictionaryValueCallBacks);
        CFDictionarySetValue(
            decSpec,
            kVTVideoDecoderSpecification_RequireHardwareAcceleratedVideoDecoder,
            kCFBooleanTrue);

        CFMutableDictionaryRef decDstAttrs = vt_create_iosurface_metal_attrs(0, 0, false);
        VTDecompressionOutputCallbackRecord decCb = {
            .decompressionOutputCallback = vt_decompression_output_cb,
            .decompressionOutputRefCon = (__bridge void *)ctx
        };
        VTDecompressionSessionRef decoder = NULL;
        OSStatus decErr = VTDecompressionSessionCreate(
            kCFAllocatorDefault,
            fmt,
            decSpec,
            decDstAttrs,
            &decCb,
            &decoder);
        if (decSpec != NULL) {
            CFRelease(decSpec);
        }
        if (decDstAttrs != NULL) {
            CFRelease(decDstAttrs);
        }
        if (decErr != noErr || decoder == NULL) {
            return VT_STATUS_UNSUPPORTED_BACKEND;
        }
        ctx.decoder = decoder;
        ctx.hwDecode = vt_session_bool_property(
            decoder,
            kVTDecompressionPropertyKey_UsingHardwareAcceleratedVideoDecoder);
        if (!ctx.hwDecode) {
            return VT_STATUS_UNSUPPORTED_BACKEND;
        }

        bool allEncHw = true;
        bool allEncRealTime = true;
        for (size_t i = 0; i < renditions_len; i++) {
            const SapflowVtRenditionSpec *r = &renditions_ptr[i];
            CMVideoCodecType outCodec = vt_codec_type(r->codec);
            if (outCodec == 0) {
                return VT_STATUS_UNSUPPORTED_CODEC;
            }
            SapflowVtEncoderSlot *slot = [[SapflowVtEncoderSlot alloc] init];
            slot.index = (uint16_t)i;
            slot.codec = r->codec;
            slot.width = r->width;
            slot.height = r->height;
            slot.owner = ctx;
            slot.queue = dispatch_queue_create("sapflow.transcode.rendition", DISPATCH_QUEUE_SERIAL);
            slot.queueSpace = dispatch_semaphore_create(VT_SLOT_QUEUE_DEPTH);

            VTPixelTransferSessionRef transfer = NULL;
            if (VTPixelTransferSessionCreate(kCFAllocatorDefault, &transfer) != noErr || transfer == NULL) {
                return VT_STATUS_BACKEND_FAILED;
            }
            slot.transfer = transfer;
            VTSessionSetProperty(
                transfer,
                kVTPixelTransferPropertyKey_ScalingMode,
                kVTScalingMode_Trim);

            CFMutableDictionaryRef encSpec = CFDictionaryCreateMutable(
                kCFAllocatorDefault,
                1,
                &kCFTypeDictionaryKeyCallBacks,
                &kCFTypeDictionaryValueCallBacks);
            CFDictionarySetValue(
                encSpec,
                kVTVideoEncoderSpecification_RequireHardwareAcceleratedVideoEncoder,
                kCFBooleanTrue);

            CFMutableDictionaryRef encSrcAttrs = vt_create_iosurface_metal_attrs(
                (int32_t)r->width,
                (int32_t)r->height,
                true);
            VTCompressionSessionRef encoder = NULL;
            OSStatus encErr = VTCompressionSessionCreate(
                kCFAllocatorDefault,
                (int32_t)r->width,
                (int32_t)r->height,
                outCodec,
                encSpec,
                encSrcAttrs,
                kCFAllocatorDefault,
                vt_compression_output_cb,
                (__bridge void *)slot,
                &encoder);
            if (encSpec != NULL) {
                CFRelease(encSpec);
            }
            if (encSrcAttrs != NULL) {
                CFRelease(encSrcAttrs);
            }
            if (encErr != noErr || encoder == NULL) {
                return VT_STATUS_UNSUPPORTED_BACKEND;
            }
            slot.encoder = encoder;

            slot.hwAccelerated = vt_session_bool_property(
                encoder,
                kVTCompressionPropertyKey_UsingHardwareAcceleratedVideoEncoder);
            if (!slot.hwAccelerated) {
                allEncHw = false;
            }

            VTSessionSetProperty(
                encoder,
                kVTCompressionPropertyKey_RealTime,
                real_time ? kCFBooleanTrue : kCFBooleanFalse);
            if (!vt_session_bool_property(encoder, kVTCompressionPropertyKey_RealTime)) {
                allEncRealTime = false;
            }
            VTSessionSetProperty(
                encoder,
                kVTCompressionPropertyKey_AllowFrameReordering,
                r->allow_b_frames ? kCFBooleanTrue : kCFBooleanFalse);
            // Every keyframe must start a segment that decodes on its own. VideoToolbox
            // allows open groups for HEVC unless told otherwise.
            // Without B-frames no group can be open, so only then may it refuse.
            OSStatus closedErr = VTSessionSetProperty(
                encoder,
                kVTCompressionPropertyKey_AllowOpenGOP,
                kCFBooleanFalse);
            if (closedErr != noErr && outCodec == kCMVideoCodecType_HEVC && r->allow_b_frames) {
                return VT_STATUS_UNSUPPORTED_BACKEND;
            }
            int32_t bitrate = (int32_t)r->bitrate_bps;
            int32_t fps = (int32_t)r->fps;
            slot.keyframeInterval = r->keyframe_interval_frames;
            // The encoder's own limit is only a fallback. At the scheduled interval it
            // adds a second keyframe beside the scheduled one when B-frames are on.
            int32_t kf = 2 * (int32_t)r->keyframe_interval_frames;
            double kfSecs = (fps > 0) ? ((double)kf / (double)fps) : 2.0;
            CFNumberRef brNum = CFNumberCreate(kCFAllocatorDefault, kCFNumberSInt32Type, &bitrate);
            CFNumberRef fpsNum = CFNumberCreate(kCFAllocatorDefault, kCFNumberSInt32Type, &fps);
            CFNumberRef kfNum = CFNumberCreate(kCFAllocatorDefault, kCFNumberSInt32Type, &kf);
            CFNumberRef kfSecNum = CFNumberCreate(kCFAllocatorDefault, kCFNumberFloat64Type, &kfSecs);
            if (brNum) {
                VTSessionSetProperty(encoder, kVTCompressionPropertyKey_AverageBitRate, brNum);
                CFRelease(brNum);
            }
            if (fpsNum) {
                VTSessionSetProperty(encoder, kVTCompressionPropertyKey_ExpectedFrameRate, fpsNum);
                CFRelease(fpsNum);
            }
            if (kfNum) {
                VTSessionSetProperty(encoder, kVTCompressionPropertyKey_MaxKeyFrameInterval, kfNum);
                CFRelease(kfNum);
            }
            if (kfSecNum) {
                VTSessionSetProperty(encoder, kVTCompressionPropertyKey_MaxKeyFrameIntervalDuration, kfSecNum);
                CFRelease(kfSecNum);
            }
            CFStringRef profile = (r->codec == 1)
                ? kVTProfileLevel_H264_High_AutoLevel
                : kVTProfileLevel_HEVC_Main_AutoLevel;
            VTSessionSetProperty(encoder, kVTCompressionPropertyKey_ProfileLevel, profile);

            OSStatus prepErr = VTCompressionSessionPrepareToEncodeFrames(encoder);
            if (prepErr != noErr) {
                return VT_STATUS_BACKEND_FAILED;
            }
            if (VTCompressionSessionGetPixelBufferPool(encoder) == NULL) {
                CFMutableDictionaryRef poolAttrs = vt_create_iosurface_metal_attrs(
                    (int32_t)r->width,
                    (int32_t)r->height,
                    true);
                CVPixelBufferPoolRef fallback = NULL;
                CVReturn poolErr = CVPixelBufferPoolCreate(kCFAllocatorDefault, NULL, poolAttrs, &fallback);
                if (poolAttrs != NULL) {
                    CFRelease(poolAttrs);
                }
                if (poolErr != kCVReturnSuccess || fallback == NULL) {
                    return VT_STATUS_BACKEND_FAILED;
                }
                slot.fallbackPool = fallback;
            }
            [ctx.slots addObject:slot];
        }
        if (!allEncHw) {
            return VT_STATUS_UNSUPPORTED_BACKEND;
        }
        ctx.metalDevicePresent = (MTLCreateSystemDefaultDevice() != nil);
        ctx.hwEncodeAll = true;
        ctx.realTimeEncodeAll = allEncRealTime;
        *out_ctx = (__bridge_retained void *)ctx;
        return VT_STATUS_OK;
    }
}

static int32_t vt_drain_packets(
    SapflowVtCtx *ctx,
    SapflowVtEncodedPacket **out_packets_ptr,
    size_t *out_packets_len)
{
    if (out_packets_ptr == NULL || out_packets_len == NULL) {
        return VT_STATUS_NULL;
    }
    *out_packets_ptr = NULL;
    *out_packets_len = 0;

    NSArray<NSValue *> *drained = nil;
    bool failed = false;
    @synchronized(ctx) {
        failed = ctx.lastCallbackFailed;
        ctx.lastCallbackFailed = false;
        if (ctx.pendingPackets.count > 0) {
            drained = [ctx.pendingPackets copy];
            [ctx.pendingPackets removeAllObjects];
        }
    }
    if (drained != nil && drained.count > 0) {
        size_t n = drained.count;
        SapflowVtEncodedPacket *arr = (SapflowVtEncodedPacket *)calloc(n, sizeof(SapflowVtEncodedPacket));
        if (arr == NULL) {
            for (NSValue *v in drained) {
                SapflowVtEncodedPacket *p = (SapflowVtEncodedPacket *)v.pointerValue;
                if (p != NULL) {
                    free(p->config_ptr);
                    free(p->data_ptr);
                    free(p);
                }
            }
            return VT_STATUS_BACKEND_FAILED;
        }
        for (size_t i = 0; i < n; i++) {
            SapflowVtEncodedPacket *p = (SapflowVtEncodedPacket *)drained[i].pointerValue;
            arr[i] = *p;
            free(p);
        }
        *out_packets_ptr = arr;
        *out_packets_len = n;
    }
    return failed ? VT_STATUS_BACKEND_FAILED : VT_STATUS_OK;
}

int32_t sapflow_vt_decode(
    void *ctx_ptr,
    const uint8_t *frame_ptr,
    size_t frame_len,
    int64_t pts_90khz,
    int64_t dts_90khz,
    uint64_t token,
    bool *out_has_picture)
{
    if (ctx_ptr == NULL || frame_ptr == NULL || out_has_picture == NULL) {
        return VT_STATUS_NULL;
    }
    *out_has_picture = false;
    if (frame_len == 0) {
        return VT_STATUS_INVALID_FRAME;
    }
    SapflowVtCtx *ctx = (__bridge SapflowVtCtx *)ctx_ptr;

    @autoreleasepool {
        CMBlockBufferRef block = NULL;
        OSStatus err = CMBlockBufferCreateWithMemoryBlock(
            kCFAllocatorDefault,
            NULL,
            frame_len,
            kCFAllocatorDefault,
            NULL,
            0,
            frame_len,
            0,
            &block);
        if (err != noErr || block == NULL) {
            return VT_STATUS_BACKEND_FAILED;
        }
        err = CMBlockBufferReplaceDataBytes(frame_ptr, block, 0, frame_len);
        if (err != noErr) {
            CFRelease(block);
            return VT_STATUS_BACKEND_FAILED;
        }

        CMSampleTimingInfo timing = {
            .duration = kCMTimeInvalid,
            .presentationTimeStamp = CMTimeMake(pts_90khz, 90000),
            .decodeTimeStamp = CMTimeMake(dts_90khz, 90000)
        };
        CMSampleBufferRef sample = NULL;
        err = CMSampleBufferCreateReady(
            kCFAllocatorDefault,
            block,
            ctx.sourceFormat,
            1,
            1,
            &timing,
            1,
            &frame_len,
            &sample);
        CFRelease(block);
        if (err != noErr || sample == NULL) {
            return VT_STATUS_BACKEND_FAILED;
        }

        // VideoToolbox can report a bad frame here or only through the callback.
        @synchronized(ctx) {
            ctx.lastDecodeFailed = false;
        }
        VTDecodeInfoFlags info = 0;
        OSStatus decErr = VTDecompressionSessionDecodeFrame(
            ctx.decoder,
            sample,
            0,
            (void *)(uintptr_t)token,
            &info);
        CFRelease(sample);
        @synchronized(ctx) {
            ctx.backendCalls += 1;
            if (decErr != noErr || ctx.lastDecodeFailed) {
                [ctx.decodedSurfaces removeObjectForKey:@(token)];
                return VT_STATUS_BACKEND_FAILED;
            }
            *out_has_picture = (ctx.decodedSurfaces[@(token)] != nil);
        }
        return VT_STATUS_OK;
    }
}

bool sapflow_vt_encode(
    void *ctx_ptr,
    uint64_t token,
    int64_t pts_90khz,
    int64_t clock_offset,
    bool force_keyframe,
    int64_t wait_ns)
{
    if (ctx_ptr == NULL) {
        return false;
    }
    SapflowVtCtx *ctx = (__bridge SapflowVtCtx *)ctx_ptr;
    @autoreleasepool {
        id surface = vt_take_surface(ctx, token);
        if (surface == nil) {
            vt_mark_failed(ctx);
            return false;
        }
        int64_t encoderTime = (int64_t)((uint64_t)pts_90khz + (uint64_t)clock_offset);
        return vt_queue_surface(
            ctx,
            surface,
            CMTimeMake(encoderTime, 90000),
            clock_offset,
            force_keyframe,
            vt_deadline(wait_ns));
    }
}

void sapflow_vt_discard(void *ctx_ptr, uint64_t token) {
    if (ctx_ptr == NULL) {
        return;
    }
    @autoreleasepool {
        (void)vt_take_surface((__bridge SapflowVtCtx *)ctx_ptr, token);
    }
}

int32_t sapflow_vt_collect(
    void *ctx_ptr,
    SapflowVtEncodedPacket **out_packets_ptr,
    size_t *out_packets_len)
{
    if (ctx_ptr == NULL) {
        return VT_STATUS_NULL;
    }
    @autoreleasepool {
        return vt_drain_packets((__bridge SapflowVtCtx *)ctx_ptr, out_packets_ptr, out_packets_len);
    }
}

int32_t sapflow_vt_flush(
    void *ctx_ptr,
    int64_t wait_ns,
    SapflowVtEncodedPacket **out_packets_ptr,
    size_t *out_packets_len)
{
    if (ctx_ptr == NULL || out_packets_ptr == NULL || out_packets_len == NULL) {
        return VT_STATUS_NULL;
    }
    SapflowVtCtx *ctx = (__bridge SapflowVtCtx *)ctx_ptr;

    @autoreleasepool {
        OSStatus decFinish = VTDecompressionSessionFinishDelayedFrames(ctx.decoder);
        OSStatus decWait = VTDecompressionSessionWaitForAsynchronousFrames(ctx.decoder);
        if (decFinish != noErr || decWait != noErr) {
            vt_mark_failed(ctx);
        }
        vt_finish_slots(ctx, vt_deadline(wait_ns));
        return vt_drain_packets(ctx, out_packets_ptr, out_packets_len);
    }
}

int32_t sapflow_vt_stats(void *ctx_ptr, SapflowVtStats *out_stats) {
    if (ctx_ptr == NULL || out_stats == NULL) {
        return VT_STATUS_NULL;
    }
    SapflowVtCtx *ctx = (__bridge SapflowVtCtx *)ctx_ptr;
    @synchronized(ctx) {
        out_stats->frames_decoded = ctx.framesDecoded;
        out_stats->frames_encoded = ctx.framesEncoded;
        out_stats->backend_calls = ctx.backendCalls;
        out_stats->gpu_surface_transfers = ctx.gpuSurfaceTransfers;
        out_stats->hardware_accelerated = ctx.hwDecode && ctx.hwEncodeAll;
        out_stats->zero_copy_surface = ctx.zeroCopySeen;
        out_stats->metal_compatible_surfaces = ctx.zeroCopySeen && ctx.metalDevicePresent;
        out_stats->real_time_encoding = ctx.realTimeEncodeAll;
    }
    return VT_STATUS_OK;
}

void sapflow_vt_packets_free(SapflowVtEncodedPacket *packets_ptr, size_t packets_len) {
    if (packets_ptr == NULL) {
        return;
    }
    for (size_t i = 0; i < packets_len; i++) {
        free(packets_ptr[i].config_ptr);
        free(packets_ptr[i].data_ptr);
    }
    free(packets_ptr);
}

void sapflow_vt_destroy(void *ctx_ptr) {
    if (ctx_ptr == NULL) {
        return;
    }
    @autoreleasepool {
        SapflowVtCtx *ctx = (__bridge_transfer SapflowVtCtx *)ctx_ptr;
        // Callbacks and queued blocks use `ctx` and the slots, so stop the
        // decoder, then the queues, then the encoders while both are alive.
        // Surfaces still held for reordering are released with `ctx`.
        VTDecompressionSessionWaitForAsynchronousFrames(ctx.decoder);
        VTDecompressionSessionInvalidate(ctx.decoder);
        for (SapflowVtEncoderSlot *slot in ctx.slots) {
            vt_drain_slot_queue(slot);
            VTCompressionSessionCompleteFrames(slot.encoder, kCMTimeInvalid);
            VTCompressionSessionInvalidate(slot.encoder);
        }
    }
}
