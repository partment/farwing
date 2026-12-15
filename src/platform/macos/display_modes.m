#import <AppKit/AppKit.h>
#import <CoreGraphics/CoreGraphics.h>
#include <stdbool.h>

// CGVirtualDisplay is not in the public SDK. Load the classes dynamically
// so a system without them can continue to use its ordinary display.
@protocol FWDescriptor
- (void)setQueue:(dispatch_queue_t)queue;
- (void)setName:(NSString *)name;
- (void)setVendorID:(uint32_t)value;
- (void)setProductID:(uint32_t)value;
- (void)setSerialNum:(uint32_t)value;
- (void)setMaxPixelsWide:(uint32_t)value;
- (void)setMaxPixelsHigh:(uint32_t)value;
- (void)setSizeInMillimeters:(CGSize)value;
- (void)setRedPrimary:(CGPoint)value;
- (void)setGreenPrimary:(CGPoint)value;
- (void)setBluePrimary:(CGPoint)value;
- (void)setWhitePoint:(CGPoint)value;
@end
@protocol FWSettings
- (void)setHiDPI:(uint32_t)value;
- (void)setModes:(NSArray *)modes;
@end
@protocol FWMode
- (instancetype)initWithWidth:(uint32_t)width height:(uint32_t)height refreshRate:(double)rate;
@end
@protocol FWVirtual
- (instancetype)initWithDescriptor:(id)descriptor;
- (bool)applySettings:(id)settings;
- (CGDirectDisplayID)displayID;
@end

bool fw_display_placeholder(uint32_t display) {
    // WindowServer's sole synthetic "unkn"/"virt" fallback on a headless Mac.
    // Never replace a physical monitor or a third-party virtual display.
    CGDirectDisplayID ids[2];
    uint32_t count = 0;
    return CGGetOnlineDisplayList(2, ids, &count) == kCGErrorSuccess && count == 1 && ids[0] == display &&
           CGDisplayIsMain(display) && CGDisplayIsActive(display) &&
           CGDisplayVendorNumber(display) == 0x756e6b6e && CGDisplayModelNumber(display) == 0x76697274;
}

static bool applyModes(id<FWVirtual> display, bool retina, uint32_t hz) {
    id<FWSettings> settings = [NSClassFromString(@"CGVirtualDisplaySettings") new];
    Class modeClass = NSClassFromString(@"CGVirtualDisplayMode");
    if (!settings || !modeClass)
        return false;
    uint32_t divisor = retina ? 2 : 1;
    NSMutableArray *modes = [NSMutableArray array];
    for (NSNumber *n in @[ @3840, @2560, @1920, @1280 ]) {
        uint32_t w = n.unsignedIntValue / divisor;
        id<FWMode> mode = [(id<FWMode>)[modeClass alloc] initWithWidth:w
                                                                height:w * 9 / 16
                                                           refreshRate:hz];
        if (!mode)
            return false;
        [modes addObject:mode];
    }
    [settings setHiDPI:retina ? 1 : 0];
    [settings setModes:modes];
    return [display applySettings:settings];
}

void *fw_headless_create(uint32_t original, uint32_t *created) {
    @autoreleasepool {
        @try {
            if (!fw_display_placeholder(original))
                return NULL;
            id<FWDescriptor> descriptor = [NSClassFromString(@"CGVirtualDisplayDescriptor") new];
            if (!descriptor)
                return NULL;
            [descriptor setQueue:dispatch_get_global_queue(QOS_CLASS_USER_INITIATED, 0)];
            [descriptor setName:@"OpenUUYC 4K"];
            [descriptor setVendorID:0x5541];
            [descriptor setProductID:0x5543];
            [descriptor setSerialNum:1];
            [descriptor setMaxPixelsWide:3840];
            [descriptor setMaxPixelsHigh:2160];
            [descriptor setSizeInMillimeters:CGSizeMake(598, 336)];
            [descriptor setRedPrimary:CGPointMake(0.64, 0.33)];
            [descriptor setGreenPrimary:CGPointMake(0.30, 0.60)];
            [descriptor setBluePrimary:CGPointMake(0.15, 0.06)];
            [descriptor setWhitePoint:CGPointMake(0.3127, 0.329)];
            id<FWVirtual> display = [(id<FWVirtual>)[NSClassFromString(@"CGVirtualDisplay") alloc]
                initWithDescriptor:descriptor];
            if (!display || ![display displayID])
                return NULL;
            *created = [display displayID];
            return (__bridge_retained void *)display;
        } @catch (NSException *exception) {
            return NULL;
        }
    }
}
bool fw_headless_configure(void *handle, bool retina, uint32_t hz) {
    @autoreleasepool {
        @try {
            return applyModes((__bridge id<FWVirtual>)handle, retina, hz);
        } @catch (NSException *exception) {
            return false;
        }
    }
}
void fw_headless_release(void *handle) {
    @autoreleasepool {
        CFRelease(handle);
    }
}

typedef struct {
    uint32_t width, height, hz, scale;
    int32_t mode;
} FWDisplayMode;

static NSArray *displayModes(uint32_t display) {
    NSDictionary *options = @{(__bridge NSString *)kCGDisplayShowDuplicateLowResolutionModes : @YES};
    return CFBridgingRelease(CGDisplayCopyAllDisplayModes(display, (__bridge CFDictionaryRef)options));
}

static FWDisplayMode modeInfo(CGDisplayModeRef mode, bool rotated) {
    size_t width = CGDisplayModeGetPixelWidth(mode), height = CGDisplayModeGetPixelHeight(mode);
    size_t logical = CGDisplayModeGetWidth(mode);
    double hz = CGDisplayModeGetRefreshRate(mode);
    // Keep variable refresh unspecified. Only the active NSScreen can supply its ceiling.
    return (FWDisplayMode){rotated ? height : width, rotated ? width : height, hz >= 1 ? round(hz) : 0,
                           logical ? round(100.0 * width / logical) : 0,
                           CGDisplayModeGetIODisplayModeID(mode)};
}

bool fw_display_current_mode(uint32_t display, int32_t *value) {
    CGDisplayModeRef mode = CGDisplayCopyDisplayMode(display);
    if (!mode)
        return false;
    *value = CGDisplayModeGetIODisplayModeID(mode);
    CGDisplayModeRelease(mode);
    return true;
}

int fw_display_modes(uint32_t display, FWDisplayMode *out, size_t capacity) {
    @autoreleasepool {
        size_t n = 0;
        bool rotated = ((int)lround(CGDisplayRotation(display)) % 180) != 0;
        for (id object in displayModes(display)) {
            CGDisplayModeRef mode = (__bridge CGDisplayModeRef)object;
            if (!CGDisplayModeIsUsableForDesktopGUI(mode))
                continue;
            if (n == capacity)
                break;
            out[n++] = modeInfo(mode, rotated);
        }
        return (int)n;
    }
}

int32_t fw_display_set_mode(uint32_t display, const FWDisplayMode *wanted) {
    @autoreleasepool {
        bool rotated = ((int)lround(CGDisplayRotation(display)) % 180) != 0;
        for (id object in displayModes(display)) {
            CGDisplayModeRef mode = (__bridge CGDisplayModeRef)object;
            FWDisplayMode info = modeInfo(mode, rotated);
            if (info.mode != wanted->mode || info.width != wanted->width ||
                info.height != wanted->height || info.scale != wanted->scale || info.hz != wanted->hz ||
                !CGDisplayModeIsUsableForDesktopGUI(mode))
                continue;
            CGDisplayConfigRef config = NULL;
            CGError result = CGBeginDisplayConfiguration(&config);
            if (result)
                return result;
            result = CGConfigureDisplayWithDisplayMode(config, display, mode, NULL);
            if (result) {
                CGCancelDisplayConfiguration(config);
                return result;
            }
            return CGCompleteDisplayConfiguration(config, kCGConfigureForSession);
        }
        return kCGErrorIllegalArgument;
    }
}
