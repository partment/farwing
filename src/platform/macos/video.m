#import <Foundation/Foundation.h>
#import <VideoToolbox/VideoToolbox.h>
#import <Metal/Metal.h>

// The caller owns each session on a single codec worker. No Rust borrow crosses
// an asynchronous callback. Probes and forced frames drain before returning.
static CMVideoCodecType codec(bool hevc) {
    return hevc ? kCMVideoCodecType_HEVC : kCMVideoCodecType_H264;
}
bool fw_vt_decode_supported(bool hevc) { return VTIsHardwareDecodeSupported(codec(hevc)); }
bool fw_vt_av1_supported(void) { return VTIsHardwareDecodeSupported(kCMVideoCodecType_AV1); }

typedef struct {
    CMVideoFormatDescriptionRef format;
    VTDecompressionSessionRef session;
    bool fullChroma;
    OSType pixelFormat;
} FWDecoder;

void fw_decoder_free(FWDecoder *d) {
    if (d->session) {
        VTDecompressionSessionInvalidate(d->session);
        CFRelease(d->session);
    }
    if (d->format)
        CFRelease(d->format);
    free(d);
}
// 接手 format 的所有權。只允許硬體解碼，避免把軟體解碼能力回報給對端。
static FWDecoder *openDecoder(CMVideoFormatDescriptionRef format, bool fullChroma, OSType pixelFormat) {
    @autoreleasepool {
        FWDecoder *d = calloc(1, sizeof(*d));
        if (!d) {
            CFRelease(format);
            return NULL;
        }
        d->format = format;
        d->pixelFormat = pixelFormat;
        CMVideoDimensions dim = CMVideoFormatDescriptionGetDimensions(d->format);
        if (dim.width <= 0 || dim.height <= 0 || dim.width > 8192 || dim.height > 8192 ||
            (int64_t)dim.width * dim.height > 33554432) {
            fw_decoder_free(d);
            return NULL;
        }
        NSDictionary *spec = @{
            (__bridge NSString *)
            kVTVideoDecoderSpecification_RequireHardwareAcceleratedVideoDecoder : @YES
        };
        // 4:4:4 必須由解碼器原生輸出，避免要求轉換格式時在中間降採樣。
        d->fullChroma = fullChroma;
        NSDictionary *attr = fullChroma ? nil : @{
            (__bridge NSString *)kCVPixelBufferPixelFormatTypeKey : @(pixelFormat),
            (__bridge NSString *)kCVPixelBufferMetalCompatibilityKey : @YES,
            (__bridge NSString *)kCVPixelBufferIOSurfacePropertiesKey : @{}
        };
        OSStatus status = VTDecompressionSessionCreate(NULL, d->format, (__bridge CFDictionaryRef)spec,
                                                        (__bridge CFDictionaryRef)attr, NULL, &d->session);
        if (status && !fullChroma && !d->session) {
            // Some hardware decoders can provide the requested planes only in CPU memory.
            attr = @{(__bridge NSString *)kCVPixelBufferPixelFormatTypeKey : @(pixelFormat)};
            status = VTDecompressionSessionCreate(NULL, d->format, (__bridge CFDictionaryRef)spec,
                                                   (__bridge CFDictionaryRef)attr, NULL, &d->session);
        }
        if (status || !d->session) {
            fw_decoder_free(d);
            return NULL;
        }
        VTSessionSetProperty(d->session, kVTDecompressionPropertyKey_RealTime, kCFBooleanTrue);
        return d;
    }
}
FWDecoder *fw_decoder_new(bool hevc, bool fullChroma, const uint8_t *const *sets,
                          const size_t *lengths) {
    CMVideoFormatDescriptionRef format = NULL;
    OSStatus status = hevc ? CMVideoFormatDescriptionCreateFromHEVCParameterSets(
                                 NULL, 3, sets, lengths, 4, NULL, &format)
                           : CMVideoFormatDescriptionCreateFromH264ParameterSets(
                                 NULL, 2, sets, lengths, 4, &format);
    return status ? NULL : openDecoder(format, fullChroma, kCVPixelFormatType_420YpCbCr8BiPlanarVideoRange);
}

FWDecoder *fw_av1_decoder_new(const uint8_t *av1c, size_t length, uint32_t width, uint32_t height,
                              bool tenBit, bool fullRange) {
    @autoreleasepool {
        NSDictionary *extensions = @{
            (__bridge NSString *)kCMFormatDescriptionExtension_SampleDescriptionExtensionAtoms :
                @{ @"av1C" : [NSData dataWithBytes:av1c length:length] },
            (__bridge NSString *)kCMFormatDescriptionExtension_FullRangeVideo : @(fullRange)
        };
        CMVideoFormatDescriptionRef format = NULL;
        if (CMVideoFormatDescriptionCreate(NULL, kCMVideoCodecType_AV1, width, height,
                                           (__bridge CFDictionaryRef)extensions, &format))
            return NULL;
        OSType pixel = tenBit ? (fullRange ? kCVPixelFormatType_420YpCbCr10BiPlanarFullRange
                                           : kCVPixelFormatType_420YpCbCr10BiPlanarVideoRange)
                              : (fullRange ? kCVPixelFormatType_420YpCbCr8BiPlanarFullRange
                                           : kCVPixelFormatType_420YpCbCr8BiPlanarVideoRange);
        return openDecoder(format, false, pixel);
    }
}

static bool validatePixel(CVPixelBufferRef buffer, FWDecoder *d, uint32_t *width, uint32_t *height) {
    bool fullChroma = d->fullChroma;
    OSType type = CVPixelBufferGetPixelFormatType(buffer);
    bool compatible = fullChroma ? (type == kCVPixelFormatType_444YpCbCr8BiPlanarVideoRange ||
                                    type == kCVPixelFormatType_444YpCbCr8BiPlanarFullRange)
                                 : type == d->pixelFormat;
    if (!compatible || CVPixelBufferGetPlaneCount(buffer) != 2)
        return false;
    size_t w = CVPixelBufferGetWidth(buffer), h = CVPixelBufferGetHeight(buffer);
    if (!w || !h || w > 8192 || h > 8192 || w * h > 33554432)
        return false;
    // AV1 可能含右側和底部補邊，只取可見範圍。
    if (*width && *height && *width <= w && *height <= h) {
        w = *width;
        h = *height;
    }
    *width = (uint32_t)w;
    *height = (uint32_t)h;
    return true;
}

static NSData *biPlanar(CVPixelBufferRef buffer, bool fullChroma, size_t w, size_t h) {
    OSType type = CVPixelBufferGetPixelFormatType(buffer);
    size_t sampleBytes = (type == kCVPixelFormatType_420YpCbCr10BiPlanarVideoRange ||
                          type == kCVPixelFormatType_420YpCbCr10BiPlanarFullRange) ? 2 : 1;
    size_t cw = fullChroma ? w : (w + 1) / 2, ch = fullChroma ? h : (h + 1) / 2;
    if (CVPixelBufferLockBaseAddress(buffer, kCVPixelBufferLock_ReadOnly))
        return nil;
    NSMutableData *data = [NSMutableData dataWithLength:(w * h + cw * ch * 2) * sampleBytes];
    uint8_t *dst = data.mutableBytes;
    for (int plane = 0; plane < 2; plane++) {
        const uint8_t *src = CVPixelBufferGetBaseAddressOfPlane(buffer, plane);
        size_t stride = CVPixelBufferGetBytesPerRowOfPlane(buffer, plane);
        size_t rows = plane ? ch : h;
        size_t cols = plane ? cw : w;
        size_t bytes = (plane ? cols * 2 : cols) * sampleBytes;
        if (!dst || !src || stride < bytes || CVPixelBufferGetWidthOfPlane(buffer, plane) < cols ||
            CVPixelBufferGetHeightOfPlane(buffer, plane) < rows) {
            data = nil;
            break;
        }
        for (size_t y = 0; y < rows; y++, dst += bytes)
            memcpy(dst, src + y * stride, bytes);
    }
    CVPixelBufferUnlockBaseAddress(buffer, kCVPixelBufferLock_ReadOnly);
    return data;
}
void *fw_decode(FWDecoder *d, const uint8_t *bytes, size_t size, uint32_t *width, uint32_t *height) {
    @autoreleasepool {
        CMBlockBufferRef block = NULL;
        if (CMBlockBufferCreateWithMemoryBlock(NULL, NULL, size, NULL, NULL, 0, size, 0, &block))
            return NULL;
        CMSampleBufferRef sample = NULL;
        OSStatus status = CMBlockBufferReplaceDataBytes(bytes, block, 0, size);
        if (!status)
            status = CMSampleBufferCreateReady(NULL, block, d->format, 1, 0, NULL, 1, &size, &sample);
        CFRelease(block);
        if (status)
            return NULL;
        __block CVPixelBufferRef pixel = NULL;
        status = VTDecompressionSessionDecodeFrameWithOutputHandler(
            d->session, sample, 0, NULL,
            ^(OSStatus err, VTDecodeInfoFlags flags, CVImageBufferRef image, CMTime pts,
              CMTime duration) {
                (void)flags;
                (void)pts;
                (void)duration;
                if (!err && image && !pixel)
                    pixel = CVPixelBufferRetain(image);
            });
        VTDecompressionSessionWaitForAsynchronousFrames(d->session);
        CFRelease(sample);
        if (!pixel)
            return NULL;
        if (status || !validatePixel(pixel, d, width, height)) {
            CVPixelBufferRelease(pixel);
            return NULL;
        }
        return pixel;
    }
}

void *fw_decoded_pixel_copy(CVPixelBufferRef pixel, bool fullChroma, uint32_t width, uint32_t height) {
    @autoreleasepool {
        return (__bridge_retained void *)biPlanar(pixel, fullChroma, width, height);
    }
}

// The Rust texture guard holds the pixel buffer until the GPU is done with both planes.
void *fw_pixel_texture(CVPixelBufferRef pixel, void *device, uint32_t plane,
                       uint32_t width, uint32_t height, bool tenBit) {
    @autoreleasepool {
        IOSurfaceRef surface = CVPixelBufferGetIOSurface(pixel);
        if (!surface || plane >= 2 || width > CVPixelBufferGetWidthOfPlane(pixel, plane) ||
            height > CVPixelBufferGetHeightOfPlane(pixel, plane))
            return NULL;
        MTLPixelFormat format = tenBit
            ? (plane ? MTLPixelFormatRG16Unorm : MTLPixelFormatR16Unorm)
            : (plane ? MTLPixelFormatRG8Unorm : MTLPixelFormatR8Unorm);
        MTLTextureDescriptor *desc = [MTLTextureDescriptor texture2DDescriptorWithPixelFormat:format
                                        width:width height:height mipmapped:NO];
        desc.usage = MTLTextureUsageShaderRead;
        desc.storageMode = MTLStorageModeShared;
        id<MTLDevice> gpu = (__bridge id<MTLDevice>)device;
        id<MTLTexture> texture = [gpu newTextureWithDescriptor:desc iosurface:surface plane:plane];
        return (__bridge_retained void *)texture;
    }
}
bool fw_encoder_rate(VTCompressionSessionRef session, uint32_t bps, uint32_t fps) {
    @autoreleasepool {
        if (!bps || VTSessionSetProperty(session, kVTCompressionPropertyKey_AverageBitRate,
                                         (__bridge CFNumberRef) @(bps)))
            return false;
        // Limit short bursts to 135% of the current rate over half a
        // second. Retain the average target if the encoder lacks this option.
        uint64_t burstBytes = (uint64_t)bps * 135 / 1600;
        NSArray *limits = @[ @(burstBytes), @0.5 ];
        VTSessionSetProperty(session, kVTCompressionPropertyKey_DataRateLimits,
                             (__bridge CFArrayRef)limits);
        // Zero means a bitrate-only update. Preserve the session's cadence.
        return !fps || !VTSessionSetProperty(session, kVTCompressionPropertyKey_ExpectedFrameRate,
                                             (__bridge CFNumberRef) @(fps));
    }
}
void fw_encoder_free(VTCompressionSessionRef session) {
    VTCompressionSessionInvalidate(session);
    CFRelease(session);
}
static VTCompressionSessionRef openEncoder(bool hevc, uint32_t width, uint32_t height, uint32_t bps,
                                            uint32_t fps, bool nv12, bool lowLatency) {
    @autoreleasepool {
        NSMutableDictionary *spec = [@{
            (__bridge NSString *)kVTVideoEncoderSpecification_RequireHardwareAcceleratedVideoEncoder : @YES
        } mutableCopy];
        if (lowLatency)
            spec[(__bridge NSString *)kVTVideoEncoderSpecification_EnableLowLatencyRateControl] = @YES;
        NSDictionary *attrs = @{
            (__bridge NSString *)kCVPixelBufferPixelFormatTypeKey :
                @(nv12 ? kCVPixelFormatType_420YpCbCr8BiPlanarVideoRange : kCVPixelFormatType_32BGRA),
            (__bridge NSString *)kCVPixelBufferWidthKey : @(width),
            (__bridge NSString *)kCVPixelBufferHeightKey : @(height),
            (__bridge NSString *)kCVPixelBufferIOSurfacePropertiesKey : @{}
        };
        VTCompressionSessionRef session = NULL;
        if (VTCompressionSessionCreate(NULL, width, height, codec(hevc), (__bridge CFDictionaryRef)spec,
                                       (__bridge CFDictionaryRef)attrs, NULL, NULL, NULL, &session))
            return NULL;
        CFStringRef profile =
            hevc ? kVTProfileLevel_HEVC_Main_AutoLevel : kVTProfileLevel_H264_High_AutoLevel;
        // The capture clock and two outstanding slots already pace video.
        // Let the media engine finish each picture at full speed instead of
        // budgeting power for the average cadence of a mostly idle desktop.
        if (VTSessionSetProperty(session, kVTCompressionPropertyKey_RealTime, kCFBooleanFalse) ||
            VTSessionSetProperty(session, kVTCompressionPropertyKey_AllowFrameReordering,
                                 kCFBooleanFalse) ||
            VTSessionSetProperty(session, kVTCompressionPropertyKey_ProfileLevel, profile) ||
            VTSessionSetProperty(session, kVTCompressionPropertyKey_ColorPrimaries,
                                 kCVImageBufferColorPrimaries_ITU_R_709_2) ||
            VTSessionSetProperty(session, kVTCompressionPropertyKey_TransferFunction,
                                 kCVImageBufferTransferFunction_sRGB) ||
            VTSessionSetProperty(session, kVTCompressionPropertyKey_YCbCrMatrix,
                                 kCVImageBufferYCbCrMatrix_ITU_R_709_2) ||
            !fw_encoder_rate(session, bps, fps)) {
            fw_encoder_free(session);
            return NULL;
        }
        if (hevc) {
            // Optional Apple media-engine setting also used by uulan. Keep
            // standard VT operation on systems that do not expose this key.
            VTSessionSetProperty(session, CFSTR("ThroughputMode"), (__bridge CFNumberRef) @5);
            VTSessionSetProperty(session, kVTCompressionPropertyKey_AllowOpenGOP, kCFBooleanFalse);
            // Bound recovery if feedback is lost. A PLI, source switch or
            // new session still requests a keyframe immediately.
            VTSessionSetProperty(session, kVTCompressionPropertyKey_MaxKeyFrameInterval,
                                 (__bridge CFNumberRef) @600);
        }
        if (VTSessionSetProperty(session, kVTCompressionPropertyKey_MaxKeyFrameIntervalDuration,
                                 (__bridge CFNumberRef) @(hevc ? 10 : 2)) ||
            VTCompressionSessionPrepareToEncodeFrames(session)) {
            fw_encoder_free(session);
            return NULL;
        }
        return session;
    }
}

VTCompressionSessionRef fw_encoder_new(bool hevc, uint32_t width, uint32_t height, uint32_t bps,
                                      uint32_t fps, bool nv12) {
    // On large H.264 desktops lookahead can hold an entire extra frame.
    // Request native low-latency output. Older encoders may reject the
    // specification or the existing rate/keyframe constraints.
    // At 4K the low-latency AVC session can open above 60 fps but
    // reject every input. Use the regular encoder for those rates.
    if (!hevc && fps <= 60 && (uint64_t)width * height >= 3840u * 2160u) {
        VTCompressionSessionRef fast = openEncoder(false, width, height, bps, fps, nv12, true);
        if (fast)
            return fast;
    }
    return openEncoder(hevc, width, height, bps, fps, nv12, false);
}

// The protocol uses Annex B. VideoToolbox emits a big-endian NAL length prefix.
static NSData *annexB(CMSampleBufferRef sample, bool *key) {
    const uint8_t start[] = {0, 0, 0, 1};
    CMBlockBufferRef block = CMSampleBufferGetDataBuffer(sample);
    if (!block)
        return nil;
    size_t n = CMBlockBufferGetDataLength(block);
    NSMutableData *out = [NSMutableData dataWithCapacity:n];
    NSArray *attachments = (__bridge NSArray *)CMSampleBufferGetSampleAttachmentsArray(sample, false);
    *key = ![attachments.firstObject[(__bridge NSString *)kCMSampleAttachmentKey_NotSync] boolValue];
    CMFormatDescriptionRef fmt = CMSampleBufferGetFormatDescription(sample);
    bool hevc = CMFormatDescriptionGetMediaSubType(fmt) == kCMVideoCodecType_HEVC;
    int prefix = 4;
    size_t count = 1;
    for (size_t i = 0; i < count; i++) {
        const uint8_t *parameter = NULL;
        size_t length = 0;
        OSStatus error = hevc ? CMVideoFormatDescriptionGetHEVCParameterSetAtIndex(
                                    fmt, i, &parameter, &length, &count, &prefix)
                              : CMVideoFormatDescriptionGetH264ParameterSetAtIndex(
                                    fmt, i, &parameter, &length, &count, &prefix);
        if (error || prefix < 1 || prefix > 4)
            return nil;
        if (!*key)
            break;
        [out appendBytes:start length:4];
        [out appendBytes:parameter length:length];
    }
    // Copy a contiguous block once, then replace its four-byte lengths in our
    // own buffer. Never modify VideoToolbox's shared sample.
    char *bytes = NULL;
    size_t contiguous = 0;
    if (prefix == 4 && n &&
        !CMBlockBufferGetDataPointer(block, 0, &contiguous, NULL, &bytes) && contiguous == n && bytes) {
        size_t offset = out.length;
        [out appendBytes:bytes length:n];
        uint8_t *dst = (uint8_t *)out.mutableBytes + offset;
        for (size_t i = 0; i < n;) {
            if (n - i < 4)
                return nil;
            uint32_t length;
            memcpy(&length, dst + i, 4);
            size_t size = CFSwapInt32BigToHost(length);
            if (!size || size > n - i - 4)
                return nil;
            memcpy(dst + i, start, 4);
            i += 4 + size;
        }
        return out;
    }
    for (size_t i = 0; i < n;) {
        if (n - i < (size_t)prefix)
            return nil;
        uint8_t header[4] = {};
        if (CMBlockBufferCopyDataBytes(block, i, prefix, header))
            return nil;
        size_t size = 0;
        for (int j = 0; j < prefix; j++)
            size = size * 256 + header[j];
        i += prefix;
        if (!size || size > n - i)
            return nil;
        [out appendBytes:start length:4];
        size_t offset = out.length;
        [out increaseLengthBy:size];
        if (CMBlockBufferCopyDataBytes(block, i, size, (uint8_t *)out.mutableBytes + offset))
            return nil;
        i += size;
    }
    return out;
}
// VT retains the input surface and the reply block. If creation fails or
// invalidation discards a block without calling it, release the Rust job too.
typedef void (*FWPacketCallback)(void *, void *, bool);
@interface FWPacketReply : NSObject {
  @public
    void *job;
    FWPacketCallback callback;
}
@end
@implementation FWPacketReply
- (void)dealloc {
    if (job)
        callback(job, NULL, false);
}
@end

void fw_submit_delta(VTCompressionSessionRef session, CVPixelBufferRef frame, int64_t pts, void *job,
                     FWPacketCallback callback) {
    @autoreleasepool {
        FWPacketReply *reply = [FWPacketReply new];
        reply->job = job;
        reply->callback = callback;
        // Handlers run in decode order. With frame reordering disabled this
        // also preserves submission order, even across a forced keyframe.
        VTCompressionSessionEncodeFrameWithOutputHandler(
            session, frame, CMTimeMake(pts, 10000000), kCMTimeInvalid, NULL, NULL,
            ^(OSStatus err, VTEncodeInfoFlags flags, CMSampleBufferRef sample) {
                @autoreleasepool {
                    bool key = false;
                    NSData *packet = (err || !sample || (flags & kVTEncodeInfo_FrameDropped))
                                         ? nil
                                         : annexB(sample, &key);
                    void *context = reply->job;
                    reply->job = NULL;
                    callback(context, (__bridge_retained void *)packet, key);
                }
            });
    }
}

void fw_encoder_drain(VTCompressionSessionRef session) {
    VTCompressionSessionCompleteFrames(session, kCMTimeInvalid);
}

CVPixelBufferRef fw_encoder_upload(VTCompressionSessionRef session, const uint8_t *bytes, size_t len) {
    @autoreleasepool {
        CVPixelBufferRef frame = NULL;
        CVPixelBufferPoolRef pool = VTCompressionSessionGetPixelBufferPool(session);
        if (!pool || CVPixelBufferPoolCreatePixelBuffer(NULL, pool, &frame))
            return NULL;
        size_t w = CVPixelBufferGetWidth(frame), h = CVPixelBufferGetHeight(frame);
        if (CVPixelBufferGetPixelFormatType(frame) != kCVPixelFormatType_32BGRA || w * h * 4 != len ||
            CVPixelBufferLockBaseAddress(frame, 0)) {
            CVPixelBufferRelease(frame);
            return NULL;
        }
        uint8_t *dst = CVPixelBufferGetBaseAddress(frame);
        size_t stride = CVPixelBufferGetBytesPerRow(frame);
        if (dst && stride >= w * 4) {
            for (size_t y = 0; y < h; y++)
                memcpy(dst + y * stride, bytes + y * w * 4, w * 4);
        }
        CVPixelBufferUnlockBaseAddress(frame, 0);
        if (!dst || stride < w * 4) {
            CVPixelBufferRelease(frame);
            return NULL;
        }
        return frame;
    }
}

void *fw_encode(VTCompressionSessionRef session, CVPixelBufferRef frame, int64_t pts, bool force,
                bool *sync) {
    @autoreleasepool {
        NSDictionary *options = force
                                    ? @{(__bridge NSString *)kVTEncodeFrameOptionKey_ForceKeyFrame : @YES}
                                    : nil;
        __block NSData *packet = nil;
        __block bool key = false;
        OSStatus status = VTCompressionSessionEncodeFrameWithOutputHandler(
            session, frame, CMTimeMake(pts, 10000000), kCMTimeInvalid, (__bridge CFDictionaryRef)options,
            NULL, ^(OSStatus err, VTEncodeInfoFlags flags, CMSampleBufferRef sample) {
                (void)flags;
                if (!err && sample)
                    packet = annexB(sample, &key);
            });
        if (status || VTCompressionSessionCompleteFrames(session, kCMTimeInvalid))
            return NULL;
        *sync = key;
        return (__bridge_retained void *)packet;
    }
}
const uint8_t *fw_data_bytes(void *p, size_t *len) {
    NSData *data = (__bridge NSData *)p;
    *len = data.length;
    return data.bytes;
}
void fw_data_free(void *p) { CFRelease(p); }
