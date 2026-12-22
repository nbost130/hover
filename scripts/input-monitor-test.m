// Compile the native listener in isolation. Test ports cannot receive system
// input. This executable never requests a grant or dispatches an event.
#import <ApplicationServices/ApplicationServices.h>
#include <assert.h>
#import <objc/runtime.h>
#include <unistd.h>

static bool accessibilityGranted, inputGranted, tapEnabled, failCreate, failRestore;
static int created, pauses;
static CGEventTapCallBack observer;

static void unusedMessage(CFMachPortRef port, void *message, CFIndex size, void *info) {
    (void)port; (void)message; (void)size; (void)info;
    assert(false);
}

static CFMachPortRef localPort(CGEventTapLocation location, CGEventTapPlacement place,
                               CGEventTapOptions options, CGEventMask mask,
                               CGEventTapCallBack callback, void *info) {
    assert(location == kCGSessionEventTap && place == kCGHeadInsertEventTap);
    assert(options == kCGEventTapOptionListenOnly && (mask & CGEventMaskBit(kCGEventKeyDown)));
    assert(!info);
    created++;
    observer = callback;
    if (failCreate) return NULL;
    return CFMachPortCreate(NULL, unusedMessage, NULL, NULL);
}

static AXError fixtureAttribute(AXUIElementRef el, CFStringRef key, CFTypeRef *value) {
    NSDictionary *attrs = (__bridge NSDictionary *)el;
    id result = attrs[(__bridge NSString *)key];
    if (!result) return kAXErrorNoValue;
    *value = CFBridgingRetain(result);
    return kAXErrorSuccess;
}
static NSDictionary *fixtureApplication;
static NSArray *fixtureWindowList;
static pid_t fixtureFrontPid;
static AXError fixtureAttributes(AXUIElementRef el, CFArrayRef names, AXCopyMultipleAttributeOptions options,
                                 CFArrayRef *values) {
    (void)options;
    NSDictionary *attrs = (__bridge NSDictionary *)el;
    NSMutableArray *result = [NSMutableArray array];
    for (NSString *name in (__bridge NSArray *)names) [result addObject:attrs[name] ?: NSNull.null];
    *values = CFBridgingRetain(result);
    return kAXErrorSuccess;
}
static AXUIElementRef fixtureApp(pid_t pid) {
    (void)pid;
    return (AXUIElementRef)CFBridgingRetain(fixtureApplication ?: @{});
}
static AXError fixtureTimeout(AXUIElementRef el, float seconds) {
    (void)el; (void)seconds;
    return kAXErrorSuccess;
}
static CFArrayRef fixtureWindows(CGWindowListOption option, CGWindowID window) {
    (void)option; (void)window;
    return CFBridgingRetain(fixtureWindowList ?: @[]);
}
#define AXUIElementCopyAttributeValue fixtureAttribute
#define AXUIElementCopyMultipleAttributeValues fixtureAttributes
#define AXUIElementCreateApplication fixtureApp
#define AXUIElementSetMessagingTimeout fixtureTimeout
#define AXUIElementGetTypeID CFDictionaryGetTypeID
#define CGWindowListCopyWindowInfo fixtureWindows
#define AXIsProcessTrusted() accessibilityGranted
#define CGPreflightListenEventAccess() inputGranted
#define CGPreflightScreenCaptureAccess() false
#define CGEventTapCreate localPort
#define CGEventTapEnable(port, enabled) (tapEnabled = (enabled) && !failRestore)
#define CGEventTapIsEnabled(port) (tapEnabled && CFMachPortIsValid(port))
#include "../src-rust/native/desktop.m"

static void pauseTask(bool escape) {
    assert(!escape && !rd_listening() && !rd_drive_ready());
    pauses++;
}

static void attachAndLose(bool disable, bool fail) {
    int before = pauses;
    tapEnabled = failRestore = false;
    CFRunLoopPerformBlock(CFRunLoopGetCurrent(), kCFRunLoopDefaultMode, ^{
        assert(rd_listening() && observer);
        assert(rd_drive_ready() == accessibilityGranted);
        assert((rd_permissions() & 4) != 0);
        if (disable) {
            failRestore = fail;
            tapEnabled = false;
            CGEventRef notice = CGEventCreate(NULL);
            assert(notice);
            observer((CGEventTapProxy)eventTap, kCGEventTapDisabledByTimeout, notice, NULL);
            CFRelease(notice);
            assert(rd_listening() == !fail && pauses == before + 1);
        }
        // Simulate an invalidation with no final timeout notification.
        CFMachPortInvalidate(eventTap);
    });
    rd_listen(pauseTask);
    assert(!rd_listening() && !rd_drive_ready() && eventTap == NULL);
    assert(pauses == before + 1 + (disable && !fail));
}

static void checkWindows(void) {
    assert(rd_window_private(1, 0, 0, 400, 300));
    assert(browserWindowIsPrivate(NULL));
    NSMutableArray *controls = [NSMutableArray array];
    CGPoint pos = CGPointMake(50, 100);
    CGSize size = CGSizeMake(400, 300);
    NSDictionary *window = @{
        @"AXRole": @"AXWindow", @"AXSubrole": @"AXStandardWindow", @"AXChildren": controls,
        @"AXPosition": CFBridgingRelease(AXValueCreate(kAXValueCGPointType, &pos)),
        @"AXSize": CFBridgingRelease(AXValueCreate(kAXValueCGSizeType, &size))
    };
    AXUIElementRef win = (__bridge AXUIElementRef)window;
    assert(browserWindowIsPrivate(win));
    for (int i = 0; i < 150; i++) [controls addObject:@{@"AXRole": @"AXButton"}];
    assert(!browserWindowIsPrivate(win));
    [controls addObject:@{@"AXRole": @"AXButton", @"AXDescription": @"Incognito"}];
    assert(browserWindowIsPrivate(win));
    [controls removeLastObject];
    while (controls.count < 512) [controls addObject:@{@"AXRole": @"AXButton"}];
    assert(browserWindowIsPrivate(win));
    NSMutableArray *windows = [NSMutableArray arrayWithObject:window];
    NSDictionary *app = @{@"AXWindows": windows};
    AXUIElementRef owner = (__bridge AXUIElementRef)app;
    NSDictionary *front = @{@"bounds": box((CGRect){pos, size})};
    assert(standardWindowForBounds(owner, front) == window);
    NSDictionary *other = @{@"bounds": box(CGRectMake(600, 100, 400, 300))};
    assert(!standardWindowForBounds(owner, other));
    [windows addObject:window];
    assert(!standardWindowForBounds(owner, front));
}

// Stands in for the frontmost application.
@interface RDFixtureFront : NSObject
@end
@implementation RDFixtureFront
- (pid_t)processIdentifier {
    return fixtureFrontPid;
}
@end

static NSDictionary *element(NSString *role, CGRect r, NSDictionary *more) {
    NSMutableDictionary *result = [@{
        @"AXRole": role,
        @"AXPosition": CFBridgingRelease(AXValueCreate(kAXValueCGPointType, &r.origin)),
        @"AXSize": CFBridgingRelease(AXValueCreate(kAXValueCGSizeType, &r.size))
    } mutableCopy];
    [result addEntriesFromDictionary:more ?: @{}];
    return result;
}

static NSDictionary *listed(unsigned int wid, CGRect r) {
    return @{
        (id)kCGWindowNumber: @(wid), (id)kCGWindowOwnerPID: @(fixtureFrontPid), (id)kCGWindowLayer: @0,
        (id)kCGWindowAlpha: @1, (id)kCGWindowOwnerName: @"Fixture",
        (id)kCGWindowBounds: CFBridgingRelease(CGRectCreateDictionaryRepresentation(r))
    };
}

static void useFrontFixture(void) {
    Method front = class_getInstanceMethod(object_getClass(NSWorkspace.sharedWorkspace),
                                           @selector(frontmostApplication));
    method_setImplementation(front, imp_implementationWithBlock(^id(id workspace) {
        (void)workspace;
        return [RDFixtureFront new];
    }));
    fixtureFrontPid = getpid() + 4;
}

static void checkTypingFocus(void) {
    useFrontFixture();
    atomic_store(&listening, true);
    CGRect place = CGRectMake(0, 0, 800, 600), box = CGRectMake(10, 10, 200, 30);
    NSDictionary *window = element(@"AXWindow", place, @{@"AXTitle": @"One"});
    NSDictionary *field = element(@"AXTextField", box, @{@"AXWindow": window});
    fixtureWindowList = @[listed(7, place)];
    fixtureApplication = @{@"AXFocusedUIElement": field, @"AXFocusedWindow": window};
    assert(rd_text_focus(fixtureFrontPid, 7, 20, 20));
    assert(!rd_text_focus(fixtureFrontPid, 7, 20, 200));

    // No window named by the field.
    fixtureApplication = @{@"AXFocusedUIElement": element(@"AXTextField", box, nil), @"AXFocusedWindow": window};
    assert(!rd_text_focus(fixtureFrontPid, 7, 20, 20));
    // No geometry, with the point where an empty rectangle would be.
    fixtureApplication = @{
        @"AXFocusedUIElement": @{@"AXRole": @"AXTextField", @"AXWindow": window}, @"AXFocusedWindow": window};
    assert(!rd_text_focus(fixtureFrontPid, 7, 0, 0));

    // A second window in the same place: the field must be in the focused one.
    fixtureWindowList = @[listed(7, place), listed(8, place)];
    fixtureApplication = @{@"AXFocusedUIElement": field, @"AXFocusedWindow": window};
    assert(rd_text_focus(fixtureFrontPid, 7, 20, 20));
    assert(!rd_text_focus(fixtureFrontPid, 8, 20, 20));
    fixtureApplication = @{@"AXFocusedUIElement": field,
                           @"AXFocusedWindow": element(@"AXWindow", place, @{@"AXTitle": @"Two"})};
    assert(!rd_text_focus(fixtureFrontPid, 7, 20, 20));
    atomic_store(&listening, false);
}

static NSString *pageAddress(void) {
    char *raw = rd_page_address(fixtureFrontPid, 7);
    NSArray *result = [NSJSONSerialization JSONObjectWithData:[NSData dataWithBytes:raw length:strlen(raw)]
                                                      options:0 error:nil];
    rd_free(raw);
    return result.firstObject;
}

// Only the focused window is read, so the lookup cannot run on through every window.
static void checkPageAddress(void) {
    CGRect place = CGRectMake(0, 0, 800, 600);
    fixtureWindowList = @[listed(7, place)];
    NSDictionary *approved = element(@"AXWindow", place, @{@"AXDocument": @"https://example.test/a"});
    fixtureApplication = @{@"AXFocusedWindow": approved, @"AXWindows": @[approved]};
    assert([pageAddress() isEqual:@"https://example.test/a"]);
    NSDictionary *other = element(@"AXWindow", CGRectMake(900, 0, 400, 300), nil);
    fixtureApplication = @{@"AXFocusedWindow": other, @"AXWindows": @[approved]};
    assert([pageAddress() isEqual:@""]);
}

int main(void) {
    @autoreleasepool {
        checkWindows();
        alarm(8);
        pid_t target = getpid() + 1, other = getpid() + 2;
        assert(floatingPanelNeedsProof(NSFloatingWindowLevel, other, target));
        assert(!floatingPanelNeedsProof(NSNormalWindowLevel, other, target));
        assert(!floatingPanelNeedsProof(NSFloatingWindowLevel, target, target));
        assert(!floatingPanelNeedsProof(NSFloatingWindowLevel, getpid(), target));
        assert(!floatingPanelNeedsProof(NSFloatingWindowLevel, 0, target));
        CGRect display = CGRectMake(0, 0, 3840, 1080);
        NSString *dock = @"com.apple.dock", *path = @"/System/Library/CoreServices/Dock.app";
        assert(requiresSystemHitTest(20, display, display, dock, path));
        assert(!requiresSystemHitTest(20, CGRectInset(display, 1, 0), display, dock, path));
        assert(!requiresSystemHitTest(20, display, display, dock, @"/tmp/Dock.app"));
        assert(!requiresSystemHitTest(20, display, display, @"other", path));
        assert(!requiresSystemHitTest(21, display, display, dock, path));
        assert(!requiresSystemHitTest(20, CGRectZero, CGRectZero, dock, path));
        NSString *nc = @"com.apple.notificationcenterui";
        NSString *ncPath = @"/System/Library/CoreServices/NotificationCenter.app";
        assert(requiresSystemHitTest(21, display, display, nc, ncPath));
        assert(requiresSystemHitTest(23, display, display, nc, ncPath));
        assert(!requiresSystemHitTest(23, CGRectInset(display, 1, 0), display, nc, ncPath));
        assert(!requiresSystemHitTest(23, display, display, nc, @"/tmp/NotificationCenter.app"));
        assert(!requiresSystemHitTest(23, display, display, @"other", ncPath));
        assert(!requiresSystemHitTest(22, display, display, nc, ncPath));
        checkTypingFocus();
        checkPageAddress();
        rd_listen(pauseTask);
        assert(!created && !rd_drive_ready() && !(rd_permissions() & 22));
        inputGranted = failCreate = true;
        rd_listen(pauseTask);
        assert(created == 1 && !rd_drive_ready() && (rd_permissions() & 22) == 16);
        failCreate = false;
        attachAndLose(false, false);
        accessibilityGranted = true;
        attachAndLose(true, true);
        attachAndLose(true, false);
        attachAndLose(false, false);
        assert(created == 5 && pauses == 5);
        puts("Simulated listener checks passed for denial, pause, invalidation and reconnect.");
    }
    return 0;
}
