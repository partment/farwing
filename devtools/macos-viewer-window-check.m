// Run from the repository root on macOS.
// xcrun clang -fmodules -fobjc-arc -fblocks devtools/macos-viewer-window-check.m -o target/window-check && target/window-check
// Use AppKit's window registry and notification center, without displaying a window
// or activating OpenUUYC. The probe controls the order of fullscreen and focus events.
#import "../src/platform/macos/desktop.m"
#include <assert.h>

static void notify(NSWindow *window, NSNotificationName name) {
    [NSNotificationCenter.defaultCenter postNotificationName:name object:window];
}


static int mainRequests;
static void request(bool quit) {
    assert(!quit);
    ++mainRequests;
}

@interface ProbeTray : FWTray
@end
@implementation ProbeTray
- (void)activate {}
@end

@interface ProbeWindow : NSWindow
@property(nonatomic) BOOL shown, mini, active;
@property(nonatomic) int raised;
@end

@implementation ProbeWindow
- (BOOL)isVisible { return self.shown; }
- (BOOL)isMiniaturized { return self.mini; }
- (BOOL)isKeyWindow { return self.active; }
- (BOOL)canBecomeKeyWindow { return YES; }
- (BOOL)canBecomeMainWindow { return YES; }
- (void)miniaturize:(id)sender {
    assert(self.styleMask & NSWindowStyleMaskMiniaturizable);
    notify(self, NSWindowWillMiniaturizeNotification);
    self.mini = YES;
    self.active = self.shown = NO;
}
- (void)deminiaturize:(id)sender {
    assert(self.mini);
    self.mini = NO;
    self.shown = YES;
    notify(self, NSWindowDidDeminiaturizeNotification);
}
- (void)makeKeyAndOrderFront:(id)sender {
    self.raised++;
    self.active = self.shown = YES;
    notify(self, NSWindowDidBecomeKeyNotification);
}
- (void)toggleFullScreen:(id)sender { assert(!"Unexpected native fullscreen Space"); }
@end

static ProbeWindow *makeWindow(void) {
    ProbeWindow *w = [[ProbeWindow alloc] initWithContentRect:NSMakeRect(0, 0, 500, 350)
                                                   styleMask:NSWindowStyleMaskTitled | NSWindowStyleMaskResizable |
                                                             NSWindowStyleMaskMiniaturizable | NSWindowStyleMaskClosable |
                                                             NSWindowStyleMaskFullSizeContentView
                                                     backing:NSBackingStoreBuffered
                                                       defer:NO];
    w.releasedWhenClosed = NO;
    w.titleVisibility = NSWindowTitleHidden;
    w.titlebarAppearsTransparent = YES;
    for (NSWindowButton i = NSWindowCloseButton; i <= NSWindowZoomButton; i++)
        [w standardWindowButton:i].hidden = YES;
    w.shown = YES;
    return w;
}


static void waitFor(BOOL (^condition)(void)) {
    NSDate *deadline = [NSDate dateWithTimeIntervalSinceNow:2];
    while (!condition() && deadline.timeIntervalSinceNow > 0)
        [NSRunLoop.mainRunLoop runUntilDate:[NSDate dateWithTimeIntervalSinceNow:0.005]];
    assert(condition());
}

static void checkFullscreenEdges(NSWindow *window) {
    assert(!window.hasShadow && window.opaque);
    assert([window.backgroundColor isEqual:NSColor.blackColor]);
    NSRect content = [window.contentView convertRect:window.contentView.bounds toView:nil];
    NSRect pixels = [window convertRectToBacking:content];
    NSRect expected = [window convertRectToBacking:(NSRect){NSZeroPoint, window.screen.frame.size}];
    assert(NSEqualRects(pixels, expected));
}
static void checkTransitions(ProbeWindow *window) {
    void *view = (__bridge void *)window.contentView;
    FWViewer *viewer = objc_getAssociatedObject(window, &FWViewerKey);
    NSRect original = window.frame, screen = window.screen.frame;
    BOOL shadow = window.hasShadow;
    NSColor *background = window.backgroundColor;
    BOOL reduced = NSWorkspace.sharedWorkspace.accessibilityDisplayShouldReduceMotion;
    fw_toggle_viewer_fullscreen(view);
    assert(fw_viewer_fullscreen(view));
    if (!reduced) {
        waitFor(^BOOL{ return !NSEqualRects(window.frame, original); });
        assert(viewer.transitioning && !NSEqualRects(window.frame, screen));
    }
    waitFor(^BOOL{ return !viewer.transitioning; });
    assert(NSEqualRects(window.frame, screen));
    checkFullscreenEdges(window);
    fw_toggle_viewer_fullscreen(view);
    if (!reduced) {
        waitFor(^BOOL{ return !NSEqualRects(window.frame, screen); });
        assert(viewer.transitioning && fw_viewer_fullscreen(view));
        assert(!(window.styleMask & NSWindowStyleMaskTitled));
        // Reverse before the original exit completes.
        fw_toggle_viewer_fullscreen(view);
        waitFor(^BOOL{ return !viewer.transitioning; });
        assert(fw_viewer_fullscreen(view) && NSEqualRects(window.frame, screen));
        checkFullscreenEdges(window);
        fw_toggle_viewer_fullscreen(view);
    }
    waitFor(^BOOL{ return !viewer.transitioning; });
    assert(!fw_viewer_fullscreen(view) && NSEqualRects(window.frame, original));
    assert(window.hasShadow == shadow && [window.backgroundColor isEqual:background]);

    fw_toggle_viewer_fullscreen(view);
    [window miniaturize:nil];
    assert(!viewer.transitioning && NSEqualRects(window.frame, screen));
    checkFullscreenEdges(window);
    [window deminiaturize:nil];
    fw_toggle_viewer_fullscreen(view);
    fw_set_viewer_fullscreen(view, false);
    assert(!viewer.transitioning && NSEqualRects(window.frame, original));
    assert(window.hasShadow == shadow && [window.backgroundColor isEqual:background]);
    assert((__bridge void *)window.contentView == view);
}
// Exercise the notification lifecycle without changing the desktop's menu or Dock.
@interface ProbeApp : NSApplication
@property(nonatomic) BOOL probeActive;
@property(nonatomic) NSApplicationPresentationOptions probeOptions;
@end
@implementation ProbeApp
- (BOOL)isActive { return self.probeActive; }
- (NSApplicationPresentationOptions)presentationOptions { return self.probeOptions; }
- (NSApplicationPresentationOptions)currentSystemPresentationOptions { return self.probeOptions; }
- (void)setPresentationOptions:(NSApplicationPresentationOptions)options { self.probeOptions = options; }
@end
int main(void) {
    @autoreleasepool {
        ProbeApp *app = [ProbeApp sharedApplication];
        [NSApp setActivationPolicy:NSApplicationActivationPolicyProhibited];
        ProbeTray *tray = [ProbeTray new];
        tray.callback = request;
        ProbeWindow *control = makeWindow(), *a = makeWindow(), *b = makeWindow();
        [tray reopen:nil withReplyEvent:nil];
        assert(mainRequests == 1);
        fw_register_viewer((__bridge void *)a.contentView);
        fw_register_viewer((__bridge void *)b.contentView);
        NSApp.mainMenu = [NSMenu new];
        void *view = (__bridge void *)a.contentView;
        NSRect original = a.frame;
        NSWindowStyleMask style = a.styleMask;
        assert(!fw_viewer_fullscreen(view));
        assert(a.collectionBehavior & NSWindowCollectionBehaviorFullScreenNone);
        // The top edge belongs only to the viewer's own display.
        NSRect screen = NSMakeRect(-1440, -900, 1440, 900);
        assert(fw_top_zone(screen, NSMakePoint(-600, 0), 30) == 2);
        assert(fw_top_zone(screen, NSMakePoint(-600, -2), 30) == 2);
        assert(fw_top_zone(screen, NSMakePoint(-600, -6), 0) == 1);
        assert(fw_top_zone(screen, NSMakePoint(-600, -35), 30) == 1);
        assert(fw_top_zone(screen, NSMakePoint(-600, -35), 0) == 0);
        assert(fw_top_zone(screen, NSMakePoint(-600, -80), 30) == 0);
        assert(fw_top_zone(screen, NSMakePoint(0, 0), 30) == -1);
        assert(fw_top_zone(screen, NSMakePoint(-600, 1), 30) == -1);
        double inset, pointerX;
        assert(fw_viewer_top(view, &inset, &pointerX) == -1);
        assert(pointerX == 0);
        NSApplicationPresentationOptions previous =
            NSApplicationPresentationAutoHideDock | NSApplicationPresentationAutoHideMenuBar;
        app.probeOptions = previous;
        checkTransitions(a);
        assert(app.probeOptions == previous);
        app.probeActive = YES;
        a.active = YES;
        fw_set_viewer_fullscreen(view, true);
        fw_set_viewer_fullscreen(view, true);
        assert(fw_viewer_fullscreen(view));
        assert((__bridge void *)a.contentView == view);
        assert(!(a.styleMask & (NSWindowStyleMaskTitled | NSWindowStyleMaskFullScreen)));
        assert(![a standardWindowButton:NSWindowCloseButton] && !a.movable);
        assert(NSEqualRects(a.frame, a.screen.frame));
        [a setFrame:original display:NO];
        notify(a, NSWindowDidChangeScreenNotification);
        assert(NSEqualRects(a.frame, a.screen.frame));
        checkFullscreenEdges(a);
        NSApplicationPresentationOptions expected =
            NSApplicationPresentationHideDock | NSApplicationPresentationHideMenuBar;
        assert(app.probeOptions == expected);
        fw_viewer_top(view, &inset, &pointerX);
        assert(inset == a.screen.safeAreaInsets.top);
        notify(a, NSWindowDidResignKeyNotification);
        assert(app.probeOptions == previous);
        notify(a, NSWindowDidBecomeKeyNotification);
        assert(app.probeOptions == expected);
        [NSNotificationCenter.defaultCenter postNotificationName:NSApplicationWillResignActiveNotification object:app];
        assert(app.probeOptions == previous);
        [NSNotificationCenter.defaultCenter postNotificationName:NSApplicationDidBecomeActiveNotification object:app];
        assert(app.probeOptions == expected);
        fw_set_viewer_fullscreen(view, false);
        assert(app.probeOptions == previous);
        assert(!fw_viewer_fullscreen(view));
        assert(NSEqualRects(a.frame, original) && a.styleMask == style && a.movable);
        assert([a standardWindowButton:NSWindowCloseButton].hidden);
        assert(a.titlebarAppearsTransparent && a.titleVisibility == NSWindowTitleHidden);
        [a makeKeyAndOrderFront:nil];
        [control makeKeyAndOrderFront:nil];
        [tray reopen:nil withReplyEvent:nil];
        assert(a.raised == 2 && mainRequests == 1);
        [tray showMain];
        assert(mainRequests == 2);

        [b makeKeyAndOrderFront:nil];
        void *other = (__bridge void *)b.contentView;
        [b miniaturize:nil];
        [tray reopen:nil withReplyEvent:nil];
        assert(b.active && !b.mini && !fw_viewer_fullscreen(other) && mainRequests == 2);
        fw_set_viewer_fullscreen(other, true);
        assert(app.probeOptions == expected);
        [b miniaturize:nil];
        assert(app.probeOptions == previous && fw_viewer_fullscreen(other));
        [control makeKeyAndOrderFront:nil];
        [tray reopen:nil withReplyEvent:nil];
        assert(b.active && !b.mini && fw_viewer_fullscreen(other) && mainRequests == 2);
        assert(app.probeOptions == expected && NSEqualRects(b.frame, b.screen.frame));
        [b miniaturize:nil];
        [b deminiaturize:nil];
        assert(app.probeOptions == previous);
        [b makeKeyAndOrderFront:nil];
        assert(app.probeOptions == expected);
        notify(b, NSWindowWillCloseNotification);
        assert(app.probeOptions == previous && fw_reopen_viewer() == a);
        notify(a, NSWindowWillCloseNotification);
        assert(fw_reopen_viewer() == nil);
        [tray reopen:nil withReplyEvent:nil];
        assert(mainRequests == 3);
    }
    return 0;
}
