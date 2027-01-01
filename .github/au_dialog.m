// Opens the installed Audio Unit's editor the way a DAW does and presses a button that asks
// for a file. Whatever becomes of the dialog, this process has to live on, as a DAW would:
// au_dialog <subtype> <manufacturer> cancel|pick|none|close [<x> <y>]...
// Each x and y is a place to click, as a part of the editor's size: the last one is the button.
// Without them the button is looked for.
#import <AudioToolbox/AudioToolbox.h>
#import <AudioUnit/AUCocoaUIView.h>
#import <Cocoa/Cocoa.h>
#import <objc/runtime.h>

// CI's virtual Mac has no graphics card, and the editor asks for one: here
// the software renderer has to do.
static id (*pixelFormat)(id, SEL, const uint32_t *);
static id anyRenderer(id self, SEL name, const uint32_t *wanted) {
    uint32_t attributes[64] = {0};
    for (int n = 0; *wanted && n < 63; wanted++)
        if (*wanted != NSOpenGLPFAAccelerated) attributes[n++] = *wanted;
    return pixelFormat(self, name, attributes);
}

// A DAW's event loop runs; the one here is only stepped.
static BOOL running(id self, SEL name) { return YES; }

static NSWindow *window;
static BOOL noPanel;
static int asked;
static NSOpenPanel *(*realPanel)(id, SEL);

// A new panel takes the focus from the DAW's window, and macOS says so at once.
static NSOpenPanel *openPanel(id self, SEL name) {
    asked++;
    [NSNotificationCenter.defaultCenter postNotificationName:NSWindowDidResignKeyNotification object:window];
    return noPanel ? nil : realPanel(self, name);
}

static NSURL *picked;
static int taken;
static NSURL *pickedURL(id self, SEL name) { taken++; return picked; }
static NSArray<NSURL *> *pickedURLs(id self, SEL name) { taken++; return @[picked]; }

// A dialog that blocks is closed from here, as nothing else gets to run.
static int blocked;
static void closeBlocking(void) {
    static int seen;
    if (!NSApp.modalWindow) seen = 0;
    else if (++seen == 10) {
        seen = 0;
        blocked++;
        [NSApp stopModalWithCode:picked ? NSModalResponseOK : NSModalResponseCancel];
    }
}

static void replace(Class class, SEL name, IMP with) {
    method_setImplementation(class_getInstanceMethod(class, name), with);
}

static void check(BOOL ok, NSString *what) {
    printf("%s: %s\n", ok ? "ok" : "FAILED", what.UTF8String);
    fflush(stdout);
    if (!ok) exit(1);
}

static void run(double seconds) {
    [NSRunLoop.currentRunLoop runUntilDate:[NSDate dateWithTimeIntervalSinceNow:seconds]];
}

static OSType code(const char *s) {
    return (OSType)s[0] << 24 | (OSType)s[1] << 16 | (OSType)s[2] << 8 | (OSType)s[3];
}

static NSEvent *mouse(NSEventType type, NSView *view, NSPoint at) {
    if (!view.isFlipped) at.y = view.bounds.size.height - at.y;
    return [NSEvent mouseEventWithType:type
                              location:[view convertPoint:at toView:nil]
                         modifierFlags:0
                             timestamp:NSProcessInfo.processInfo.systemUptime
                          windowNumber:view.window.windowNumber
                               context:nil
                           eventNumber:0
                            clickCount:1
                              pressure:1];
}

static void click(NSView *editor, NSPoint at) {
    [editor mouseMoved:mouse(NSEventTypeMouseMoved, editor, at)];
    run(0.05);
    [editor mouseDown:mouse(NSEventTypeLeftMouseDown, editor, at)];
    run(0.05);
    [editor mouseUp:mouse(NSEventTypeLeftMouseUp, editor, at)];
    run(0.1);
}

// Presses all over the page until the button is found, and then where it was.
static void press(NSView *editor, int count, char **places) {
    static NSPoint found;
    static const double columns[] = {0.36, 0.25, 0.5, 0.12, 0.62, 0.75, 0.88};
    NSSize size = editor.bounds.size;
    int before = asked;
    if (asked) {
        click(editor, found);
        run(0.5);
    }
    for (int i = 0; i + 1 < count && asked == before; i += 2) {
        found = NSMakePoint(size.width * atof(places[i]), size.height * atof(places[i + 1]));
        click(editor, found);
        run(2);
    }
    for (int pass = 0; pass < 3 && !count; pass++)
        for (int i = 0; i < 7; i++)
            for (double y = 0.08; y < 0.99 && asked == before; y += 0.022) {
                found = NSMakePoint(size.width * columns[i], size.height * y);
                click(editor, found);
                if (asked == before) continue;
                printf("the button is at %.2f, %.2f\n", columns[i], y);
            }
    check(asked > before, @"the button asks for a file");
}

// Waits for the dialog and closes it.
static void answer(NSModalResponse with) {
    static int closed;
    for (int i = 0; i < 150 && !window.attachedSheet && blocked == closed; i++) run(0.1);
    check(window.attachedSheet || blocked > closed, @"the dialog opens");
    if (blocked > closed) {
        closed = blocked;
    } else {
        run(1);
        [window endSheet:window.attachedSheet returnCode:with];
        for (int i = 0; i < 50 && window.attachedSheet; i++) run(0.1);
    }
    run(1);
    check(!window.attachedSheet && !NSApp.modalWindow, @"the dialog closes");
}

// macOS's own script shows the dialog when there is no panel.
static void endScript(void) {
    NSString *find = [NSString stringWithFormat:@"pgrep -P %d osascript", getpid()];
    BOOL there = NO;
    for (int i = 0; i < 100 && !there; i++) {
        run(0.1);
        there = system([find stringByAppendingString:@" > /dev/null"].UTF8String) == 0;
    }
    check(there, @"a script shows the dialog");
    run(1);
    system([NSString stringWithFormat:@"kill $(%@)", find].UTF8String);
    run(1);
}

int main(int argc, char **argv) {
    @autoreleasepool {
        NSString *mode = @(argv[3]);
        Method format = class_getInstanceMethod(NSOpenGLPixelFormat.class, @selector(initWithAttributes:));
        pixelFormat = (void *)method_setImplementation(format, (IMP)anyRenderer);
        [NSApplication sharedApplication];
        NSApp.activationPolicy = NSApplicationActivationPolicyRegular;
        replace(NSApplication.class, @selector(isRunning), (IMP)running);
        Method panel = class_getClassMethod(NSOpenPanel.class, @selector(openPanel));
        realPanel = (void *)method_setImplementation(panel, (IMP)openPanel);
        noPanel = [mode isEqual:@"none"];
        NSTimer *timer = [NSTimer timerWithTimeInterval:0.1 repeats:YES block:^(NSTimer *t) { closeBlocking(); }];
        [NSRunLoop.mainRunLoop addTimer:timer forMode:NSRunLoopCommonModes];
        [NSRunLoop.mainRunLoop addTimer:timer forMode:NSModalPanelRunLoopMode];

        AudioComponentDescription wanted = {kAudioUnitType_MusicDevice, code(argv[1]), code(argv[2]), 0, 0};
        AudioComponent component = AudioComponentFindNext(NULL, &wanted);
        check(component != NULL, @"the component is registered");
        AudioUnit unit;
        check(AudioComponentInstanceNew(component, &unit) == noErr, @"it opens");
        check(AudioUnitInitialize(unit) == noErr, @"it initializes");

        AudioUnitCocoaViewInfo info;
        UInt32 bytes = sizeof info;
        check(AudioUnitGetProperty(unit, kAudioUnitProperty_CocoaUI, kAudioUnitScope_Global, 0, &info, &bytes) == noErr,
              @"it has an editor");
        NSBundle *bundle = [NSBundle bundleWithURL:(__bridge NSURL *)info.mCocoaAUViewBundleLocation];
        Class factory = [bundle classNamed:(__bridge NSString *)info.mCocoaAUViewClass[0]];
        NSView *outer = [[factory new] uiViewForAudioUnit:unit withSize:NSMakeSize(800, 600)];
        check(outer != nil, @"the editor opens");

        window = [[NSWindow alloc] initWithContentRect:outer.frame
                                             styleMask:NSWindowStyleMaskTitled
                                               backing:NSBackingStoreBuffered
                                                 defer:NO];
        window.releasedWhenClosed = NO;
        [window.contentView addSubview:outer];
        [window makeKeyAndOrderFront:nil];
        run(2);
        NSView *editor = outer.subviews.firstObject;
        [window makeFirstResponder:editor];
        check(window.firstResponder == editor, @"the editor has the keyboard");

        if ([mode isEqual:@"pick"]) {
            // No file for this plugin: the editor has to say so, not fall over it.
            NSString *path = [NSTemporaryDirectory() stringByAppendingPathComponent:@"not for this plugin.mid"];
            [@"MThd and nothing else" writeToFile:path atomically:YES encoding:NSUTF8StringEncoding error:nil];
            picked = [NSURL fileURLWithPath:path];
            for (Class class in @[NSSavePanel.class, NSOpenPanel.class])
                replace(class, @selector(URL), (IMP)pickedURL);
            replace(NSOpenPanel.class, @selector(URLs), (IMP)pickedURLs);
        }
        press(editor, argc - 4, argv + 4);
        if (noPanel) {
            endScript();
        } else if (![mode isEqual:@"close"]) {
            answer(picked ? NSModalResponseOK : NSModalResponseCancel);
            if (picked) check(taken > 0, @"the plugin takes the file");
            picked = nil;
            press(editor, argc - 4, argv + 4);
            answer(NSModalResponseCancel);
        }
        BOOL left = [mode isEqual:@"close"];
        for (int i = 0; left && i < 150 && !window.attachedSheet && !blocked; i++) run(0.1);

        [outer removeFromSuperview];
        outer = nil;
        editor = nil;
        run(0.5);
        AudioUnitUninitialize(unit);
        check(AudioComponentInstanceDispose(unit) == noErr, @"it closes");
        if (left) answer(NSModalResponseCancel);
        run(0.5);
        check(YES, @"the DAW lives");
    }
    return 0;
}
