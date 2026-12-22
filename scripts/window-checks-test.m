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

// NSNull stands for a read that timed out.
static AXError fixtureAttribute(AXUIElementRef el, CFStringRef key, CFTypeRef *value) {
    id result = ((__bridge NSDictionary *)el)[(__bridge NSString *)key];
    if (!result) return kAXErrorNoValue;
    if (result == NSNull.null) return kAXErrorCannotComplete;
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
#define AXUIElementCopyAttributeValue fixtureAttribute
#define AXUIElementSetAttributeValue fixtureSet
#define AXUIElementCreateApplication(pid) ((AXUIElementRef)CFBridgingRetain(fixtureApp))
#define AXUIElementSetMessagingTimeout(element, seconds) ((void)(element))
#define AXIsProcessTrusted() trusted
#define _AXUIElementGetWindow fixtureWindowID
#define CGWindowListCopyWindowInfo(option, window) ((CFArrayRef)CFBridgingRetain(screen))
#include "../src-rust/native/desktop.m"

@interface FixtureRunning : NSObject
@end
@implementation FixtureRunning
- (NSString *)bundleIdentifier { return @"com.google.Chrome"; }
- (NSURL *)bundleURL { return [NSURL fileURLWithPath:@"/Applications/Google Chrome.app"]; }
@end
static id fixtureRunning(id self, SEL sel, pid_t pid) {
    (void)self; (void)sel; (void)pid;
    return [FixtureRunning new];
}

static const CGRect place = {{50, 100}, {800, 600}};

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
    return rd_window_private(1234, wid, at.origin.x, at.origin.y, at.size.width, at.size.height);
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
    // Twins that report no id: the front-most one answers.
    NSDictionary *front = ordinary(0), *back = incognito(0);
    use(front, @[front, back]);
    CHECK(!isPrivate(7, place));
    use(back, @[back, front]);
    CHECK(isPrivate(7, place));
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
    screen = @[@{(id)kCGWindowNumber: @2, (id)kCGWindowOwnerPID: @1234, (id)kCGWindowBounds: box(place)}];
    written = nil;
    CHECK(rd_window_action(1234, 2, 5, 0));
    CHECK(written == asked);
    written = nil;
    CHECK(!rd_window_action(1234, 3, 5, 0));
    CHECK(!written);
}

int main(void) {
    @autoreleasepool {
        alarm(30);
        Method running = class_getClassMethod(NSRunningApplication.class,
                                              @selector(runningApplicationWithProcessIdentifier:));
        method_setImplementation(running, (IMP)fixtureRunning);
        checkPrivateWalk();
        checkAskedWindow();
        checkWindowAction();
        if (failures) {
            fprintf(stderr, "%d window checks failed.\n", failures);
            return 1;
        }
        puts("Window checks passed.");
    }
    return 0;
}
