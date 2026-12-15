#import <ApplicationServices/ApplicationServices.h>
#import <AudioToolbox/AudioToolbox.h>
#import <CoreMedia/CoreMedia.h>
#import <ScreenCaptureKit/ScreenCaptureKit.h>
#import <mach/mach_time.h>

extern uint32_t fw_privacy_window(uint32_t display);
extern bool fw_privacy_unfiltered_begin(void);
extern void fw_privacy_unfiltered_end(void);

// One latest image per display, and at most 200 ms of system audio. Neither
// producer may wait for network or encoder work on the consumer thread.
@interface FWStream : NSObject <SCStreamOutput, SCStreamDelegate> {
  @public
    NSCondition *condition;
    CVPixelBufferRef image;
    uint64_t displayTime;
    NSMutableData *audio;
    BOOL stopped;
    BOOL blank;
    BOOL unfiltered;
    SCStreamOutputType outputType;
}
@property(nonatomic, strong) SCStream *capture;
@property(nonatomic, strong) SCStreamConfiguration *config;
@end
@implementation FWStream
- (void)dealloc {
    if (unfiltered)
        fw_privacy_unfiltered_end();
    if (image)
        CVPixelBufferRelease(image);
}
- (void)stream:(SCStream *)stream didStopWithError:(NSError *)error {
    [condition lock];
    stopped = YES;
    [condition broadcast];
    [condition unlock];
}
- (void)stream:(SCStream *)stream
    didOutputSampleBuffer:(CMSampleBufferRef)sample
                   ofType:(SCStreamOutputType)type {
    if (!CMSampleBufferIsValid(sample) || !CMSampleBufferDataIsReady(sample))
        return;
    if (type == SCStreamOutputTypeScreen) {
        NSArray *attachments = (__bridge NSArray *)CMSampleBufferGetSampleAttachmentsArray(sample, false);
        SCFrameStatus status = [attachments.firstObject[SCStreamFrameInfoStatus] integerValue];
        // Blank/suspended samples may have no image. They invalidate the
        // last frame, unlike idle samples on an unchanged desktop.
        if (status == SCFrameStatusIdle)
            return;
        if (status == SCFrameStatusBlank || status == SCFrameStatusSuspended ||
            status == SCFrameStatusStopped) {
            [condition lock];
            if (image)
                CVPixelBufferRelease(image);
            image = NULL;
            blank = YES;
            [condition signal];
            [condition unlock];
            return;
        }
        if (status != SCFrameStatusComplete && status != SCFrameStatusStarted)
            return;
        CVPixelBufferRef buffer = CMSampleBufferGetImageBuffer(sample);
        if (!buffer)
            return;
        [condition lock];
        blank = NO;
        if (image)
            CVPixelBufferRelease(image);
        image = CVPixelBufferRetain(buffer);
        uint64_t now = mach_absolute_time();
        uint64_t tick = [attachments.firstObject[SCStreamFrameInfoDisplayTime] unsignedLongLongValue];
        displayTime = tick && tick < now ? tick : now;
        [condition signal];
        [condition unlock];
    } else if (type == SCStreamOutputTypeAudio) {
        const AudioStreamBasicDescription *fmt =
            CMAudioFormatDescriptionGetStreamBasicDescription(CMSampleBufferGetFormatDescription(sample));
        if (!fmt || fmt->mFormatID != kAudioFormatLinearPCM ||
            !(fmt->mFormatFlags & kAudioFormatFlagIsFloat) || fmt->mBitsPerChannel != 32 ||
            fmt->mChannelsPerFrame != 2 || fmt->mSampleRate != 48000)
            return;
        struct {
            AudioBufferList list;
            AudioBuffer extra;
        } storage = {};
        AudioBufferList *list = &storage.list;
        CMBlockBufferRef block = NULL;
        if (CMSampleBufferGetAudioBufferListWithRetainedBlockBuffer(sample, NULL, list, sizeof(storage),
                                                                    NULL, NULL, 0, &block))
            return;
        CMItemCount n = CMSampleBufferGetNumSamples(sample);
        if (n > 0 && n <= 9600) {
            NSMutableData *chunk = [NSMutableData dataWithLength:n * 2 * sizeof(float)];
            float *out = chunk.mutableBytes;
            if (list->mNumberBuffers == 2 && list->mBuffers[0].mDataByteSize >= n * 4 &&
                list->mBuffers[1].mDataByteSize >= n * 4) {
                for (int i = 0; i < n; i++) {
                    out[2 * i] = ((float *)list->mBuffers[0].mData)[i];
                    out[2 * i + 1] = ((float *)list->mBuffers[1].mData)[i];
                }
            } else if (list->mNumberBuffers == 1 && list->mBuffers[0].mDataByteSize >= n * 8) {
                memcpy(out, list->mBuffers[0].mData, n * 8);
            } else {
                CFRelease(block);
                return;
            }
            [condition lock];
            [audio appendData:chunk];
            if (audio.length > 9600 * 8)
                [audio replaceBytesInRange:NSMakeRange(0, audio.length - 9600 * 8)
                                 withBytes:NULL
                                    length:0];
            [condition unlock];
        }
        CFRelease(block);
    }
}
@end

// Detach only this owner's output. Keep SCStream alive until the native
// stop callback arrives, even when a slow system outlives our bounded wait.
static int closeCapture(FWStream *s) {
    SCStream *capture = s.capture;
    if (!capture)
        return 0;
    s.capture = nil;
    [s->condition lock];
    BOOL ended = s->stopped;
    s->stopped = YES;
    [s->condition broadcast];
    [s->condition unlock];
    [capture removeStreamOutput:s type:s->outputType error:nil];
    if (ended)
        return 0;
    dispatch_semaphore_t done = dispatch_semaphore_create(0);
    __block int code = 0;
    [capture stopCaptureWithCompletionHandler:^(NSError *error) {
        (void)capture;
        code = (int)error.code;
        dispatch_semaphore_signal(done);
    }];
    if (dispatch_semaphore_wait(done, dispatch_time(DISPATCH_TIME_NOW, 2 * NSEC_PER_SEC)))
        return -1;
    return code;
}

static SCWindow *coverWindow(SCShareableContent *content, uint32_t cover) {
    for (SCWindow *window in content.windows) {
        if (window.windowID == cover && window.owningApplication.processID == getpid())
            return window;
    }
    return nil;
}

// Some systems omit hidden panels from the desktop list. The current-process
// query also enumerates our ordered-out windows without capturing the desktop.
static SCWindow *privacyPanel(SCShareableContent *content, uint32_t cover) {
    if (!cover)
        return nil;
    SCWindow *panel = coverWindow(content, cover);
    if (panel)
        return panel;
    if (@available(macOS 14.4, *)) {
        dispatch_semaphore_t ready = dispatch_semaphore_create(0);
        __block SCWindow *own = nil;
        [SCShareableContent getCurrentProcessShareableContentWithCompletionHandler:^(
                                SCShareableContent *local, NSError *error) {
            if (!error)
                own = coverWindow(local, cover);
            dispatch_semaphore_signal(ready);
        }];
        if (!dispatch_semaphore_wait(ready, dispatch_time(DISPATCH_TIME_NOW, NSEC_PER_SEC)))
            return own;
    }
    return nil;
}

bool fw_capture_permitted(void) { return CGPreflightScreenCaptureAccess(); }
void *fw_capture_open(uint32_t displayID, uint32_t width, uint32_t height, bool audioOnly, bool cursor,
                      bool nv12) {
    @autoreleasepool {
        if (@available(macOS 13.0, *)) {
            if (!CGPreflightScreenCaptureAccess())
                return NULL;
            // Reserve a stable, initially hidden panel before enumerating windows.
            // Exclusion must already be installed when the controller toggles privacy.
            uint32_t cover = audioOnly ? 0 : fw_privacy_window(displayID);
            dispatch_semaphore_t signal = dispatch_semaphore_create(0);
            __block SCShareableContent *content = nil;
            [SCShareableContent
                getShareableContentExcludingDesktopWindows:NO
                                       onScreenWindowsOnly:NO
                                         completionHandler:^(SCShareableContent *value, NSError *error) {
                                             content = error ? nil : value;
                                             dispatch_semaphore_signal(signal);
                                         }];
            if (dispatch_semaphore_wait(signal, dispatch_time(DISPATCH_TIME_NOW, 5 * NSEC_PER_SEC)))
                return NULL;
            SCDisplay *selected = nil;
            for (SCDisplay *display in content.displays) {
                if (display.displayID == displayID) {
                    selected = display;
                    break;
                }
            }
            if (!selected)
                return NULL;
            FWStream *s = [FWStream new];
            SCWindow *panel = privacyPanel(content, cover);
            if (!audioOnly && !panel) {
                // Keep ordinary viewing available, but never send a black overlay
                // to the controller or claim protection without the filter.
                if (!fw_privacy_unfiltered_begin())
                    return NULL;
                s->unfiltered = YES;
            }
            SCContentFilter *filter = [[SCContentFilter alloc] initWithDisplay:selected
                                                              excludingWindows:panel ? @[ panel ] : @[]];
            SCStreamConfiguration *cfg = [SCStreamConfiguration new];
            if (@available(macOS 14.0, *)) {
                if (!audioOnly)
                    cfg.captureResolution = SCCaptureResolutionBest;
            }
            cfg.width = width;
            cfg.height = height;
            // ScreenCaptureKit retains a small surface pool, not a FIFO.
            // The callback above holds only the newest unconsumed image.
            cfg.queueDepth = audioOnly ? 3 : 6;
            // Follow the native display clock. The host paces lower negotiated frame rates.
            cfg.minimumFrameInterval = audioOnly ? CMTimeMake(1, 1) : kCMTimeZero;
            cfg.showsCursor = cursor;
            cfg.pixelFormat =
                nv12 ? kCVPixelFormatType_420YpCbCr8BiPlanarVideoRange : kCVPixelFormatType_32BGRA;
            if (nv12)
                cfg.colorMatrix = kCGDisplayStreamYCbCrMatrix_ITU_R_709_2;
            if (!audioOnly)
                cfg.colorSpaceName = kCGColorSpaceSRGB;
            cfg.capturesAudio = audioOnly;
            cfg.excludesCurrentProcessAudio = YES;
            cfg.channelCount = 2;
            cfg.sampleRate = 48000;
            s->condition = [NSCondition new];
            s->audio = [NSMutableData data];
            s.config = cfg;
            s.capture = [[SCStream alloc] initWithFilter:filter configuration:cfg delegate:s];
            SCStreamOutputType type = audioOnly ? SCStreamOutputTypeAudio : SCStreamOutputTypeScreen;
            s->outputType = type;
            dispatch_queue_attr_t attrs = dispatch_queue_attr_make_with_qos_class(
                DISPATCH_QUEUE_SERIAL, QOS_CLASS_USER_INTERACTIVE, 0);
            dispatch_queue_t queue = dispatch_queue_create("OpenUUYC.capture", attrs);
            if (![s.capture addStreamOutput:s type:type sampleHandlerQueue:queue error:nil]) {
                s.capture = nil;
                return NULL;
            }
            __block BOOL started = NO;
            __block BOOL abandoned = NO;
            SCStream *capture = s.capture;
            [capture startCaptureWithCompletionHandler:^(NSError *error) {
                @synchronized(s) {
                    if (abandoned) {
                        // The initial stop may have raced an unfinished start.
                        if (!error)
                            [capture stopCaptureWithCompletionHandler:^(NSError *stopError) {
                                (void)capture;
                                (void)stopError;
                            }];
                        return;
                    }
                    started = (error == nil);
                }
                dispatch_semaphore_signal(signal);
            }];
            BOOL timeout =
                dispatch_semaphore_wait(signal, dispatch_time(DISPATCH_TIME_NOW, 5 * NSEC_PER_SEC)) != 0;
            @synchronized(s) {
                abandoned = timeout || !started;
            }
            if (abandoned) {
                closeCapture(s);
                return NULL;
            }
            return (__bridge_retained void *)s;
        }
        return NULL;
    }
}
// The video worker is the only caller. Keep the display stream alive while
// control moves between a cursor in the video and one drawn by the viewer.
bool fw_capture_cursor(void *handle, bool visible) {
    @autoreleasepool {
        FWStream *s = (__bridge FWStream *)handle;
        if (s.config.showsCursor == visible)
            return true;
        dispatch_semaphore_t ready = dispatch_semaphore_create(0);
        __block BOOL updated = NO;
        s.config.showsCursor = visible;
        [s.capture updateConfiguration:s.config
                     completionHandler:^(NSError *error) {
                         updated = (error == nil);
                         dispatch_semaphore_signal(ready);
                     }];
        return !dispatch_semaphore_wait(ready, dispatch_time(DISPATCH_TIME_NOW, NSEC_PER_SEC)) && updated;
    }
}

int fw_capture_close(void *handle) {
    @autoreleasepool {
        FWStream *s = CFBridgingRelease(handle);
        return closeCapture(s);
    }
}
int fw_capture_video(void *handle, CVPixelBufferRef *out, uint32_t w, uint32_t h, uint32_t ms,
                     uint64_t *ageNs) {
    @autoreleasepool {
        FWStream *s = (__bridge FWStream *)handle;
        [s->condition lock];
        if (!s->image && !s->stopped && !s->blank && ms)
            [s->condition waitUntilDate:[NSDate dateWithTimeIntervalSinceNow:ms / 1000.0]];
        CVPixelBufferRef image = s->image;
        uint64_t displayed = s->displayTime;
        s->image = NULL;
        BOOL stopped = s->stopped;
        BOOL blank = s->blank;
        s->blank = NO;
        [s->condition unlock];
        if (stopped || blank) {
            if (image)
                CVPixelBufferRelease(image);
            return stopped ? -1 : 2;
        }
        if (!image)
            return 0;
        if (CVPixelBufferGetWidth(image) != w || CVPixelBufferGetHeight(image) != h ||
            CVPixelBufferGetPixelFormatType(image) != s.config.pixelFormat) {
            CVPixelBufferRelease(image);
            return -1;
        }
        // Include time spent waiting for an encoder slot, even when
        // the latest frame was already available at the start of the call.
        CMTime age = CMClockMakeHostTimeFromSystemUnits(mach_absolute_time() - displayed);
        *ageNs = CMTimeConvertScale(age, NSEC_PER_SEC, kCMTimeRoundingMethod_Default).value;
        *out = image;
        return 1;
    }
}

bool fw_pixel_nv12(CVPixelBufferRef image) {
    return CVPixelBufferGetPixelFormatType(image) == kCVPixelFormatType_420YpCbCr8BiPlanarVideoRange &&
           CVPixelBufferGetPlaneCount(image) == 2;
}
void fw_pixel_free(CVPixelBufferRef image) { CVPixelBufferRelease(image); }

// Some displays briefly deliver complete, black frames on wake. Inspect a
// sparse grid in place. Neither the pixels nor a screenshot leave Core Video.
bool fw_pixel_has_content(CVPixelBufferRef image) {
    bool nv12 = fw_pixel_nv12(image);
    if ((!nv12 && CVPixelBufferGetPixelFormatType(image) != kCVPixelFormatType_32BGRA) ||
        CVPixelBufferLockBaseAddress(image, kCVPixelBufferLock_ReadOnly) != kCVReturnSuccess)
        return false;
    const uint8_t *base =
        nv12 ? CVPixelBufferGetBaseAddressOfPlane(image, 0) : CVPixelBufferGetBaseAddress(image);
    size_t stride =
        nv12 ? CVPixelBufferGetBytesPerRowOfPlane(image, 0) : CVPixelBufferGetBytesPerRow(image);
    size_t width = CVPixelBufferGetWidth(image), height = CVPixelBufferGetHeight(image);
    size_t stepX = MAX(1, width / 160), stepY = MAX(1, height / 90);
    unsigned visible = 0;
    for (size_t y = 0; base && y < height && visible < 16; y += stepY) {
        const uint8_t *row = base + y * stride;
        for (size_t x = 0; x < width && visible < 16; x += stepX) {
            // Video-range luma starts at 16. Only inspect the Y plane.
            const uint8_t *p = row + x * (nv12 ? 1 : 4);
            if (nv12 ? p[0] > 30 : (p[0] > 16 || p[1] > 16 || p[2] > 16))
                ++visible;
        }
    }
    CVPixelBufferUnlockBaseAddress(image, kCVPixelBufferLock_ReadOnly);
    return visible >= 16;
}

// Only the software encoder needs packed BGRA rows.
int fw_pixel_copy(CVPixelBufferRef image, uint8_t *dest, size_t len) {
    size_t w = CVPixelBufferGetWidth(image), h = CVPixelBufferGetHeight(image);
    int result = -1;
    if (CVPixelBufferGetPixelFormatType(image) == kCVPixelFormatType_32BGRA && w * h * 4 == len &&
        CVPixelBufferLockBaseAddress(image, kCVPixelBufferLock_ReadOnly) == kCVReturnSuccess) {
        const uint8_t *src = CVPixelBufferGetBaseAddress(image);
        size_t stride = CVPixelBufferGetBytesPerRow(image);
        if (src && stride >= w * 4) {
            for (size_t y = 0; y < h; y++)
                memcpy(dest + y * w * 4, src + y * stride, w * 4);
            result = 1;
        }
        CVPixelBufferUnlockBaseAddress(image, kCVPixelBufferLock_ReadOnly);
    }
    return result;
}
int fw_capture_audio(void *handle, float *dest, size_t length) {
    FWStream *s = (__bridge FWStream *)handle;
    [s->condition lock];
    int status = s->stopped ? -1 : 0;
    size_t bytes = length * sizeof(float);
    if (!status && s->audio.length >= bytes) {
        memcpy(dest, s->audio.bytes, bytes);
        [s->audio replaceBytesInRange:NSMakeRange(0, bytes) withBytes:NULL length:0];
        status = 1;
    }
    [s->condition unlock];
    return status;
}
