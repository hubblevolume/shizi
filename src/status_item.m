#import <AppKit/AppKit.h>
#import <QuartzCore/QuartzCore.h>
#import <objc/runtime.h>
#include <string.h>
#include <unistd.h>
#include "status_item.h"

@interface PBStatusController : NSObject <NSMenuDelegate>
@property(nonatomic, weak) NSWindow *window;
@property(nonatomic, strong) NSStatusItem *item;
@property(nonatomic, strong) NSMenuItem *modeItem;
@property(nonatomic, strong) NSMenuItem *historyItem;
@property(nonatomic, strong) NSMenuItem *placeItem;
@property(nonatomic, copy) NSArray<NSArray *> *history; // [number, title, detail]
@property(nonatomic, copy) NSString *historyNote;
@property(nonatomic) BOOL recording;
@property(nonatomic, copy) NSDictionary<NSString *, NSNumber *> *places; // app: below
// The app the open menu is about, and the one a place was chosen for.
@property(nonatomic, copy) NSString *menuApp;
@property(nonatomic, copy) NSString *menuAppName;
@property(nonatomic, copy) NSString *placeApp;
@property(nonatomic, copy) NSString *placeAppName;
@property(nonatomic, strong) id activationObserver;
@property(nonatomic) void (*wake)(void *);
@property(nonatomic) void *context;
@property(nonatomic) int32_t command;
@property(nonatomic) BOOL menuOpen;
@property(nonatomic) NSTimeInterval createdAt;
- (void)selectItem:(NSMenuItem *)sender;
@end

static void PBFillHistory(PBStatusController *controller);
static void PBFillPlaces(PBStatusController *controller);

@implementation PBStatusController
- (void)selectItem:(NSMenuItem *)sender {
    _command = (int32_t)sender.tag;
    _placeApp = _menuApp;
    _placeAppName = _menuAppName;
    if (_wake) _wake(_context);
}

- (void)menuWillOpen:(NSMenu *)menu {
    if (menu == _item.menu) _menuOpen = YES;
}

- (void)menuDidClose:(NSMenu *)menu {
    if (menu == _item.menu) _menuOpen = NO;
}

// Built when it opens, so that nothing moves under the pointer.
- (void)menuNeedsUpdate:(NSMenu *)menu {
    if (menu != _item.menu) return;
    PBFillHistory(self);
    PBFillPlaces(self);
}
@end

static char PBStatusControllerKey;

static void PBRequestOpen(PBStatusController *controller) {
    if (!controller) return;
    controller.command = PBStatusOpen;
    if (controller.wake) controller.wake(controller.context);
}

// winit's application delegate has no reopen handler, so a Dock-icon click on
// an app that is already active (for example after minimizing the window)
// would otherwise do nothing. Add the standard delegate method to winit's own
// delegate class at runtime and leave every other callback untouched.
static void PBInstallReopenHandler(PBStatusController *controller) {
    id delegate = NSApp.delegate;
    if (!delegate) return;
    objc_setAssociatedObject(delegate, &PBStatusControllerKey, controller,
                             OBJC_ASSOCIATION_RETAIN_NONATOMIC);
    Class cls = object_getClass(delegate);
    SEL sel = @selector(applicationShouldHandleReopen:hasVisibleWindows:);
    if (class_respondsToSelector(cls, sel)) return;
    IMP imp = imp_implementationWithBlock(^BOOL(id target, NSApplication *sender, BOOL visible) {
        (void)target;
        (void)sender;
        (void)visible;
        PBRequestOpen(objc_getAssociatedObject(NSApp.delegate, &PBStatusControllerKey));
        return NO;
    });
    class_addMethod(cls, sel, imp, "c@:@c");
}

static NSImage *PBStatusImage(void) {
    // The app icon in one ink: three actions with the first one lit, over text and its
    // caret. Every edge sits on a whole point, so it is crisp at 1x too; AppKit
    // supplies the light/dark menu-bar tint.
    NSImage *image = [NSImage imageWithSize:NSMakeSize(18, 16) flipped:YES
        drawingHandler:^BOOL(NSRect bounds) {
            (void)bounds;
            for (int i = 0; i < 3; ++i) {
                [[NSColor.blackColor colorWithAlphaComponent:i == 0 ? 1.0 : 0.5] setFill];
                [[NSBezierPath bezierPathWithRoundedRect:NSMakeRect(2 + 5 * i, 2, 4, 6)
                                                 xRadius:1.25 yRadius:1.25] fill];
            }
            [NSColor.blackColor setFill];
            NSRectFill(NSMakeRect(2, 11, 8, 2));
            NSRectFill(NSMakeRect(12, 10, 1, 4));
            return YES;
        }];
    image.template = YES;
    return image;
}

static NSImage *PBMenuSymbol(NSString *name) {
    if (!name) return nil;
    if (@available(macOS 11.0, *)) {
        NSImage *image = [NSImage imageWithSystemSymbolName:name
                                   accessibilityDescription:nil];
        image.size = NSMakeSize(16, 16);
        return image;
    }
    return nil;
}

static NSMenuItem *PBMenuItem(NSString *title, NSString *symbol, NSInteger command,
                              PBStatusController *controller) {
    NSMenuItem *item = [[NSMenuItem alloc] initWithTitle:title
                                                 action:@selector(selectItem:) keyEquivalent:@""];
    item.target = controller;
    item.tag = command;
    item.image = PBMenuSymbol(symbol);
    return item;
}

static void PBFillHistory(PBStatusController *controller) {
    NSMenu *menu = controller.historyItem.submenu;
    [menu removeAllItems];
    NSUInteger place = 0;
    for (NSArray *entry in controller.history) {
        NSInteger number = [entry[0] integerValue];
        NSMenuItem *item = [[NSMenuItem alloc] initWithTitle:entry[1] action:@selector(selectItem:)
                                               keyEquivalent:++place <= 9 ? @(place).stringValue : @""];
        item.keyEquivalentModifierMask = 0;
        item.target = controller;
        item.tag = PBStatusHistoryItem + number;
        item.toolTip = entry[2];
        [menu addItem:item];
    }
    if (controller.historyNote.length || !place) {
        NSString *words = controller.historyNote.length ? controller.historyNote
            : controller.recording ? @"还没有内容" : @"没有开启记录";
        NSMenuItem *note = [[NSMenuItem alloc] initWithTitle:words action:nil keyEquivalent:@""];
        note.enabled = NO;
        [menu addItem:note];
    }
    [menu addItem:NSMenuItem.separatorItem];
    [menu addItem:PBMenuItem(@"全部历史…", @"clock", PBStatusHistoryPage, controller)];
    NSMenuItem *record = PBMenuItem(@"记录剪贴板", @"record.circle", PBStatusHistoryToggle, controller);
    record.state = controller.recording ? NSControlStateValueOn : NSControlStateValueOff;
    [menu addItem:record];
}

static void PBFillPlaces(PBStatusController *controller) {
    // Opening this menu leaves the app in front as it is.
    NSRunningApplication *app = NSWorkspace.sharedWorkspace.frontmostApplication;
    BOOL other = app.bundleIdentifier.length && app.processIdentifier != getpid();
    controller.placeItem.hidden = !other;
    controller.menuApp = other ? app.bundleIdentifier : nil;
    controller.menuAppName = other ? (app.localizedName ?: app.bundleIdentifier) : nil;
    if (!other) return;
    controller.placeItem.title = [NSString stringWithFormat:@"在「%@」中弹出", controller.menuAppName];
    NSNumber *below = controller.places[controller.menuApp];
    NSInteger chosen = !below ? PBStatusPlaceAuto : below.boolValue ? PBStatusPlaceBelow : PBStatusPlaceAbove;
    for (NSMenuItem *item in controller.placeItem.submenu.itemArray) {
        item.state = item.tag == chosen ? NSControlStateValueOn : NSControlStateValueOff;
    }
}

static NSMenuItem *PBSubmenu(NSString *title, NSString *symbol) {
    NSMenuItem *item = [[NSMenuItem alloc] initWithTitle:title action:nil keyEquivalent:@""];
    item.image = PBMenuSymbol(symbol);
    item.submenu = [[NSMenu alloc] initWithTitle:title];
    return item;
}

void *pb_status_create(void *ns_view, void (*wake)(void *), void *context) {
    @autoreleasepool {
        NSWindow *window = ((__bridge NSView *)ns_view).window;
        if (!window) return NULL;
        PBStatusController *controller = [PBStatusController new];
        controller.window = window;
        controller.wake = wake;
        controller.context = context;
        NSStatusItem *item = [NSStatusBar.systemStatusBar statusItemWithLength:NSSquareStatusItemLength];
        NSStatusBarButton *button = item.button;
        if (!button) {
            if (item) [NSStatusBar.systemStatusBar removeStatusItem:item];
            return NULL;
        }
        controller.item = item;
        button.image = PBStatusImage();
        button.imagePosition = NSImageOnly;
        button.toolTip = @"拾字";
        [button setAccessibilityLabel:@"拾字"];
        NSMenu *menu = [[NSMenu alloc] initWithTitle:@"拾字"];
        [menu addItem:PBMenuItem(@"打开拾字", @"macwindow", PBStatusOpen, controller)];
        NSMenuItem *settings = PBMenuItem(@"设置…", @"gearshape", PBStatusSettings, controller);
        settings.keyEquivalent = @",";
        [menu addItem:settings];
        [menu addItem:NSMenuItem.separatorItem];
        controller.historyItem = PBSubmenu(@"剪贴板历史", @"doc.on.clipboard");
        [menu addItem:controller.historyItem];
        controller.placeItem = PBSubmenu(@"弹出位置", @"arrow.up.and.down");
        [controller.placeItem.submenu addItem:PBMenuItem(@"自动", nil, PBStatusPlaceAuto, controller)];
        [controller.placeItem.submenu addItem:PBMenuItem(@"选区上方", nil, PBStatusPlaceAbove, controller)];
        [controller.placeItem.submenu addItem:PBMenuItem(@"选区下方", nil, PBStatusPlaceBelow, controller)];
        [menu addItem:controller.placeItem];
        [menu addItem:NSMenuItem.separatorItem];
        controller.modeItem = PBMenuItem(@"仅在菜单栏显示", @"menubar.rectangle",
                                         PBStatusToggleMode, controller);
        [menu addItem:controller.modeItem];
        [menu addItem:NSMenuItem.separatorItem];
        [menu addItem:PBMenuItem(@"退出拾字", @"power", PBStatusQuit, controller)];
        menu.delegate = controller;
        item.menu = menu;
        // Let the system remember the item's place if the person ⌘-drags it.
        item.autosaveName = @"PopBarStatusItem";
        controller.createdAt = NSProcessInfo.processInfo.systemUptime;
        // With no Dock icon, activating PopBar from Finder, Spotlight or the
        // app switcher must bring the hidden main window back. The status menu
        // itself opens its own menu, so it is skipped while it is tracking.
        __weak PBStatusController *weakController = controller;
        controller.activationObserver =
            [NSNotificationCenter.defaultCenter
                addObserverForName:NSApplicationDidBecomeActiveNotification
                            object:nil
                             queue:NSOperationQueue.mainQueue
                        usingBlock:^(NSNotification *note) {
                            (void)note;
                            PBStatusController *strong = weakController;
                            if (!strong || strong.menuOpen) return;
                            if (NSProcessInfo.processInfo.systemUptime -
                                    strong.createdAt < 2.0) {
                                return;
                            }
                            NSWindow *main = strong.window;
                            if (!main) return;
                            // winit has no reopen handler, so a click on the Dock
                            // icon must restore a window the person minimized.
                            if (main.miniaturized) {
                                [main deminiaturize:nil];
                                [main makeKeyAndOrderFront:nil];
                                return;
                            }
                            // Already showing: a Dock-icon click in regular mode.
                            if (main.alphaValue > 0.5 && !main.ignoresMouseEvents &&
                                main.visible) {
                                return;
                            }
                            strong.command = PBStatusOpen;
                            if (strong.wake) strong.wake(strong.context);
                        }];
        PBInstallReopenHandler(controller);
        return (__bridge_retained void *)controller;
    }
}

void pb_status_destroy(void *handle) {
    @autoreleasepool {
        PBStatusController *controller = (__bridge_transfer PBStatusController *)handle;
        if (controller.activationObserver) {
            [NSNotificationCenter.defaultCenter removeObserver:controller.activationObserver];
        }
        if (NSApp.delegate) {
            objc_setAssociatedObject(NSApp.delegate, &PBStatusControllerKey, nil,
                                     OBJC_ASSOCIATION_RETAIN_NONATOMIC);
        }
        if (controller.item) [NSStatusBar.systemStatusBar removeStatusItem:controller.item];
    }
}

uint32_t pb_status_set_mode(void *handle, uint32_t only) {
    @autoreleasepool {
        PBStatusController *controller = (__bridge PBStatusController *)handle;
        if (!controller.item || !controller.window) return 0;
        // The item usually is visible already; making it visible explicitly
        // keeps the mode switch from failing while the menu bar is settling.
        if (only) controller.item.visible = YES;
        NSApplicationActivationPolicy policy = only ? NSApplicationActivationPolicyAccessory
                                                     : NSApplicationActivationPolicyRegular;
        if (NSApp.activationPolicy != policy && ![NSApp setActivationPolicy:policy]) return 0;
        controller.modeItem.state = only ? NSControlStateValueOn : NSControlStateValueOff;
        [controller.window standardWindowButton:NSWindowMiniaturizeButton].enabled = !only;
        return 1;
    }
}

int32_t pb_status_take_command(void *handle) {
    PBStatusController *controller = (__bridge PBStatusController *)handle;
    int32_t command = controller.command;
    controller.command = 0;
    return command;
}

void pb_status_set_history(void *handle, uint32_t recording, const char *note,
                           const PBHistoryItem *items, size_t count) {
    @autoreleasepool {
        PBStatusController *controller = (__bridge PBStatusController *)handle;
        NSMutableArray *entries = [NSMutableArray arrayWithCapacity:count];
        for (size_t i = 0; i < count; ++i) {
            NSString *title = @(items[i].title), *detail = @(items[i].detail);
            if (title && detail) [entries addObject:@[@(items[i].number), title, detail]];
        }
        controller.history = entries;
        controller.historyNote = @(note);
        controller.recording = recording != 0;
    }
}

void pb_status_set_places(void *handle, const PBPlaceRule *rules, size_t count) {
    @autoreleasepool {
        PBStatusController *controller = (__bridge PBStatusController *)handle;
        NSMutableDictionary *places = [NSMutableDictionary dictionaryWithCapacity:count];
        for (size_t i = 0; i < count; ++i) {
            NSString *app = @(rules[i].app);
            if (app) places[app] = @(rules[i].below != 0);
        }
        controller.places = places;
    }
}

uint32_t pb_status_place_app(void *handle, char *app, size_t app_size, char *name, size_t name_size) {
    @autoreleasepool {
        PBStatusController *controller = (__bridge PBStatusController *)handle;
        return controller.placeApp && controller.placeAppName &&
            [controller.placeApp getCString:app maxLength:app_size encoding:NSUTF8StringEncoding] &&
            [controller.placeAppName getCString:name maxLength:name_size encoding:NSUTF8StringEncoding];
    }
}

void pb_status_prepare_hidden_start(void *handle) {
    @autoreleasepool {
        PBStatusController *controller = (__bridge PBStatusController *)handle;
        // eframe orders the root window forward after the first painted frame.
        // Keep it transparent and click-through until the user opens it.
        controller.window.alphaValue = 0;
        controller.window.ignoresMouseEvents = YES;
    }
}

void pb_status_open_window(void *handle) {
    @autoreleasepool {
        PBStatusController *controller = (__bridge PBStatusController *)handle;
        NSWindow *window = controller.window;
        if (!window) return;
        BOOL reduceMotion =
            NSWorkspace.sharedWorkspace.accessibilityDisplayShouldReduceMotion;
        BOOL fadeIn = !reduceMotion && window.alphaValue < 0.999;
        window.alphaValue = fadeIn ? 0.0 : 1.0;
        window.ignoresMouseEvents = NO;
        if (window.miniaturized) [window deminiaturize:nil];
        [window makeKeyAndOrderFront:nil];
        if (fadeIn) {
            [NSAnimationContext runAnimationGroup:^(NSAnimationContext *context) {
                context.duration = 0.18;
                context.timingFunction =
                    [CAMediaTimingFunction functionWithName:kCAMediaTimingFunctionEaseOut];
                window.animator.alphaValue = 1.0;
            } completionHandler:^{
                window.alphaValue = 1.0;
            }];
        }
        // Activating only here, in response to the user's status menu command,
        // avoids stealing focus from an app during text selection.
        if (@available(macOS 14.0, *)) {
            [NSApp activate];
        } else {
            [NSApp activateIgnoringOtherApps:YES];
        }
    }
}

void pb_restore_regular_activation(void) {
    @autoreleasepool { [NSApp setActivationPolicy:NSApplicationActivationPolicyRegular]; }
}
