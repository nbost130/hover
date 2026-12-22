// Run the native window checks against fixture windows. Nothing here reads or
// moves a real window, requests a grant or dispatches input.
#import <AppKit/AppKit.h>
#import <ApplicationServices/ApplicationServices.h>
#import <objc/runtime.h>
#include <unistd.h>

static int failures;
#define CHECK(x) do { if (!(x)) { failures++; fprintf(stderr, "line %d: %s\n", __LINE__, #x); } } while (0)

static bool trusted = true;
static NSDictionary *fixtureApp;
static NSArray *screen;
static id written;

static pid_t frontPID = 1234, elementPID = 1234;
static NSInteger topNumber = 50;
static NSString *ownerBundle = @"com.google.Chrome", *ownerPath = @"/Applications/Google Chrome.app";

// NSNull stands for a read that timed out, this for one from a destroyed element.
static NSString *const destroyed = @"<destroyed element>";
static AXError fixtureAttribute(AXUIElementRef el, CFStringRef key, CFTypeRef *value) {
    id result = ((__bridge NSDictionary *)el)[(__bridge NSString *)key];
    if (!result) return kAXErrorNoValue;
    if (result == NSNull.null) return kAXErrorCannotComplete;
    if (result == destroyed) return kAXErrorInvalidUIElement;
    *value = CFBridgingRetain(result);
    return kAXErrorSuccess;
}
__attribute__((unused)) static AXError fixtureWindowID(AXUIElementRef el, CGWindowID *window) {
    *window = [((__bridge NSDictionary *)el)[@"wid"] unsignedIntValue];
    return *window ? kAXErrorSuccess : kAXErrorFailure;
}
static AXError fixtureSet(AXUIElementRef el, CFStringRef key, CFTypeRef value) {
    (void)key; (void)value;
    written = (__bridge id)el;
    return kAXErrorSuccess;
}
// The tree read's bulk attribute call. These fixtures need only the window chosen.
static AXError fixtureAttributes(AXUIElementRef el, CFArrayRef names, AXCopyMultipleAttributeOptions options,
                                 CFArrayRef *values) {
    (void)el; (void)names; (void)options; (void)values;
    return kAXErrorFailure;
}
static AXError fixtureElementAt(AXUIElementRef system, float x, float y, AXUIElementRef *element) {
    (void)system; (void)x; (void)y;
    *element = (AXUIElementRef)CFBridgingRetain(@{});
    return kAXErrorSuccess;
}
static AXError fixtureElementPID(AXUIElementRef el, pid_t *pid) {
    (void)el;
    *pid = elementPID;
    return kAXErrorSuccess;
}
static CGError fixtureDisplays(CGPoint point, uint32_t max, CGDirectDisplayID *displays, uint32_t *count) {
    (void)point; (void)max;
    displays[0] = 1;
    *count = 1;
    return kCGErrorSuccess;
}
#define AXUIElementCopyElementAtPosition fixtureElementAt
#define AXUIElementGetPid fixtureElementPID
#define CGGetDisplaysWithPoint fixtureDisplays
#define CGDisplayBounds(screen) ((void)(screen), CGRectMake(0, 0, 1920, 1080))
#define AXUIElementCopyAttributeValue fixtureAttribute
#define AXUIElementSetAttributeValue fixtureSet
#define AXUIElementCopyMultipleAttributeValues fixtureAttributes
#define AXUIElementCreateApplication(pid) ((AXUIElementRef)CFBridgingRetain(fixtureApp))
#define AXUIElementSetMessagingTimeout(element, seconds) ((void)(element))
#define AXIsProcessTrusted() trusted
// 0 reads the real clock. Anything else is how far each read moves a fake one.
static CFAbsoluteTime tick;
static CFAbsoluteTime fixtureClock(void) {
    static CFAbsoluteTime now;
    return tick ? (now += tick) : CFAbsoluteTimeGetCurrent();
}
#define CFAbsoluteTimeGetCurrent fixtureClock
#define _AXUIElementGetWindow fixtureWindowID
#define CGWindowListCopyWindowInfo(option, window) ((CFArrayRef)CFBridgingRetain(screen))
#include "../src-rust/native/desktop.m"

@interface FixtureRunning : NSObject
@end
@implementation FixtureRunning
- (NSString *)bundleIdentifier { return ownerBundle; }
- (NSURL *)bundleURL { return [NSURL fileURLWithPath:ownerPath]; }
- (pid_t)processIdentifier { return frontPID; }
@end
static id fixtureRunning(id self, SEL sel, pid_t pid) {
    (void)self; (void)sel; (void)pid;
    return [FixtureRunning new];
}

static id fixtureFront(id self, SEL sel) {
    (void)self; (void)sel;
    return [FixtureRunning new];
}
static NSInteger fixtureNumberAt(id self, SEL sel, NSPoint point, NSInteger below) {
    (void)self; (void)sel; (void)point; (void)below;
    return topNumber;
}

static const CGRect place = {{50, 100}, {800, 600}};

// The window list's own rectangle format.
static id bounds(CGRect r) { return CFBridgingRelease(CGRectCreateDictionaryRepresentation(r)); }

static NSDictionary *button(void) { return @{@"AXRole": @"AXButton"}; }
static NSMutableArray *buttons(NSUInteger count) {
    NSMutableArray *all = [NSMutableArray array];
    while (all.count < count) [all addObject:button()];
    return all;
}
static NSDictionary *window(unsigned wid, CGRect at, NSString *subrole, NSArray *children) {
    return @{
        @"wid": @(wid), @"AXRole": @"AXWindow", @"AXSubrole": subrole, @"AXChildren": children,
        @"AXPosition": CFBridgingRelease(AXValueCreate(kAXValueCGPointType, &at.origin)),
        @"AXSize": CFBridgingRelease(AXValueCreate(kAXValueCGSizeType, &at.size))
    };
}
static NSDictionary *ordinary(unsigned wid) {
    return window(wid, place, @"AXStandardWindow", buttons(20));
}
static NSDictionary *incognito(unsigned wid) {
    return window(wid, place, @"AXStandardWindow",
                  @[button(), @{@"AXRole": @"AXButton", @"AXDescription": @"Incognito"}]);
}
static void use(NSDictionary *focused, NSArray *windows) {
    fixtureApp = @{@"AXFocusedWindow": focused, @"AXWindows": windows};
}
static bool isPrivate(unsigned wid, CGRect at) {
    return rd_window_private(1234, wid, at.origin.x, at.origin.y, at.size.width, at.size.height) != 0;
}
static bool walk(NSArray *children) {
    return browserWindowIsPrivate((__bridge AXUIElementRef)window(1, place, @"AXStandardWindow", children));
}

static void checkPrivateWalk(void) {
    CHECK(browserWindowIsPrivate(NULL));
    CHECK(walk(@[]));
    // Hundreds of tabs still complete, and a label behind them is still seen.
    CHECK(!walk(buttons(1500)));
    NSMutableArray *deep = buttons(600);
    [deep addObject:@{@"AXRole": @"AXButton", @"AXDescription": @"Incognito"}];
    CHECK(walk(deep));
    CHECK(walk(buttons(5000)));
    CHECK(walk(@[@{@"AXRole": @"AXGroup", @"AXChildren": NSNull.null}]));
    CHECK(walk(@[@{@"AXRole": @"AXButton", @"AXDescription": NSNull.null}]));
    CHECK(walk(@[@{}]));
    CHECK(walk(@[@{@"AXRole": @"AXToolbar", @"AXChildren": destroyed}]));
    CHECK(walk(@[@{@"AXRole": @"AXButton", @"AXDescription": destroyed}]));
    // A walk still running at the two-second ceiling counts as private. These
    // twenty buttons take about one second on the first clock and four on the second.
    tick = 0.05;
    CHECK(!walk(buttons(20)));
    tick = 0.2;
    CHECK(walk(buttons(20)));
    tick = 0;
}

// A refusal says which it is: 1 for private, 2 for a check that did not finish.
static void checkRefusalKind(void) {
    NSDictionary *plain = ordinary(1), *hidden = incognito(2);
    NSDictionary *opening = window(1, place, @"AXStandardWindow", @[]);
    NSDictionary *busy = window(1, place, @"AXStandardWindow",
                                @[@{@"AXRole": @"AXGroup", @"AXChildren": NSNull.null}]);
    int (^kind)(unsigned) = ^(unsigned wid) {
        return (int)rd_window_private(1234, wid, place.origin.x, place.origin.y, place.size.width, place.size.height);
    };
    use(plain, @[plain, hidden]);
    CHECK(kind(1) == 0);
    CHECK(kind(2) == 1);
    use(opening, @[opening]);
    CHECK(kind(1) == 2);
    use(busy, @[busy]);
    CHECK(kind(1) == 2);
    fixtureApp = @{};
    CHECK(kind(1) == 2);
    // Among twins, a private one settles it. An unfinished one does not pass.
    NSDictionary *unfinished = window(0, place, @"AXStandardWindow", @[]);
    use(unfinished, @[unfinished, incognito(0)]);
    CHECK(kind(7) == 1);
    use(unfinished, @[unfinished, ordinary(0)]);
    CHECK(kind(7) == 2);
    // The list of windows did not load, so a private twin may be missing.
    fixtureApp = @{@"AXFocusedWindow": ordinary(0), @"AXWindows": NSNull.null};
    CHECK(kind(7) == 2);
    fixtureApp = @{@"AXFocusedWindow": plain, @"AXWindows": NSNull.null};
    CHECK(kind(1) == 0);
}

static void checkAskedWindow(void) {
    NSDictionary *plain = ordinary(1), *hidden = incognito(2);
    use(hidden, @[hidden, plain]);
    CHECK(!isPrivate(1, place));
    use(plain, @[plain, hidden]);
    CHECK(isPrivate(2, place));
    // No window with that id or those bounds is not another window's answer.
    CHECK(isPrivate(9, CGRectMake(900, 100, 400, 300)));
    fixtureApp = @{};
    CHECK(isPrivate(1, place));
    // Twins that report no id: any one of them may be captured.
    NSDictionary *front = ordinary(0), *back = incognito(0);
    NSDictionary *second = window(0, place, @"AXStandardWindow", buttons(30));
    use(front, @[front, second]);
    CHECK(!isPrivate(7, place));
    use(front, @[front, second, back]);
    CHECK(isPrivate(7, place));
    use(back, @[back, front]);
    CHECK(isPrivate(7, place));
    // Another known id is another window, even alone at those bounds.
    use(plain, @[plain]);
    CHECK(isPrivate(2, place));
    use(plain, @[plain, back]);
    CHECK(isPrivate(2, place));
    use(plain, @[plain, front]);
    CHECK(!isPrivate(2, place));
    NSDictionary *dialog = window(0, place, @"AXDialog", buttons(3));
    use(dialog, @[dialog]);
    CHECK(!isPrivate(7, place));
    use(plain, @[plain]);
    trusted = false;
    CHECK(isPrivate(1, place));
    trusted = true;
    rd_set_incognito_shield(false);
    CHECK(!isPrivate(9, CGRectZero));
    rd_set_incognito_shield(true);
}

static void checkWindowAction(void) {
    NSDictionary *focused = ordinary(1), *asked = ordinary(2);
    use(focused, @[focused, asked]);
    screen = @[@{(id)kCGWindowNumber: @2, (id)kCGWindowOwnerPID: @1234, (id)kCGWindowBounds: bounds(place)}];
    written = nil;
    CHECK(rd_window_action(1234, 2, 5, 0));
    CHECK(written == asked);
    written = nil;
    CHECK(!rd_window_action(1234, 3, 5, 0));
    CHECK(!written);
    // The asked window is missing from the app's list: its neighbour stays put.
    use(focused, @[focused]);
    CHECK(!rd_window_action(1234, 2, 5, 0));
    CHECK(!written);
}

static NSDictionary *titled(NSString *title, NSDictionary *w) {
    NSMutableDictionary *named = [w mutableCopy];
    named[@"AXTitle"] = title;
    return named;
}
// The title of the window the tree read picked, or nil when it read none.
static NSString *titleRead(unsigned wid) {
    char *json = rd_ax(1234, wid, place.origin.x, place.origin.y, place.size.width, place.size.height, NULL);
    if (!json) return nil;
    NSData *data = [NSData dataWithBytesNoCopy:json length:strlen(json) freeWhenDone:YES];
    return [NSJSONSerialization JSONObjectWithData:data options:0 error:nil][@"title"];
}

static void checkWindowRead(void) {
    NSDictionary *front = titled(@"front", ordinary(1)), *asked = titled(@"asked", ordinary(2));
    use(front, @[front, asked]);
    CHECK([titleRead(2) isEqual:@"asked"]);
    // With no ids it picks as the check does: a standard window before a dialog.
    NSDictionary *dialog = titled(@"dialog", window(0, place, @"AXDialog", buttons(3)));
    NSDictionary *plain = titled(@"plain", ordinary(0));
    use(dialog, @[dialog, plain]);
    CHECK([titleRead(7) isEqual:@"plain"]);
    // Another known id is not read, at the same bounds or nearly the same.
    CGRect near = CGRectOffset(place, 20, 0);
    use(front, @[front]);
    CHECK(!titleRead(2));
    NSDictionary *other = titled(@"other", window(1, near, @"AXStandardWindow", buttons(3)));
    use(other, @[other]);
    CHECK(!titleRead(2));
    // A slightly different frame still matches when no id says otherwise.
    NSDictionary *nudged = titled(@"nudged", window(0, near, @"AXStandardWindow", buttons(3)));
    use(nudged, @[nudged]);
    CHECK([titleRead(2) isEqual:@"nudged"]);
}

static NSDictionary *layered(unsigned wid, pid_t owner, int layer, CGRect at) {
    return @{(id)kCGWindowNumber: @(wid), (id)kCGWindowOwnerPID: @(owner), (id)kCGWindowLayer: @(layer),
             (id)kCGWindowAlpha: @1, (id)kCGWindowBounds: bounds(at)};
}
// The target is window 50 of process 1234, under one other window.
static int hitUnder(pid_t owner, int layer, CGRect at) {
    screen = @[layered(60, owner, layer, at), layered(50, 1234, 0, place)];
    return rd_hit(1234, 50, 400, 300);
}

static void checkCoveredClicks(void) {
    CGRect display = CGRectMake(0, 0, 1920, 1080), panel = CGRectMake(300, 200, 300, 200);
    atomic_store(&listening, true);
    CHECK(hitUnder(777, NSNormalWindowLevel, panel) == 5);

    // A floating panel of another app: click-through passes, one that takes clicks blocks.
    CHECK(hitUnder(777, NSFloatingWindowLevel, panel) == 0);
    topNumber = 60;
    CHECK(hitUnder(777, NSFloatingWindowLevel, panel) == 5);
    topNumber = 50;
    elementPID = 777;
    CHECK(hitUnder(777, NSFloatingWindowLevel, panel) == 5);
    elementPID = 1234;
    CHECK(hitUnder(1234, NSFloatingWindowLevel, panel) == 4);

    struct { int layer; NSString *bundle, *path; } planes[] = {
        {20, @"com.apple.dock", @"/System/Library/CoreServices/Dock.app"},
        {23, @"com.apple.notificationcenterui", @"/System/Library/CoreServices/NotificationCenter.app"},
    };
    for (size_t i = 0; i < sizeof(planes) / sizeof(*planes); i++) {
        ownerBundle = planes[i].bundle;
        ownerPath = planes[i].path;
        CHECK(hitUnder(777, planes[i].layer, display) == 0);
        topNumber = 60;
        CHECK(hitUnder(777, planes[i].layer, display) == 5);
        topNumber = 50;
        // Only the whole-display surface of the system's own copy qualifies.
        CHECK(hitUnder(777, planes[i].layer, CGRectInset(display, 1, 0)) == 5);
        ownerPath = @"/tmp/Copy.app";
        CHECK(hitUnder(777, planes[i].layer, display) == 5);
    }
    ownerBundle = @"com.google.Chrome";
    ownerPath = @"/Applications/Google Chrome.app";
}

static void checkSystemPlanes(void) {
    CGRect display = CGRectMake(0, 0, 3840, 1080);
    NSString *dock = @"com.apple.dock", *path = @"/System/Library/CoreServices/Dock.app";
    CHECK(requiresSystemHitTest(20, display, display, dock, path));
    CHECK(!requiresSystemHitTest(20, CGRectInset(display, 1, 0), display, dock, path));
    CHECK(!requiresSystemHitTest(20, display, display, dock, @"/tmp/Dock.app"));
    CHECK(!requiresSystemHitTest(20, display, display, @"other", path));
    CHECK(!requiresSystemHitTest(21, display, display, dock, path));
    CHECK(!requiresSystemHitTest(20, CGRectZero, CGRectZero, dock, path));
    NSString *nc = @"com.apple.notificationcenterui";
    NSString *ncPath = @"/System/Library/CoreServices/NotificationCenter.app";
    CHECK(requiresSystemHitTest(21, display, display, nc, ncPath));
    CHECK(requiresSystemHitTest(23, display, display, nc, ncPath));
    CHECK(!requiresSystemHitTest(23, CGRectInset(display, 1, 0), display, nc, ncPath));
    CHECK(!requiresSystemHitTest(23, display, display, nc, @"/tmp/NotificationCenter.app"));
    CHECK(!requiresSystemHitTest(23, display, display, @"other", ncPath));
    CHECK(!requiresSystemHitTest(22, display, display, nc, ncPath));
}

int main(void) {
    @autoreleasepool {
        alarm(30);
        Method running = class_getClassMethod(NSRunningApplication.class,
                                              @selector(runningApplicationWithProcessIdentifier:));
        method_setImplementation(running, (IMP)fixtureRunning);
        method_setImplementation(class_getInstanceMethod(NSWorkspace.class, @selector(frontmostApplication)),
                                 (IMP)fixtureFront);
        method_setImplementation(class_getClassMethod(NSWindow.class,
                                     @selector(windowNumberAtPoint:belowWindowWithWindowNumber:)),
                                 (IMP)fixtureNumberAt);
        checkPrivateWalk();
        checkRefusalKind();
        checkAskedWindow();
        checkWindowAction();
        checkWindowRead();
        checkSystemPlanes();
        checkCoveredClicks();
        if (failures) {
            fprintf(stderr, "%d window checks failed.\n", failures);
            return 1;
        }
        puts("Window checks passed.");
    }
    return 0;
}
