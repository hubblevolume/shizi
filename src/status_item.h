#pragma once
#include <stddef.h>
#include <stdint.h>

// Main thread only. ns_view is the AppKit view for the owned root window.
enum {
    PBStatusOpen = 1, PBStatusSettings, PBStatusToggleMode, PBStatusQuit,
    PBStatusHistoryPage, PBStatusHistoryToggle,
    // Where the bar goes in the app of pb_status_place_app.
    PBStatusPlaceAuto, PBStatusPlaceAbove, PBStatusPlaceBelow,
    PBStatusHistoryItem = 1000,  // plus the item's number
};

typedef struct {
    uint32_t number;
    const char *title;
    const char *detail;
} PBHistoryItem;

typedef struct {
    const char *app;  // bundle identifier
    uint32_t below;
} PBPlaceRule;

void *pb_status_create(void *ns_view, void (*wake)(void *), void *context);
void pb_status_destroy(void *handle);
uint32_t pb_status_set_mode(void *handle, uint32_t only);
int32_t pb_status_take_command(void *handle);
// What the menu shows the next time it opens. Both copy everything.
void pb_status_set_history(void *handle, uint32_t recording, const char *note,
                           const PBHistoryItem *items, size_t count);
void pb_status_set_places(void *handle, const PBPlaceRule *rules, size_t count);
// The app of the last place command. Returns 0 if it does not fit.
uint32_t pb_status_place_app(void *handle, char *app, size_t app_size, char *name, size_t name_size);
void pb_status_prepare_hidden_start(void *handle);
void pb_status_open_window(void *handle);
void pb_restore_regular_activation(void);
