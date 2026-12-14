// Run from the repository root on macOS.
// xcrun clang -fmodules -fobjc-arc -fblocks devtools/macos-viewer-window-check.m -o target/window-check && target/window-check
// Use AppKit's window registry and notification center, without displaying a window
// or activating OpenUUYC. The probe controls the order of fullscreen and focus events.
#import "../src/platform/macos/desktop.m"
#include <assert.h>

static void notify(NSWindow *window, NSNotificationName name) {
    [NSNotificationCenter.defaultCenter postNotificationName:name object:window];
}

static void drain(void) {
    __block BOOL done = NO;
    dispatch_async(dispatch_get_main_queue(), ^{ done = YES; });
    NSDate *deadline = [NSDate dateWithTimeIntervalSinceNow:2];
    while (!done && deadline.timeIntervalSinceNow > 0)
        [NSRunLoop.mainRunLoop runUntilDate:[NSDate dateWithTimeIntervalSinceNow:0.005]];
    assert(done);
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
@property(nonatomic) BOOL shown, mini, active, full;
@property(nonatomic) int minimizes, raised, toggles;
@end

@implementation ProbeWindow
- (BOOL)isVisible { return self.shown; }
- (BOOL)isMiniaturized { return self.mini; }
- (BOOL)isKeyWindow { return self.active; }
- (NSWindowStyleMask)styleMask {
    return super.styleMask | (self.full ? NSWindowStyleMaskFullScreen : 0);
}
- (void)miniaturize:(id)sender {
    assert(!self.full);
    self.minimizes++;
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
- (void)toggleFullScreen:(id)sender {
    assert(!self.full && !self.mini && self.active);
    self.toggles++;
    self.full = YES;
}
@end

static ProbeWindow *makeWindow(void) {
    ProbeWindow *w = [[ProbeWindow alloc] initWithContentRect:NSMakeRect(0, 0, 500, 350)
                                                   styleMask:NSWindowStyleMaskTitled | NSWindowStyleMaskResizable |
                                                             NSWindowStyleMaskMiniaturizable
                                                     backing:NSBackingStoreBuffered
                                                       defer:NO];
    w.releasedWhenClosed = NO;
    w.shown = YES;
    return w;
}

static void minimizeFullscreen(ProbeWindow *w) {
    w.full = YES;
    int before = w.minimizes;
    void *view = (__bridge void *)w.contentView;
    assert(fw_defer_viewer_minimize(view, true));
    assert(fw_defer_viewer_minimize(view, false)); // second click during exit
    w.full = NO;
    notify(w, NSWindowDidExitFullScreenNotification);
    assert(w.minimizes == before);
    drain();
    assert(w.mini && w.minimizes == before + 1);
}

int main(void) {
    @autoreleasepool {
        [NSApplication sharedApplication];
        [NSApp setActivationPolicy:NSApplicationActivationPolicyProhibited];
        ProbeTray *tray = [ProbeTray new];
        tray.callback = request;
        ProbeWindow *control = makeWindow(), *a = makeWindow(), *b = makeWindow();
        [tray reopen:nil withReplyEvent:nil];
        assert(mainRequests == 1);
        fw_register_viewer((__bridge void *)a.contentView);
        fw_register_viewer((__bridge void *)b.contentView);
        [a makeKeyAndOrderFront:nil];
        [control makeKeyAndOrderFront:nil];
        [tray reopen:nil withReplyEvent:nil];
        assert(a.raised == 2 && mainRequests == 1);
        [tray showMain];
        assert(mainRequests == 2);

        [b makeKeyAndOrderFront:nil];
        assert(!fw_defer_viewer_minimize((__bridge void *)b.contentView, false));
        [b miniaturize:nil];
        [tray reopen:nil withReplyEvent:nil];
        drain();
        assert(b.active && !b.mini && !b.full && mainRequests == 2);

        minimizeFullscreen(b);
        [control makeKeyAndOrderFront:nil];
        [tray reopen:nil withReplyEvent:nil];
        drain();
        assert(b.active && b.full && b.toggles == 1 && mainRequests == 2);
        minimizeFullscreen(b);
        [b deminiaturize:nil];
        drain();
        assert(!b.full);
        [b makeKeyAndOrderFront:nil];
        drain();
        assert(b.full && b.toggles == 2);
        b.full = NO;
        notify(b, NSWindowDidExitFullScreenNotification);
        drain();
        assert(!b.mini);

        // Closing during either asynchronous step must discard pending work.
        assert(fw_defer_viewer_minimize((__bridge void *)b.contentView, true));
        notify(b, NSWindowDidExitFullScreenNotification);
        notify(b, NSWindowWillCloseNotification);
        drain();
        assert(!b.mini && fw_reopen_viewer() == a);
        minimizeFullscreen(a);
        [a deminiaturize:nil];
        [a makeKeyAndOrderFront:nil];
        notify(a, NSWindowWillCloseNotification);
        drain();
        assert(!a.full && fw_reopen_viewer() == nil);
        [tray reopen:nil withReplyEvent:nil];
        assert(mainRequests == 3);
    }
    return 0;
}
