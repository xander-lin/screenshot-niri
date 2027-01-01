/* Send deterministic pointer events to the private nested compositor. */
#include <linux/input-event-codes.h>
#include <stdint.h>
#include <stdio.h>
#include <string.h>
#include <time.h>
#include <wayland-client.h>

/* Request order and signatures from wlr-virtual-pointer-unstable-v1, v1. */
enum { MOTION, MOTION_ABSOLUTE, BUTTON, AXIS, FRAME };
static const struct wl_message pointer_requests[] = {
    {"motion", "uff", NULL}, {"motion_absolute", "uuuuu", NULL},
    {"button", "uuu", NULL}, {"axis", "uuf", NULL}, {"frame", "", NULL},
};
static const struct wl_interface pointer_interface = {
    "zwlr_virtual_pointer_v1", 1, 5, pointer_requests, 0, NULL,
};
static const struct wl_interface *create_types[] = { &wl_seat_interface, &pointer_interface };
static const struct wl_message manager_requests[] = { {"create_virtual_pointer", "?on", create_types} };
static const struct wl_interface manager_interface = {
    "zwlr_virtual_pointer_manager_v1", 1, 1, manager_requests, 0, NULL,
};
static struct wl_proxy *manager;

static void global(void *data, struct wl_registry *registry, uint32_t name,
                   const char *interface, uint32_t version) {
    if (!strcmp(interface, manager_interface.name))
        manager = wl_registry_bind(registry, name, &manager_interface, 1);
}

static void remove_global(void *data, struct wl_registry *registry, uint32_t name) {}
static const struct wl_registry_listener listener = { global, remove_global };

int main(void) {
    struct wl_display *display = wl_display_connect(NULL);
    if (!display) return 1;
    struct wl_registry *registry = wl_display_get_registry(display);
    wl_registry_add_listener(registry, &listener, NULL);
    if (wl_display_roundtrip(display) < 0 || !manager) {
        fputs("Nested compositor did not advertise virtual pointer\n", stderr);
        return 1;
    }
    struct wl_proxy *pointer = wl_proxy_marshal_flags(manager, 0, &pointer_interface, 1, 0, NULL, NULL);
    puts("ready");
    fflush(stdout);
    char command[80];
    while (fgets(command, sizeof command, stdin)) {
        struct timespec now;
        clock_gettime(CLOCK_MONOTONIC, &now);
        uint32_t time = now.tv_sec * 1000u + now.tv_nsec / 1000000u;
        unsigned x, y, width, height, press;
        int scroll;
        if (sscanf(command, "move %u %u %u %u", &x, &y, &width, &height) == 4)
            wl_proxy_marshal_flags(pointer, MOTION_ABSOLUTE, NULL, 1, 0, time, x, y, width, height);
        else if (sscanf(command, "button %u", &press) == 1 && press <= 1)
            wl_proxy_marshal_flags(pointer, BUTTON, NULL, 1, 0, time, BTN_LEFT, press);
        else if (sscanf(command, "wheel %d", &scroll) == 1 && scroll >= -2000 && scroll <= 2000)
            wl_proxy_marshal_flags(pointer, AXIS, NULL, 1, 0, time, WL_POINTER_AXIS_VERTICAL_SCROLL,
                                   wl_fixed_from_int(scroll));
        else
            return 2;
        wl_proxy_marshal_flags(pointer, FRAME, NULL, 1, 0);
        if (wl_display_roundtrip(display) < 0) return 1;
        puts("ok");
        fflush(stdout);
    }
    wl_display_disconnect(display);
}
