#import <AVFoundation/AVFoundation.h>
#import <AppKit/AppKit.h>
#import <ApplicationServices/ApplicationServices.h>
#import <CoreText/CoreText.h>
#import <IOKit/pwr_mgt/IOPMLib.h>
#import <ImageIO/ImageIO.h>
#import <QuartzCore/CAMetalLayer.h>
#import <QuartzCore/CAMediaTimingFunction.h>
#import <ServiceManagement/ServiceManagement.h>
#import <SystemConfiguration/SystemConfiguration.h>
#import <objc/runtime.h>
#include <libproc.h>
#include <stdbool.h>

typedef struct {
    uint32_t id;
    int32_t left, top;
    uint32_t width, height, hz, scale, primary;
} FWDisplay;

// A variable-refresh mode can have no fixed Core Graphics frequency.
// Only ask AppKit about the matching live screen, never the fastest other mode.
static uint32_t screenRefresh(uint32_t display) {
    @autoreleasepool {
        __block NSInteger rate = 0;
        void (^resolve)(void) = ^{
            for (NSScreen *screen in NSScreen.screens) {
                if ([screen.deviceDescription[@"NSScreenNumber"] unsignedIntValue] == display) {
                    rate = screen.maximumFramesPerSecond;
                    break;
                }
            }
        };
        if (NSThread.isMainThread) {
            resolve();
        } else {
            // A worker can outlive the AppKit run loop at shutdown.
            dispatch_semaphore_t ready = dispatch_semaphore_create(0);
            dispatch_async(dispatch_get_main_queue(), ^{
                resolve();
                dispatch_semaphore_signal(ready);
            });
            if (dispatch_semaphore_wait(ready, dispatch_time(DISPATCH_TIME_NOW, 50 * NSEC_PER_MSEC)))
                return 60;
        }
        return rate > 0 ? (uint32_t)rate : 60;
    }
}
int fw_displays(FWDisplay *out, uint32_t capacity) {
    CGDirectDisplayID list[32];
    uint32_t n = 0;
    // Sleeping displays remain online but disappear from the active list.
    // Keep the same source ID while the console is waking.
    if (CGGetOnlineDisplayList(MIN(32, capacity), list, &n) != kCGErrorSuccess)
        return -1;
    int count = 0;
    for (uint32_t i = 0; i < n; i++) {
        CGDirectDisplayID d = list[i];
        if (!CGDisplayIsActive(d) && !CGDisplayIsAsleep(d))
            continue;
        if (CGDisplayIsInMirrorSet(d) && CGDisplayMirrorsDisplay(d) != kCGNullDirectDisplay)
            continue;
        CGRect r = CGDisplayBounds(d);
        if (CGRectIsEmpty(r))
            continue;
        CGDisplayModeRef mode = CGDisplayCopyDisplayMode(d);
        double hz = mode ? CGDisplayModeGetRefreshRate(mode) : 0;
        // Mode sizes use the panel's native axes, even when Quartz has
        // rotated the desktop. Apply the backing scale to the rotated bounds.
        double scale = mode && CGDisplayModeGetWidth(mode)
                           ? (double)CGDisplayModeGetPixelWidth(mode) / CGDisplayModeGetWidth(mode)
                           : 1;
        if (mode)
            CGDisplayModeRelease(mode);
        // CGEvent uses desktop points, including negative origins on external monitors.
        out[count++] = (FWDisplay){d,
                                   r.origin.x,
                                   r.origin.y,
                                   r.size.width,
                                   r.size.height,
                                   hz >= 1 ? round(hz) : screenRefresh(d),
                                   round(scale * 100),
                                   CGDisplayIsMain(d)};
    }
    return count;
}

uint64_t fw_birth(uint32_t pid) {
    struct proc_bsdinfo info = {};
    if (proc_pidinfo(pid, PROC_PIDTBSDINFO, 0, &info, sizeof(info)) != sizeof(info))
        return 0;
    return info.pbi_start_tvsec * 1000000 + info.pbi_start_tvusec;
}

// A switched-out session must never capture the next user's desktop.
int fw_console_state(void) {
    @autoreleasepool {
        NSDictionary *session = CFBridgingRelease(CGSessionCopyCurrentDictionary());
        NSNumber *user = session[(__bridge NSString *)kCGSessionUserIDKey];
        if (!user || user.unsignedIntValue != getuid() ||
            ![session[(__bridge NSString *)kCGSessionOnConsoleKey] boolValue])
            return 0;
        return [session[@"CGSSessionScreenIsLocked"] boolValue] ? 2 : 1;
    }
}
bool fw_display_asleep(uint32_t display) {
    return CGDisplayIsAsleep(display ? display : CGMainDisplayID());
}
uint32_t fw_remote_activity(void) {
    if (!fw_console_state())
        return 0;
    IOPMAssertionID activity = kIOPMNullAssertionID;
    IOReturn status = IOPMAssertionDeclareUserActivity(CFSTR("OpenUUYC remote display"),
                                                       kIOPMUserActiveRemote, &activity);
    return status == kIOReturnSuccess ? activity : 0;
}
uint32_t fw_power(bool viewing) {
    IOPMAssertionID id = 0;
    CFStringRef type = viewing ? kIOPMAssertionTypePreventUserIdleDisplaySleep
                               : kIOPMAssertionTypePreventUserIdleSystemSleep;
    return IOPMAssertionCreateWithName(type, kIOPMAssertionLevelOn, CFSTR("OpenUUYC"), &id) ==
                   kIOReturnSuccess
               ? id
               : 0;
}
void fw_release_power(uint32_t id) { IOPMAssertionRelease(id); }

int fw_startup(int action) {
    @autoreleasepool {
        if (@available(macOS 13.0, *)) {
            if (![[NSBundle mainBundle].bundlePath.pathExtension isEqual:@"app"])
                return -1;
            SMAppService *service = SMAppService.mainAppService;
            if (action == 1 && ![service registerAndReturnError:nil])
                return -1;
            if (action == 0 && ![service unregisterAndReturnError:nil])
                return -1;
            if (service.status == SMAppServiceStatusRequiresApproval)
                return 2;
            return service.status == SMAppServiceStatusEnabled ? 1 : 0;
        }
        return -1;
    }
}

// Pass a private pasteboard name in integration tests. The application uses
// the general pasteboard. Never interpret ordinary text as a file path.
static NSPasteboard *filePasteboard(const char *name) {
    return name ? [NSPasteboard pasteboardWithName:[NSString stringWithUTF8String:name]]
                : NSPasteboard.generalPasteboard;
}

uint64_t fw_pasteboard_generation(const char *name) {
    @autoreleasepool {
        return (uint64_t)filePasteboard(name).changeCount;
    }
}

bool fw_pasteboard_files(const char *name, void *context, void (*append)(void *, const char *)) {
    @autoreleasepool {
        NSPasteboard *board = filePasteboard(name);
        if (![board.types containsObject:NSPasteboardTypeFileURL])
            return true;
        // Reading each advertised URL lets us reject an incomplete selection.
        // Do not convert pasted strings or non-local URLs into filesystem paths.
        NSArray<NSPasteboardItem *> *items = board.pasteboardItems;
        if (!items.count || items.count > 100000)
            return false;
        for (NSPasteboardItem *item in items) {
            NSString *value = [item stringForType:NSPasteboardTypeFileURL];
            NSURL *url = value ? [NSURL URLWithString:value] : nil;
            if (!url.isFileURL ||
                (url.host.length && ![url.host.lowercaseString isEqualToString:@"localhost"]))
                return false;
            const char *path = url.fileSystemRepresentation;
            if (!path || *path != '/')
                return false;
            append(context, path);
        }
        return true;
    }
}

bool fw_pasteboard_put_files(const char *name, uint64_t expected, const char *const *paths, size_t count,
                             uint64_t *stamp) {
    @autoreleasepool {
        NSPasteboard *board = filePasteboard(name);
        NSMutableArray<NSURL *> *items = [NSMutableArray arrayWithCapacity:count];
        for (size_t i = 0; i < count; ++i) {
            NSString *path =
                [NSFileManager.defaultManager stringWithFileSystemRepresentation:paths[i]
                                                                          length:strlen(paths[i])];
            if (!path.isAbsolutePath)
                return false;
            [items addObject:[NSURL fileURLWithPath:path]];
        }
        // Building the URLs can consult the filesystem. Check ownership again
        // after that work, immediately before replacing the clipboard.
        if (!items.count || (uint64_t)board.changeCount != expected)
            return false;
        [board clearContents];
        if (![board writeObjects:items])
            return false;
        *stamp = (uint64_t)board.changeCount;
        return true;
    }
}

void fw_release_test_pasteboard(const char *name) {
    @autoreleasepool {
        if (name)
            [filePasteboard(name) releaseGlobally];
    }
}

uint32_t fw_primary_dpi(uint32_t width, uint32_t height) {
    CGSize mm = CGDisplayScreenSize(CGMainDisplayID());
    if (mm.width <= 0 || mm.height <= 0)
        return 0;
    return (uint32_t)round(25.4 * hypot(width, height) / hypot(mm.width, mm.height));
}
bool fw_computer_name(char *name, size_t capacity) {
    @autoreleasepool {
        NSString *value = CFBridgingRelease(SCDynamicStoreCopyComputerName(NULL, NULL));
        return value.length && [value getCString:name maxLength:capacity encoding:NSUTF8StringEncoding];
    }
}

// Use the wallpaper file of the primary display. Never take a desktop screenshot.
bool fw_wallpaper_path(char *path, size_t capacity) {
    @autoreleasepool {
        __block NSURL *url = nil;
        void (^resolve)(void) = ^{
            NSScreen *screen = NSScreen.screens.firstObject;
            if (screen)
                url = [NSWorkspace.sharedWorkspace desktopImageURLForScreen:screen];
        };
        if (NSThread.isMainThread) {
            resolve();
        } else {
            // The publication worker can outlive the AppKit event loop on shutdown.
            dispatch_semaphore_t ready = dispatch_semaphore_create(0);
            dispatch_async(dispatch_get_main_queue(), ^{
                resolve();
                dispatch_semaphore_signal(ready);
            });
            if (dispatch_semaphore_wait(ready, dispatch_time(DISPATCH_TIME_NOW, 2 * NSEC_PER_SEC)))
                return false;
        }
        return url.isFileURL && [url getFileSystemRepresentation:path maxLength:capacity];
    }
}

// ImageIO also handles Apple's multi-image HEIC wallpapers. Render only a
// bounded still frame in sRGB, with no EXIF data or embedded location metadata.
bool fw_wallpaper_pixels(const uint8_t *bytes, size_t count, uint8_t *rgba, uint32_t limit,
                         uint32_t *width, uint32_t *height) {
    @autoreleasepool {
        NSData *data = [NSData dataWithBytesNoCopy:(void *)bytes length:count freeWhenDone:NO];
        CGImageSourceRef source = CGImageSourceCreateWithData((__bridge CFDataRef)data, NULL);
        if (!source)
            return false;
        NSDictionary *options = @{
            (__bridge NSString *)kCGImageSourceCreateThumbnailFromImageAlways : @YES,
            (__bridge NSString *)kCGImageSourceCreateThumbnailWithTransform : @YES,
            (__bridge NSString *)kCGImageSourceThumbnailMaxPixelSize : @(limit),
        };
        size_t index = CGImageSourceGetPrimaryImageIndex(source);
        CGImageRef thumbnail =
            CGImageSourceCreateThumbnailAtIndex(source, index, (__bridge CFDictionaryRef)options);
        CFRelease(source);
        if (!thumbnail)
            return false;
        size_t w = CGImageGetWidth(thumbnail), h = CGImageGetHeight(thumbnail);
        if (!w || !h || w > limit || h > limit) {
            CGImageRelease(thumbnail);
            return false;
        }
        CGColorSpaceRef space = CGColorSpaceCreateWithName(kCGColorSpaceSRGB);
        CGContextRef ctx = CGBitmapContextCreate(
            rgba, w, h, 8, w * 4, space, kCGBitmapByteOrder32Big | kCGImageAlphaPremultipliedLast);
        CGColorSpaceRelease(space);
        if (ctx) {
            CGContextDrawImage(ctx, CGRectMake(0, 0, w, h), thumbnail);
            CGContextRelease(ctx);
            *width = (uint32_t)w;
            *height = (uint32_t)h;
        }
        CGImageRelease(thumbnail);
        return ctx != NULL;
    }
}

// A TTC file contains multiple regional variants and weights. Return the
// selected face as well as its URL so egui doesn't silently use face zero.
bool fw_cjk_font(char *path, size_t capacity, uint32_t *index, uint32_t *fallback) {
    @autoreleasepool {
        NSString *name = @"PingFangTC-Regular";
        CTFontRef font = CTFontCreateWithName((__bridge CFStringRef)name, 14, NULL);
        if (!font)
            return false;
        NSURL *url = CFBridgingRelease(CTFontCopyAttribute(font, kCTFontURLAttribute));
        CFRelease(font);
        if (!url.isFileURL || ![url getFileSystemRepresentation:path maxLength:capacity])
            return false;
        NSArray *faces =
            CFBridgingRelease(CTFontManagerCreateFontDescriptorsFromURL((__bridge CFURLRef)url));
        *index = *fallback = UINT32_MAX;
        for (NSUInteger i = 0; i < faces.count; ++i) {
            CTFontDescriptorRef face = (__bridge CTFontDescriptorRef)faces[i];
            NSString *faceName =
                CFBridgingRelease(CTFontDescriptorCopyAttribute(face, kCTFontNameAttribute));
            if ([name isEqualToString:faceName])
                *index = (uint32_t)i;
            if ([faceName isEqualToString:@"PingFangSC-Regular"])
                *fallback = (uint32_t)i;
        }
        return *index != UINT32_MAX || *fallback != UINT32_MAX;
    }
}

// These tags are also used by permissions::Permission and the menu bar.
enum {
    FWScreenRecording = 1,
    FWAccessibility = 2,
    FWMicrophone = 3,
    FWLocalNetwork = 4,
    FWClipboard = 5,
};

bool fw_input_allowed(void) { return AXIsProcessTrusted() && CGPreflightPostEventAccess(); }

int32_t fw_microphone_permission(void) {
    @autoreleasepool {
        return (int32_t)[AVCaptureDevice authorizationStatusForMediaType:AVMediaTypeAudio];
    }
}
int32_t fw_pasteboard_permission(void) {
    @autoreleasepool {
        if (@available(macOS 15.4, *))
            return (int32_t)NSPasteboard.generalPasteboard.accessBehavior;
        return -1;
    }
}
bool fw_network_privacy_available(void) {
    if (@available(macOS 15.0, *))
        return true;
    return false;
}

// Called only for an explicit local click. Checking status must not prompt,
// open a capture stream or use network traffic to infer LAN access.
bool fw_manage_permission(uint32_t kind) {
    @autoreleasepool {
        NSString *pane;
        NSString *settings = @"x-apple.systempreferences:com.apple.preference.security?";
        switch (kind) {
        case FWScreenRecording:
            if (!CGPreflightScreenCaptureAccess() && CGRequestScreenCaptureAccess())
                return true;
            pane = @"Privacy_ScreenCapture";
            break;
        case FWAccessibility:
            if (!AXIsProcessTrusted()) {
                NSDictionary *opts = @{(__bridge NSString *)kAXTrustedCheckOptionPrompt : @YES};
                if (AXIsProcessTrustedWithOptions((__bridge CFDictionaryRef)opts))
                    return true;
            } else if (!CGPreflightPostEventAccess() && CGRequestPostEventAccess()) {
                return true;
            }
            pane = @"Privacy_Accessibility";
            break;
        case FWMicrophone:
            if (fw_microphone_permission() == AVAuthorizationStatusNotDetermined) {
                [AVCaptureDevice requestAccessForMediaType:AVMediaTypeAudio
                                         completionHandler:^(BOOL granted) {
                                             (void)granted;
                                         }];
                return true;
            }
            pane = @"Privacy_Microphone";
            break;
        case FWLocalNetwork:
            if (!fw_network_privacy_available())
                return false;
            settings = @"x-apple.systempreferences:com.apple.settings.PrivacySecurity.extension?";
            pane = @"privacy-localnetwork";
            break;
        case FWClipboard:
            if (fw_pasteboard_permission() <= 0)
                return false;
            settings = @"x-apple.systempreferences:com.apple.settings.PrivacySecurity.extension?";
            pane = @"privacy-pasteboard";
            break;
        default:
            return false;
        }
        NSURL *url = [NSURL URLWithString:[settings stringByAppendingString:pane]];
        return [NSWorkspace.sharedWorkspace openURL:url];
    }
}

// Keep the viewer role on the actual NSWindow, including detached displays.
// Keep the regular window in its Space. AppKit's native fullscreen Space can
// reveal both the menu and a title bar even for a transparent hidden title.
static char FWViewerKey;
static NSUInteger FWFocusOrder;

@interface FWViewer : NSObject
@property(nonatomic) NSUInteger focusOrder;
@property(nonatomic, weak) NSWindow *window;
@property(nonatomic) BOOL fullscreen, presenting, transitioning;
@property(nonatomic) NSUInteger transitionID;
@property(nonatomic) NSRect windowedFrame;
@property(nonatomic) NSWindowStyleMask windowedStyle;
@property(nonatomic) BOOL windowedMovable, windowedShadow;
@property(nonatomic, strong) NSColor *windowedBackground;
@property(nonatomic) NSApplicationPresentationOptions savedOptions;
@end

@implementation FWViewer
// Only the focused viewer owns the app-wide presentation options.
- (void)present:(NSNotification *)note {
    if (!self.fullscreen || self.presenting || !NSApp.active ||
        !self.window.keyWindow || self.window.miniaturized)
        return;
    self.savedOptions = NSApp.presentationOptions;
    self.presenting = YES;
    NSApp.presentationOptions = (self.savedOptions &
        ~(NSApplicationPresentationAutoHideMenuBar | NSApplicationPresentationAutoHideDock |
          NSApplicationPresentationAutoHideToolbar)) |
        NSApplicationPresentationHideMenuBar | NSApplicationPresentationHideDock;
}

- (void)restorePresentation:(NSNotification *)note {
    if (!self.presenting)
        return;
    self.presenting = NO;
    NSApp.presentationOptions = self.savedOptions;
}

- (void)fitScreen:(NSNotification *)note {
    NSWindow *window = self.window;
    NSScreen *screen = window.screen;
    if (!self.fullscreen || self.transitioning || !screen || window.miniaturized)
        return;
    if (!NSEqualRects(window.frame, screen.frame))
        [window setFrame:screen.frame display:YES];
}

- (void)finishTransition {
    NSWindow *window = self.window;
    self.transitioning = NO;
    if (self.fullscreen) {
        [self fitScreen:nil];
    } else {
        [self restorePresentation:nil];
        window.styleMask = self.windowedStyle;
        window.movable = self.windowedMovable;
        window.hasShadow = self.windowedShadow;
        window.backgroundColor = self.windowedBackground;
        // Restoring Titled recreates the three standard buttons.
        window.titlebarAppearsTransparent = YES;
        window.titleVisibility = NSWindowTitleHidden;
        for (NSWindowButton i = NSWindowCloseButton; i <= NSWindowZoomButton; i++)
            [window standardWindowButton:i].hidden = YES;
        NSRect frame = self.windowedFrame;
        if (window.screen && !NSIntersectsRect(frame, window.screen.frame))
            frame = [window constrainFrameRect:frame toScreen:window.screen];
        if (!NSEqualRects(window.frame, frame))
            [window setFrame:frame display:YES];
    }
    [window makeFirstResponder:window.contentView];
    window.contentView.needsDisplay = YES;
}

// Animate only explicit user toggles. Audio mode and Dock operations need
// their final geometry synchronously, even if a toggle is still in flight.
- (void)changeFullscreen:(BOOL)enabled animated:(BOOL)animated {
    NSWindow *window = self.window;
    if (!window || (enabled && !window.screen) || (!self.transitioning && self.fullscreen == enabled))
        return;

    BOOL starting = !self.fullscreen && !self.transitioning;
    NSUInteger transitionID = ++self.transitionID;
    self.fullscreen = enabled;
    self.transitioning = YES;
    if (starting) {
        self.windowedFrame = window.frame;
        self.windowedStyle = window.styleMask;
        self.windowedMovable = window.movable;
        self.windowedShadow = window.hasShadow;
        self.windowedBackground = window.backgroundColor;
        [self present:nil];
        window.styleMask = NSWindowStyleMaskBorderless | NSWindowStyleMaskMiniaturizable |
                           NSWindowStyleMaskClosable;
        window.movable = NO;
        // Keep the compositor's window edge and light backing out of the video.
        window.hasShadow = NO;
        window.backgroundColor = NSColor.blackColor;
        [window makeFirstResponder:window.contentView];
    }

    NSRect target = enabled ? window.screen.frame : self.windowedFrame;
    BOOL animate = animated && window.visible && !window.miniaturized &&
                   !NSWorkspace.sharedWorkspace.accessibilityDisplayShouldReduceMotion &&
                   !NSEqualRects(window.frame, target);
    // The animator proxy retargets from the current frame on a rapid reversal.
    // A zero-duration animation also cancels any previous resize immediately.
    [NSAnimationContext runAnimationGroup:^(NSAnimationContext *context) {
        context.duration = animate ? 0.28 : 0;
        context.timingFunction = [CAMediaTimingFunction functionWithName:kCAMediaTimingFunctionEaseInEaseOut];
        [window.animator setFrame:target display:YES];
    } completionHandler:^{
        if (animate && self.transitionID == transitionID)
            [self finishTransition];
    }];
    if (!animate)
        [self finishTransition];
}

- (void)willMinimize:(NSNotification *)note {
    if (self.transitioning)
        [self changeFullscreen:self.fullscreen animated:NO];
    [self restorePresentation:note];
}

- (void)focused:(NSNotification *)note {
    self.focusOrder = ++FWFocusOrder;
    [self fitScreen:note];
    [self present:note];
}

- (void)closed:(NSNotification *)note {
    ++self.transitionID;
    self.transitioning = NO;
    [self restorePresentation:note];
    self.fullscreen = NO;
    [NSNotificationCenter.defaultCenter removeObserver:self];
    objc_setAssociatedObject(note.object, &FWViewerKey, nil, OBJC_ASSOCIATION_RETAIN_NONATOMIC);
}
@end

void fw_register_viewer(void *view) {
    NSWindow *window = [(__bridge NSView *)view window];
    if (!window || objc_getAssociatedObject(window, &FWViewerKey))
        return;
    FWViewer *viewer = [FWViewer new];
    viewer.window = window;
    window.collectionBehavior = (window.collectionBehavior &
        ~(NSWindowCollectionBehaviorFullScreenPrimary | NSWindowCollectionBehaviorFullScreenAuxiliary)) |
        NSWindowCollectionBehaviorFullScreenNone;
    objc_setAssociatedObject(window, &FWViewerKey, viewer, OBJC_ASSOCIATION_RETAIN_NONATOMIC);
    if (window.keyWindow)
        viewer.focusOrder = ++FWFocusOrder;
    NSNotificationCenter *center = NSNotificationCenter.defaultCenter;
    [center addObserver:viewer selector:@selector(fitScreen:)
                   name:NSWindowDidChangeScreenNotification object:window];
    [center addObserver:viewer selector:@selector(fitScreen:)
                   name:NSApplicationDidChangeScreenParametersNotification object:nil];
    [center addObserver:viewer selector:@selector(focused:)
                   name:NSWindowDidBecomeKeyNotification object:window];
    [center addObserver:viewer selector:@selector(willMinimize:)
                   name:NSWindowWillMiniaturizeNotification object:window];
    [center addObserver:viewer selector:@selector(focused:)
                   name:NSWindowDidDeminiaturizeNotification object:window];
    [center addObserver:viewer selector:@selector(restorePresentation:)
                   name:NSWindowDidResignKeyNotification object:window];
    [center addObserver:viewer selector:@selector(restorePresentation:)
                   name:NSApplicationWillResignActiveNotification object:NSApp];
    [center addObserver:viewer selector:@selector(present:)
                   name:NSApplicationDidBecomeActiveNotification object:NSApp];
    [center addObserver:viewer selector:@selector(closed:)
                   name:NSWindowWillCloseNotification object:window];
}

bool fw_viewer_fullscreen(void *view) {
    NSWindow *window = [(__bridge NSView *)view window];
    FWViewer *viewer = objc_getAssociatedObject(window, &FWViewerKey);
    // Keep window chrome hidden and intermediate frame sizes out of preferences.
    return viewer.fullscreen || viewer.transitioning;
}

void fw_set_viewer_fullscreen(void *view, bool enabled) {
    NSWindow *window = [(__bridge NSView *)view window];
    FWViewer *viewer = objc_getAssociatedObject(window, &FWViewerKey);
    [viewer changeFullscreen:enabled animated:NO];
}

void fw_toggle_viewer_fullscreen(void *view) {
    NSWindow *window = [(__bridge NSView *)view window];
    FWViewer *viewer = objc_getAssociatedObject(window, &FWViewerKey);
    [viewer changeFullscreen:!viewer.fullscreen animated:YES];
}

static int fw_top_zone(NSRect screen, NSPoint point, CGFloat safeTop) {
    CGFloat depth = NSMaxY(screen) - point.y;
    if (NSIsEmptyRect(screen) || point.x < NSMinX(screen) || point.x >= NSMaxX(screen) ||
        depth < 0 || depth >= NSHeight(screen))
        return -1;
    if (depth <= 2)
        return 2;
    return depth <= safeTop + 8 ? 1 : 0;
}

int fw_viewer_top(void *view, double *inset, double *pointerX) {
    NSWindow *window = [(__bridge NSView *)view window];
    FWViewer *viewer = objc_getAssociatedObject(window, &FWViewerKey);
    NSScreen *display = window.screen;
    *inset = 0;
    *pointerX = 0;
    if (@available(macOS 12.0, *))
        *inset = display.safeAreaInsets.top;
    if (!viewer.fullscreen || viewer.transitioning || !display || !NSApp.active ||
        !window.keyWindow || window.miniaturized)
        return -1;
    if (NSEvent.pressedMouseButtons)
        return 0;
    NSPoint pointer = NSEvent.mouseLocation;
    *pointerX = pointer.x - NSMinX(display.frame);
    return fw_top_zone(display.frame, pointer, *inset);
}

static NSWindow *fw_reopen_viewer(void) {
    NSWindow *preferred = nil;
    NSUInteger order = 0;
    for (NSWindow *window in NSApp.windows) {
        FWViewer *viewer = objc_getAssociatedObject(window, &FWViewerKey);
        if (!viewer || !(window.visible || window.miniaturized || NSApp.hidden))
            continue;
        if (!preferred || viewer.focusOrder > order) {
            preferred = window;
            order = viewer.focusOrder;
        }
    }
    return preferred;
}

typedef void (*FWTrayCallback)(bool);
@interface FWTray : NSObject
@property(nonatomic, strong) NSStatusItem *item;
@property(nonatomic) FWTrayCallback callback;
@end
@implementation FWTray
- (void)activate {
    if (NSApp.hidden)
        [NSApp unhide:nil];
    if (@available(macOS 14.0, *))
        [NSApp activate];
    else
        [NSApp activateIgnoringOtherApps:YES];
}
- (void)showMain {
    [self activate];
    self.callback(false);
}
- (void)reopen:(NSAppleEventDescriptor *)event withReplyEvent:(NSAppleEventDescriptor *)reply {
    NSWindow *viewer = fw_reopen_viewer();
    if (!viewer) {
        [self showMain];
        return;
    }
    [self activate];
    if (viewer.miniaturized)
        [viewer deminiaturize:nil];
    [viewer makeKeyAndOrderFront:nil];
}
- (void)select:(NSMenuItem *)sender {
    if (sender.tag == 0 || sender.tag == 3) {
        if (sender.tag == 0)
            [self showMain];
        else
            self.callback(true);
        return;
    }
    if (sender.tag == FWScreenRecording || sender.tag == FWAccessibility)
        fw_manage_permission((uint32_t)sender.tag);
}
@end

void *fw_tray(FWTrayCallback callback) {
    if (![NSThread isMainThread])
        return NULL;
    FWTray *tray = [FWTray new];
    tray.callback = callback;
    tray.item = [NSStatusBar.systemStatusBar statusItemWithLength:NSVariableStatusItemLength];
    NSMenu *menu = [[NSMenu alloc] initWithTitle:@"OpenUUYC"];
    for (NSString *title in
         @[ @"開啟 OpenUUYC", @"允許螢幕與系統音訊錄製…", @"允許鍵盤與滑鼠控制…", @"結束 OpenUUYC" ]) {
        NSMenuItem *entry = [menu addItemWithTitle:title action:@selector(select:) keyEquivalent:@""];
        entry.tag = menu.numberOfItems - 1;
        entry.target = tray;
    }
    tray.item.button.title = @"UU";
    tray.item.menu = menu;
    // Leave winit's NSApplicationDelegate and launch/termination events intact.
    [NSAppleEventManager.sharedAppleEventManager setEventHandler:tray
                                                     andSelector:@selector(reopen:withReplyEvent:)
                                                   forEventClass:kCoreEventClass
                                                      andEventID:kAEReopenApplication];

    NSMenu *applicationMenu = NSApp.mainMenu.itemArray.firstObject.submenu;
    for (NSMenuItem *item in applicationMenu.itemArray) {
        if (item.action == @selector(orderFrontStandardAboutPanel:))
            item.title = @"關於 OpenUUYC";
        else if (item.action == @selector(hide:))
            item.title = @"隱藏 OpenUUYC";
        else if (item.action == @selector(hideOtherApplications:))
            item.title = @"隱藏其他應用程式";
        else if (item.action == @selector(unhideAllApplications:))
            item.title = @"全部顯示";
        else if (item.action == @selector(terminate:))
            item.title = @"結束 OpenUUYC";
        else if (item.submenu && item.submenu == NSApp.servicesMenu)
            item.title = @"服務";
    }
    return (__bridge_retained void *)tray;
}
void fw_tray_active(void *p, bool active) {
    FWTray *tray = (__bridge FWTray *)p;
    NSString *title = active ? @"UU ●" : @"UU";
    if (![tray.item.button.title isEqual:title])
        tray.item.button.title = title;
}
void fw_tray_close(void *p) {
    FWTray *tray = CFBridgingRelease(p);
    [NSAppleEventManager.sharedAppleEventManager removeEventHandlerForEventClass:kCoreEventClass
                                                                      andEventID:kAEReopenApplication];
    [NSStatusBar.systemStatusBar removeStatusItem:tray.item];
}

// Called by the AppKit thread once for each backing scale before hosting.
// The pixels and hotspot are in the same space as the advertised display.
void *fw_arrow(uint32_t scale, uint32_t *width, uint32_t *height, uint32_t *hotspot) {
    @autoreleasepool {
        if (!NSThread.isMainThread || (scale != 1 && scale != 2))
            return NULL;
        NSCursor *cursor = NSCursor.arrowCursor;
        NSImage *image = cursor.image;
        NSInteger w = lround(image.size.width * scale), h = lround(image.size.height * scale);
        if (w <= 0 || h <= 0 || w > 256 || h > 256)
            return NULL;
        NSBitmapImageRep *bitmap =
            [[NSBitmapImageRep alloc] initWithBitmapDataPlanes:NULL
                                                    pixelsWide:w
                                                    pixelsHigh:h
                                                 bitsPerSample:8
                                               samplesPerPixel:4
                                                      hasAlpha:YES
                                                      isPlanar:NO
                                                colorSpaceName:NSDeviceRGBColorSpace
                                                   bytesPerRow:0
                                                  bitsPerPixel:0];
        bitmap.size = image.size;
        NSGraphicsContext *context = [NSGraphicsContext graphicsContextWithBitmapImageRep:bitmap];
        if (!context)
            return NULL;
        [NSGraphicsContext saveGraphicsState];
        NSGraphicsContext.currentContext = context;
        [image drawInRect:(NSRect){NSZeroPoint, image.size}
                 fromRect:NSZeroRect
                operation:NSCompositingOperationCopy
                 fraction:1];
        [NSGraphicsContext restoreGraphicsState];
        *width = (uint32_t)w;
        *height = (uint32_t)h;
        hotspot[0] = (uint32_t)lround(cursor.hotSpot.x * scale);
        hotspot[1] = (uint32_t)lround(cursor.hotSpot.y * scale);
        return (__bridge_retained void *)[bitmap representationUsingType:NSBitmapImageFileTypePNG
                                                              properties:@{}];
    }
}

void fw_layer_srgb(void *ptr) {
    CAMetalLayer *layer = (__bridge CAMetalLayer *)ptr;
    CGColorSpaceRef space = CGColorSpaceCreateWithName(kCGColorSpaceSRGB);
    if (space) {
        layer.colorspace = space;
        CGColorSpaceRelease(space);
    }
}

bool fw_pointer(int32_t *x, int32_t *y) {
    CGEventRef e = CGEventCreate(NULL);
    if (!e)
        return false;
    CGPoint p = CGEventGetLocation(e);
    *x = lround(p.x);
    *y = lround(p.y);
    CFRelease(e);
    return true;
}
static bool sendEvent(CGEventRef event, int expected, bool release) {
    if (!event)
        return false;
    // Match the console that produced this peer's last video frame. Only
    // release owned holds across a transition within this user's session.
    int current = fw_console_state();
    bool allowed = current != 0 && (current == expected || release) && fw_input_allowed();
    if (allowed)
        CGEventPost(kCGHIDEventTap, event);
    CFRelease(event);
    return allowed;
}
bool fw_keyboard(int expected, uint16_t code, bool down, uint64_t flags, const uint16_t *text,
                 size_t length) {
    CGEventRef e = CGEventCreateKeyboardEvent(NULL, code, down);
    if (!e)
        return false;
    CGEventSetFlags(e, flags);
    if (text && length)
        CGEventKeyboardSetUnicodeString(e, length, text);
    return sendEvent(e, expected, !down && !length);
}
bool fw_mouse(int expected, uint32_t kind, int x, int y, uint32_t button, uint64_t flags, int clicks) {
    CGEventRef e = CGEventCreateMouseEvent(NULL, (CGEventType)kind, CGPointMake(x, y), button);
    if (!e)
        return false;
    CGEventSetFlags(e, flags);
    if (clicks)
        CGEventSetIntegerValueField(e, kCGMouseEventClickState, clicks);
    return sendEvent(e, expected,
                     kind == kCGEventLeftMouseUp || kind == kCGEventRightMouseUp ||
                         kind == kCGEventOtherMouseUp);
}
bool fw_wheel(int expected, int x, int y, uint64_t flags) {
    // Precise scrolling already has a distance. Deliver both axes together
    // without asking the receiving app to scale a series of line events.
    CGEventRef event = CGEventCreateScrollWheelEvent(NULL, kCGScrollEventUnitPixel, 2, y, x);
    if (!event)
        return false;
    CGEventSetFlags(event, flags);
    return sendEvent(event, expected, false);
}
bool fw_caps(void) {
    return (CGEventSourceFlagsState(kCGEventSourceStateCombinedSessionState) &
            kCGEventFlagMaskAlphaShift) != 0;
}
uint32_t fw_front(void) {
    @autoreleasepool {
        return NSWorkspace.sharedWorkspace.frontmostApplication.processIdentifier;
    }
}
