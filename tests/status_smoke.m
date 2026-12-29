// The menu of the status item, built and clicked without putting anything in the menu bar.
#include "../src/status_item.m"

#define CHECK(...) do { if (!(__VA_ARGS__)) { fprintf(stderr, "status_smoke:%d: %s\n", __LINE__, #__VA_ARGS__); return 1; } } while (0)

static int woken;
static void wake(void *context) { (void)context; ++woken; }

int main(void) {
    @autoreleasepool {
        PBStatusController *controller = [PBStatusController new];
        controller.wake = wake;
        controller.historyItem = PBSubmenu(@"剪贴板历史", nil);
        controller.placeItem = PBSubmenu(@"弹出位置", nil);
        for (NSInteger tag = PBStatusPlaceAuto; tag <= PBStatusPlaceBelow; ++tag) {
            [controller.placeItem.submenu addItem:PBMenuItem(@"x", nil, tag, controller)];
        }
        void *handle = (__bridge void *)controller;
        NSMenu *menu = controller.historyItem.submenu;

        // Empty and off: words that cannot be chosen, the page and the switch.
        pb_status_set_history(handle, 0, "", NULL, 0);
        PBFillHistory(controller);
        CHECK(menu.numberOfItems == 4 && !menu.itemArray[0].enabled);
        CHECK([menu.itemArray[0].title isEqualToString:@"没有开启记录"]);
        CHECK(menu.itemArray[3].state == NSControlStateValueOff);

        // An item is known by its number, not by its place.
        PBHistoryItem items[] = {{7, "第一条", "第一条\n全文"}, {3, "-", "-"}, {900000, "长", "长"}};
        pb_status_set_history(handle, 1, "", items, 3);
        CHECK(menu.numberOfItems == 4);  // nothing moves before the menu opens again
        PBFillHistory(controller);
        PBFillHistory(controller);
        CHECK(menu.numberOfItems == 6 && menu.itemArray[5].state == NSControlStateValueOn);
        CHECK([menu.itemArray[0].toolTip isEqualToString:@"第一条\n全文"]);
        CHECK(!menu.itemArray[1].separatorItem && [menu.itemArray[1].title isEqualToString:@"-"]);
        [controller selectItem:menu.itemArray[2]];
        CHECK(woken == 1 && pb_status_take_command(handle) == 1000 + 900000);
        CHECK(pb_status_take_command(handle) == 0);
        pb_status_set_history(handle, 1, "说明", items, 3);
        PBFillHistory(controller);
        CHECK(menu.numberOfItems == 7 && [menu.itemArray[3].title isEqualToString:@"说明"]);

        // The app is the one the menu was opened over, even if another comes to the front.
        char app[64], name[64];
        CHECK(!pb_status_place_app(handle, app, sizeof app, name, sizeof name));
        controller.menuApp = @"com.example.chat";
        controller.menuAppName = @"聊天";
        [controller selectItem:controller.placeItem.submenu.itemArray[2]];
        controller.menuApp = @"com.example.other";
        CHECK(pb_status_take_command(handle) == PBStatusPlaceBelow);
        CHECK(pb_status_place_app(handle, app, sizeof app, name, sizeof name));
        CHECK(strcmp(app, "com.example.chat") == 0 && strcmp(name, "聊天") == 0);
        CHECK(!pb_status_place_app(handle, app, 4, name, sizeof name));

        // The tick follows the choice for the app in front.
        NSString *front = NSWorkspace.sharedWorkspace.frontmostApplication.bundleIdentifier;
        if (front.length) {
            PBPlaceRule rule = {front.UTF8String, 0};
            for (int choice = 0; choice < 3; ++choice) {
                rule.below = choice == 2;
                pb_status_set_places(handle, &rule, choice ? 1 : 0);
                PBFillPlaces(controller);
                CHECK(!controller.placeItem.hidden && [controller.menuApp isEqualToString:front]);
                for (int i = 0; i < 3; ++i) {
                    BOOL on = controller.placeItem.submenu.itemArray[i].state == NSControlStateValueOn;
                    CHECK(on == (i == choice));
                }
            }
        }
        puts("status ok");
        return 0;
    }
}
