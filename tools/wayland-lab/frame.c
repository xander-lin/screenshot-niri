/* Snapshot the actual nested X11 window into the lossless encoder's pipe. */
#include <errno.h>
#include <stdio.h>
#include <stdlib.h>
#include <sys/ipc.h>
#include <sys/shm.h>
#include <unistd.h>
#include <X11/Xlib.h>
#include <X11/Xutil.h>
#include <X11/extensions/XShm.h>

static int write_frame(int fd, const char *pixels, size_t remaining) {
    while (remaining) {
        ssize_t written = write(fd, pixels, remaining);
        if (written < 0 && errno == EINTR) continue;
        if (written <= 0) return -1;
        pixels += written;
        remaining -= written;
    }
    return 0;
}

int main(int argc, char **argv) {
    if (argc != 3) return 2;
    Window window = strtoul(argv[1], NULL, 10);
    int output = atoi(argv[2]);
    Display *display = XOpenDisplay(NULL);
    XWindowAttributes attrs;
    if (!display || !XShmQueryExtension(display) || !XGetWindowAttributes(display, window, &attrs))
        return 1;
    XShmSegmentInfo segment;
    XImage *image = XShmCreateImage(display, attrs.visual, attrs.depth, ZPixmap, NULL,
                                   &segment, attrs.width, attrs.height);
    if (!image || image->width != 3840 || image->height != 2160
        || image->bits_per_pixel != 32 || image->bytes_per_line != image->width * 4
        || image->byte_order != LSBFirst || image->red_mask != 0xff0000
        || image->green_mask != 0x00ff00 || image->blue_mask != 0x0000ff) {
        fputs("Expected a native 3840x2160 BGRX X11 window\n", stderr);
        return 1;
    }
    size_t bytes = (size_t)image->bytes_per_line * image->height;
    segment.shmid = shmget(IPC_PRIVATE, bytes, IPC_CREAT | 0600);
    if (segment.shmid < 0) return 1;
    segment.shmaddr = shmat(segment.shmid, NULL, 0);
    if (segment.shmaddr == (void *)-1) {
        shmctl(segment.shmid, IPC_RMID, NULL);
        return 1;
    }
    image->data = segment.shmaddr;
    segment.readOnly = False;
    Bool attached = XShmAttach(display, &segment);
    XSync(display, False);
    shmctl(segment.shmid, IPC_RMID, NULL);
    if (!attached) return 1;

    int status = 0;
    char command[32];
    while (fgets(command, sizeof command, stdin)) {
        int frames = atoi(command);
        if (frames < 1 || frames > 300 || !XShmGetImage(display, window, image, 0, 0, AllPlanes)) {
            status = 1;
            break;
        }
        for (int i = 0; i < frames; i++) {
            if (write_frame(output, image->data, bytes) < 0) return 1;
        }
        puts("ok");
        fflush(stdout);
    }
    XShmDetach(display, &segment);
    XDestroyImage(image);
    shmdt(segment.shmaddr);
    XCloseDisplay(display);
    close(output);
    return status;
}
