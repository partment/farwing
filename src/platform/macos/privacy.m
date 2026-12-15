#import <AppKit/AppKit.h>
#import <CoreAudio/CoreAudio.h>
#import <CoreAudio/AudioHardwareTapping.h>
#import <CoreAudio/CATapDescription.h>
#include <dlfcn.h>
#include <stdatomic.h>
#include <stdbool.h>

// All panel state lives on the AppKit thread. Timed-out callers must not
// leave a delayed blackout queued after the connection has gone away.
static bool onMain(bool (^action)(void)) {
    if (NSThread.isMainThread)
        return action();
    dispatch_semaphore_t done = dispatch_semaphore_create(0);
    __block atomic_bool claimed = false;
    __block bool result = false;
    dispatch_async(dispatch_get_main_queue(), ^{
        if (!atomic_exchange(&claimed, true))
            result = action();
        dispatch_semaphore_signal(done);
    });
    if (dispatch_semaphore_wait(done, dispatch_time(DISPATCH_TIME_NOW, 2 * NSEC_PER_SEC))) {
        if (!atomic_exchange(&claimed, true))
            return false;
        dispatch_semaphore_wait(done, DISPATCH_TIME_FOREVER);
    }
    return result;
}

static NSMutableDictionary<NSNumber *, NSPanel *> *panels;
static NSUInteger holders, unfiltered;
static id displayObserver;

// The same NSWindow number stays in the ScreenCaptureKit exclusion list
// while orderOut/orderFrontRegardless toggle local visibility. Never take
// keyboard focus or consume a click intended for the underlying desktop.
static bool updatePanels(void) {
    if (!NSApp)
        return false;
    if (!panels) {
        panels = [NSMutableDictionary new];
        displayObserver = [NSNotificationCenter.defaultCenter
            addObserverForName:NSApplicationDidChangeScreenParametersNotification
                        object:nil
                         queue:NSOperationQueue.mainQueue
                    usingBlock:^(NSNotification *note) {
                        (void)note;
                        updatePanels();
                    }];
    }
    NSMutableSet *offline = [NSMutableSet setWithArray:panels.allKeys];
    BOOL ready = NSScreen.screens.count > 0;
    for (NSScreen *screen in NSScreen.screens) {
        NSNumber *display = screen.deviceDescription[@"NSScreenNumber"];
        if (!display) {
            ready = NO;
            continue;
        }
        [offline removeObject:display];
        NSPanel *panel = panels[display];
        if (!panel) {
            panel = [[NSPanel alloc]
                initWithContentRect:screen.frame
                          styleMask:NSWindowStyleMaskBorderless | NSWindowStyleMaskNonactivatingPanel
                            backing:NSBackingStoreBuffered
                              defer:NO];
            if (!panel || panel.windowNumber <= 0) {
                ready = NO;
                continue;
            }
            panel.releasedWhenClosed = NO;
            panel.ignoresMouseEvents = YES;
            panel.hidesOnDeactivate = NO;
            panel.canHide = NO;
            panel.hasShadow = NO;
            panel.animationBehavior = NSWindowAnimationBehaviorNone;
            panel.level = NSScreenSaverWindowLevel;
            panel.collectionBehavior = NSWindowCollectionBehaviorCanJoinAllSpaces |
                                       NSWindowCollectionBehaviorFullScreenAuxiliary |
                                       NSWindowCollectionBehaviorStationary |
                                       NSWindowCollectionBehaviorIgnoresCycle;
            panel.backgroundColor = NSColor.blackColor;
            panels[display] = panel;
        }
        [panel setFrame:screen.frame display:NO];
        if (holders) {
            [panel orderFrontRegardless];
            ready = ready && panel.visible && NSContainsRect(panel.frame, screen.frame);
        } else {
            [panel orderOut:nil];
        }
    }
    for (NSNumber *display in offline)
        [panels[display] orderOut:nil];
    return ready;
}

uint32_t fw_privacy_window(uint32_t display) {
    __block uint32_t window = 0;
    onMain(^bool {
        if (!updatePanels())
            return false;
        window = (uint32_t)panels[@(display)].windowNumber;
        return window != 0;
    });
    return window;
}
bool fw_privacy_unfiltered_begin(void) {
    return onMain(^bool {
        if (holders)
            return false;
        ++unfiltered;
        return true;
    });
}
void fw_privacy_unfiltered_end(void) {
    dispatch_async(dispatch_get_main_queue(), ^{
        if (unfiltered)
            --unfiltered;
    });
}

bool fw_privacy_begin(void) {
    return onMain(^bool {
        if (unfiltered)
            return false;
        ++holders;
        if (updatePanels())
            return true;
        --holders;
        updatePanels();
        return false;
    });
}
void fw_privacy_end(void) {
    dispatch_async(dispatch_get_main_queue(), ^{
        if (holders && --holders == 0)
            updatePanels();
    });
}

// Resolve the login service at runtime. Do not synthesize keystrokes, sleep
// the display, or change the user's lock/password policy.
typedef int (*LockScreen)(void);
static LockScreen lockFunction(void) {
    static LockScreen function;
    static dispatch_once_t once;
    dispatch_once(&once, ^{
        void *library =
            dlopen("/System/Library/PrivateFrameworks/login.framework/login", RTLD_LAZY | RTLD_LOCAL);
        if (library)
            function = (LockScreen)dlsym(library, "SACLockScreenImmediate");
    });
    return function;
}
bool fw_lock_available(void) { return lockFunction() != NULL; }
bool fw_lock_screen(void) {
    @autoreleasepool {
        LockScreen lock = lockFunction();
        return lock && lock() == 0;
    }
}

static const AudioObjectPropertyAddress defaultOutput = {kAudioHardwarePropertyDefaultOutputDevice,
                                                         kAudioObjectPropertyScopeGlobal,
                                                         kAudioObjectPropertyElementMain};
static const AudioObjectPropertyAddress mute = {kAudioDevicePropertyMute, kAudioDevicePropertyScopeOutput,
                                                kAudioObjectPropertyElementMain};
static OSStatus speakerMuted(AudioDeviceID device, bool *muted) {
    UInt32 value = 0, size = sizeof(value);
    OSStatus status = AudioObjectGetPropertyData(device, &mute, 0, NULL, &size, &value);
    if (!status)
        *muted = value != 0;
    return status;
}

// A fixed-level HDMI/DisplayPort sink has no writable master mute. Return
// its output stream count so the caller can silence only that device.
static OSStatus speakerControl(AudioDeviceID device, bool *muted, UInt32 *tapStreams) {
    *muted = false;
    *tapStreams = 0;
    if (AudioObjectHasProperty(device, &mute)) {
        Boolean writable = false;
        OSStatus status = AudioObjectIsPropertySettable(device, &mute, &writable);
        if (status != noErr && status != kAudioHardwareUnknownPropertyError)
            return status;
        if (writable) {
            status = speakerMuted(device, muted);
            if (status != kAudioHardwareUnknownPropertyError)
                return status;
        }
    }
    AudioObjectPropertyAddress address = {kAudioDevicePropertyStreams, kAudioDevicePropertyScopeOutput,
                                          kAudioObjectPropertyElementMain};
    UInt32 size = 0;
    OSStatus status = AudioObjectGetPropertyDataSize(device, &address, 0, NULL, &size);
    if (status)
        return status;
    if (!size || size % sizeof(AudioStreamID))
        return kAudioHardwareBadPropertySizeError;
    *tapStreams = size / sizeof(AudioStreamID);
    return noErr;
}

int32_t fw_speaker_default(char *uid, size_t capacity, bool *muted, UInt32 *tapStreams) {
    @autoreleasepool {
        AudioDeviceID device = kAudioObjectUnknown;
        UInt32 size = sizeof(device);
        OSStatus status =
            AudioObjectGetPropertyData(kAudioObjectSystemObject, &defaultOutput, 0, NULL, &size, &device);
        if (status || device == kAudioObjectUnknown)
            return status;
        status = speakerControl(device, muted, tapStreams);
        if (status)
            return status;
        AudioObjectPropertyAddress address = {kAudioDevicePropertyDeviceUID,
                                              kAudioObjectPropertyScopeGlobal,
                                              kAudioObjectPropertyElementMain};
        CFStringRef name = NULL;
        size = sizeof(name);
        status = AudioObjectGetPropertyData(device, &address, 0, NULL, &size, &name);
        if (status)
            return status;
        if (!name)
            return kAudioHardwareBadDeviceError;
        bool valid = CFStringGetCString(name, uid, capacity, kCFStringEncodingUTF8);
        CFRelease(name);
        return valid ? noErr : kAudioHardwareBadPropertySizeError;
    }
}

// CATapMuted suppresses playback without a reader. CATapMutedWhenTapped
// would require an active IOProc. ScreenCaptureKit still owns remote audio.
int32_t fw_speaker_tap(const char *uid, UInt32 stream, AudioObjectID *tap) {
    if (@available(macOS 14.2, *)) {
        @autoreleasepool {
            NSString *device = [NSString stringWithUTF8String:uid];
            if (!device.length)
                return kAudioHardwareBadDeviceError;
            CATapDescription *desc = [[CATapDescription alloc] initExcludingProcesses:@[]
                                                                          andDeviceUID:device
                                                                            withStream:stream];
            if (!desc)
                return kAudioHardwareUnsupportedOperationError;
            desc.name = @"OpenUUYC 遠端電腦靜音";
            desc.privateTap = YES;
            desc.muteBehavior = CATapMuted;
            return AudioHardwareCreateProcessTap(desc, tap);
        }
    }
    return kAudioHardwareUnsupportedOperationError;
}

bool fw_speaker_tap_active(AudioObjectID tap) {
    if (@available(macOS 14.2, *)) {
        AudioObjectPropertyAddress address = {kAudioTapPropertyFormat, kAudioObjectPropertyScopeGlobal,
                                              kAudioObjectPropertyElementMain};
        return AudioObjectHasProperty(tap, &address);
    }
    return false;
}

int32_t fw_speaker_untap(AudioObjectID tap) {
    if (@available(macOS 14.2, *)) {
        OSStatus status = AudioHardwareDestroyProcessTap(tap);
        return status == kAudioHardwareBadObjectError ? noErr : status;
    }
    return kAudioHardwareUnsupportedOperationError;
}

int32_t fw_speaker_mute(const char *uid, bool muted) {
    @autoreleasepool {
        AudioObjectPropertyAddress address = {kAudioHardwarePropertyTranslateUIDToDevice,
                                              kAudioObjectPropertyScopeGlobal,
                                              kAudioObjectPropertyElementMain};
        CFStringRef name = CFStringCreateWithCString(NULL, uid, kCFStringEncodingUTF8);
        if (!name)
            return kAudioHardwareBadDeviceError;
        AudioDeviceID device = kAudioObjectUnknown;
        UInt32 size = sizeof(device);
        OSStatus status = AudioObjectGetPropertyData(kAudioObjectSystemObject, &address, sizeof(name),
                                                     &name, &size, &device);
        CFRelease(name);
        if (status)
            return status;
        if (device == kAudioObjectUnknown)
            return kAudioHardwareBadDeviceError;
        bool current = false;
        status = speakerMuted(device, &current);
        if (status || current == muted)
            return status;
        UInt32 value = muted;
        status = AudioObjectSetPropertyData(device, &mute, 0, NULL, sizeof(value), &value);
        if (status)
            return status;
        // Core Audio applies property changes asynchronously.
        for (int i = 0; i < 20; i++) {
            status = speakerMuted(device, &current);
            if (status || current == muted)
                return status;
            [NSThread sleepForTimeInterval:0.01];
        }
        return kAudioHardwareUnspecifiedError;
    }
}

uint64_t fw_speaker_generation(void) {
    static atomic_uint_fast64_t changes;
    static dispatch_once_t once;
    dispatch_once(&once, ^{
        AudioObjectAddPropertyListenerBlock(kAudioObjectSystemObject, &defaultOutput,
                                            dispatch_get_global_queue(QOS_CLASS_UTILITY, 0),
                                            ^(UInt32 count, const AudioObjectPropertyAddress *addresses) {
                                                (void)count;
                                                (void)addresses;
                                                atomic_fetch_add(&changes, 1);
                                            });
    });
    return atomic_load(&changes);
}
