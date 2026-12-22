// Compile the native listener in isolation. Test ports cannot receive system
// input. This executable never requests a grant or dispatches an event.
#import <ApplicationServices/ApplicationServices.h>
#include <assert.h>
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
static AXError fixtureSet(AXUIElementRef el, CFStringRef key, CFTypeRef value) {
    (void)el; (void)key; (void)value;
    return kAXErrorSuccess;
}
#define AXUIElementCopyAttributeValue fixtureAttribute
#define AXUIElementCopyMultipleAttributeValues fixtureAttributes
#define AXUIElementCreateApplication fixtureApp
#define AXUIElementSetMessagingTimeout fixtureTimeout
#define AXUIElementSetAttributeValue fixtureSet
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

static NSDictionary *element(NSString *role, CGRect r, NSDictionary *more) {
    NSMutableDictionary *result = [@{
        @"AXRole": role,
        @"AXPosition": CFBridgingRelease(AXValueCreate(kAXValueCGPointType, &r.origin)),
        @"AXSize": CFBridgingRelease(AXValueCreate(kAXValueCGSizeType, &r.size))
    } mutableCopy];
    [result addEntriesFromDictionary:more ?: @{}];
    return result;
}

// Runs the real tree walk over one window holding `children`.
static NSDictionary *readTree(NSArray *children) {
    NSDictionary *window = element(@"AXWindow", CGRectMake(0, 0, 800, 600), @{@"AXChildren": children});
    fixtureApplication = @{@"AXFocusedWindow": window, @"AXWindows": @[window]};
    char *raw = rd_ax(getpid() + 3, 0, 0, 800, 600, NULL);
    assert(raw);
    NSDictionary *result = [NSJSONSerialization JSONObjectWithData:[NSData dataWithBytes:raw length:strlen(raw)]
                                                           options:0 error:nil];
    rd_free(raw);
    assert(result);
    return result;
}

static void checkStates(void) {
    accessibilityGranted = true;
    CGRect at = CGRectMake(10, 10, 20, 20);
    NSMutableArray *children = [NSMutableArray array];
    for (int i = 0; i < 240; i++)
        [children addObject:element(@"AXButton", at, @{@"AXTitle": @"Go"})];
    [children addObject:element(@"AXCheckBox", at, @{@"AXTitle": @"Past the limit", @"AXValue": @1})];
    [children addObject:element(@"AXCheckBox", at, @{@"AXTitle": @"Disabled", @"AXValue": @0, @"AXEnabled": @NO})];
    NSDictionary *tree = readTree(children);
    NSArray *states = [tree[@"states"] valueForKey:@"text"];
    assert([tree[@"targets"] count] == 240);
    assert(([states isEqual:@[ @"Past the limit on", @"Disabled off" ]]));
    // The label stays where it was, so text split across labels still joins.
    assert(([[tree[@"spans"] valueForKey:@"text"] isEqual:@[ @"Past the limit", @"Disabled" ]]));
    accessibilityGranted = false;
}

// A row named from its text says so, or it could skip review.
static void checkRows(void) {
    accessibilityGranted = true;
    CGRect row = CGRectMake(10, 40, 400, 20), text = CGRectMake(20, 40, 80, 20);
    NSDictionary *tree = readTree(@[
        element(@"AXRow", row, @{@"AXChildren": @[element(@"AXStaticText", text, @{@"AXValue": @"Search"})]})
    ]);
    NSDictionary *found = [tree[@"targets"] firstObject];
    assert([found[@"role"] isEqual:@"AXRow"] && [found[@"label"] isEqual:@"Search"]);
    assert([found[@"borrowed"] boolValue]);

    // Text inside a button is not where to click the row.
    NSDictionary *button = element(@"AXButton", text, @{
        @"AXTitle": @"Remove",
        @"AXChildren": @[element(@"AXGroup", text, @{
            @"AXChildren": @[element(@"AXStaticText", text, @{@"AXValue": @"Inside"})]})]
    });
    CGRect after = CGRectMake(120, 40, 80, 20);
    tree = readTree(@[element(@"AXRow", row, @{@"AXChildren": @[
        button, element(@"AXStaticText", after, @{@"AXValue": @"Outside"})]})]);
    assert(([[tree[@"targets"] valueForKey:@"label"] isEqual:@[ @"Remove", @"Outside" ]]));

    // Rows never push a control with its own name past the limit.
    NSMutableArray *many = [NSMutableArray array];
    for (int i = 0; i < 10; i++)
        [many addObject:element(@"AXRow", row, @{@"AXChildren": @[
            element(@"AXStaticText", text, @{@"AXValue": @"Row"})]})];
    for (int i = 0; i < 240; i++) [many addObject:element(@"AXButton", text, @{@"AXTitle": @"Go"})];
    tree = readTree(many);
    NSArray *labels = [tree[@"targets"] valueForKey:@"label"];
    assert(labels.count == 240 && ![labels containsObject:@"Row"] && [tree[@"partial"] boolValue]);

    // The value of a switch is its state, so it stays unnamed and can borrow.
    tree = readTree(@[element(@"AXCheckBox", text, @{@"AXValue": @"enabled"})]);
    assert([tree[@"targets"] count] == 0);
    assert([[[tree[@"unnamed"] firstObject] objectForKey:@"state"] isEqual:@"enabled"]);
    assert(([[tree[@"states"] valueForKey:@"text"] isEqual:@[ @"enabled" ]]));
    accessibilityGranted = false;
}

// Every switch and menu is listed, and nothing borrows a name when some are not.
static void checkBlockers(void) {
    accessibilityGranted = true;
    CGRect at = CGRectMake(10, 40, 20, 20);
    NSDictionary *bare = element(@"AXCheckBox", at, @{@"AXValue": @0});
    NSDictionary *tree = readTree(@[bare, element(@"AXMenuButton", at, @{@"AXTitle": @"More"})]);
    assert([tree[@"toggles"] count] == 2 && [tree[@"unnamed"] count] == 1);
    NSMutableArray *many = [NSMutableArray arrayWithObject:bare];
    for (int i = 0; i < 240; i++) [many addObject:element(@"AXMenuButton", at, @{@"AXTitle": @"More"})];
    tree = readTree(many);
    assert([tree[@"toggles"] count] == 240 && [tree[@"unnamed"] count] == 0);
    accessibilityGranted = false;
}

int main(void) {
    @autoreleasepool {
        checkWindows();
        alarm(8);
        checkStates();
        checkRows();
        checkBlockers();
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
