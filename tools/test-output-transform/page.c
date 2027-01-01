#define _GNU_SOURCE
#include <errno.h>
#include <fcntl.h>
#include <poll.h>
#include <stdint.h>
#include <stdio.h>
#include <stdlib.h>
#include <string.h>
#include <sys/mman.h>
#include <sys/stat.h>
#include <unistd.h>
#include <wayland-client.h>
#include "xdg-shell-client.h"

static struct wl_compositor *compositor;
static struct wl_shm *shm;
static struct xdg_wm_base *shell;
static struct wl_surface *surface;
static int ready, done, width = 660, height = 480, scroll;
static const uint32_t *artwork;
static int artwork_width, artwork_height;

static void released(void *data, struct wl_buffer *buffer) { wl_buffer_destroy(buffer); }
static const struct wl_buffer_listener buffer_listener = { released };

/* Keep this asymmetric pattern in sync with page_pixel in verify.py. */
static uint32_t page_pixel(unsigned x, unsigned y) {
    if (artwork) {
        if (x >= (unsigned)artwork_width || y >= (unsigned)artwork_height)
            return 0xff101922u;
        return artwork[(size_t)y * artwork_width + x];
    }
    unsigned color = ((y / 7) * 97) ^ ((y / 19) * 27) ^ ((y / 37) * 117);
    unsigned r = 24 + ((color ^ (x / 41 * 19)) % 185);
    unsigned g = 25 + (((color * 3) ^ (x / 53 * 13)) % 185);
    unsigned b = 26 + (((color * 7) ^ (x / 67 * 17)) % 185);
    return 0xff000000u | (r << 16) | (g << 8) | b;
}

static void draw(void) {
    int bytes = width * height * 4;
    int fd = memfd_create("transform-test-page", MFD_CLOEXEC);
    if (fd < 0 || ftruncate(fd, bytes)) { perror("page buffer"); exit(1); }
    uint32_t *pixels = mmap(NULL, bytes, PROT_WRITE, MAP_SHARED, fd, 0);
    if (pixels == MAP_FAILED) { perror("page mmap"); exit(1); }
    for (int y = 0; y < height; y++)
        for (int x = 0; x < width; x++)
            pixels[y * width + x] = page_pixel(x, y + scroll);
    munmap(pixels, bytes);
    struct wl_shm_pool *pool = wl_shm_create_pool(shm, fd, bytes);
    struct wl_buffer *buffer = wl_shm_pool_create_buffer(pool, 0, width, height, width * 4, WL_SHM_FORMAT_XRGB8888);
    close(fd);
    wl_shm_pool_destroy(pool);
    wl_buffer_add_listener(buffer, &buffer_listener, NULL);
    wl_surface_attach(surface, buffer, 0, 0);
    wl_surface_damage(surface, 0, 0, width, height);
    wl_surface_commit(surface);
}

static void configure_surface(void *data, struct xdg_surface *s, uint32_t serial) {
    xdg_surface_ack_configure(s, serial);
    draw();
    if (!ready) { ready = 1; puts("ready"); fflush(stdout); }
}
static const struct xdg_surface_listener surface_listener = { configure_surface };
static void configure_top(void *data, struct xdg_toplevel *top, int32_t w, int32_t h, struct wl_array *states) {
    if (w > 0) width = w;
    if (h > 0) height = h;
}
static void close_top(void *data, struct xdg_toplevel *top) { done = 1; }
static const struct xdg_toplevel_listener top_listener = { .configure = configure_top, .close = close_top };
static void ping(void *data, struct xdg_wm_base *base, uint32_t serial) { xdg_wm_base_pong(base, serial); }
static const struct xdg_wm_base_listener shell_listener = { ping };
static void global(void *data, struct wl_registry *registry, uint32_t name, const char *interface, uint32_t version) {
    if (!strcmp(interface, wl_compositor_interface.name))
        compositor = wl_registry_bind(registry, name, &wl_compositor_interface, 1);
    if (!strcmp(interface, wl_shm_interface.name))
        shm = wl_registry_bind(registry, name, &wl_shm_interface, 1);
    if (!strcmp(interface, xdg_wm_base_interface.name))
        shell = wl_registry_bind(registry, name, &xdg_wm_base_interface, 1);
}
static void remove_global(void *data, struct wl_registry *registry, uint32_t name) {}
static const struct wl_registry_listener registry_listener = { global, remove_global };

int main(int argc, char **argv) {
    const char *app_id = "transform-test-page";
    if (argc != 1) {
        if (argc != 5) {
            fprintf(stderr, "Usage: %s [BGRA_FILE WIDTH HEIGHT APP_ID]\n", argv[0]);
            return 2;
        }
        artwork_width = atoi(argv[2]);
        artwork_height = atoi(argv[3]);
        if (artwork_width < 1 || artwork_width > 16384 || artwork_height < 1 || artwork_height > 16384)
            return 2;
        size_t bytes = (size_t)artwork_width * artwork_height * sizeof(uint32_t);
        int fd = open(argv[1], O_RDONLY);
        struct stat info;
        if (fd < 0 || fstat(fd, &info) || (size_t)info.st_size != bytes) {
            fprintf(stderr, "Invalid artwork buffer: %s\n", argv[1]);
            return 2;
        }
        artwork = mmap(NULL, bytes, PROT_READ, MAP_PRIVATE, fd, 0);
        close(fd);
        if (artwork == MAP_FAILED) { perror("artwork mmap"); return 1; }
        app_id = argv[4];
    }
    struct wl_display *display = wl_display_connect(NULL);
    if (!display) { perror("connect isolated Wayland"); return 1; }
    struct wl_registry *registry = wl_display_get_registry(display);
    wl_registry_add_listener(registry, &registry_listener, NULL);
    if (wl_display_roundtrip(display) < 0 || !compositor || !shm || !shell) return 1;
    xdg_wm_base_add_listener(shell, &shell_listener, NULL);
    surface = wl_compositor_create_surface(compositor);
    struct xdg_surface *xdg = xdg_wm_base_get_xdg_surface(shell, surface);
    xdg_surface_add_listener(xdg, &surface_listener, NULL);
    struct xdg_toplevel *top = xdg_surface_get_toplevel(xdg);
    xdg_toplevel_add_listener(top, &top_listener, NULL);
    xdg_toplevel_set_app_id(top, app_id);
    xdg_toplevel_set_title(top, "Transform test pattern");
    wl_surface_commit(surface);
    struct pollfd fds[] = { { wl_display_get_fd(display), POLLIN }, { STDIN_FILENO, POLLIN } };
    while (!done) {
        if (wl_display_flush(display) < 0 && errno != EAGAIN) return 1;
        if (poll(fds, 2, -1) < 0) { if (errno == EINTR) continue; return 1; }
        if (fds[0].revents && wl_display_dispatch(display) < 0) return 1;
        if (ready && fds[1].revents) {
            char line[80];
            if (!fgets(line, sizeof line, stdin)) break;
            scroll = atoi(line);
            draw();
            if (wl_display_roundtrip(display) < 0) return 1;
            fputs(line, stdout); fflush(stdout);
        }
    }
    wl_display_disconnect(display);
}
