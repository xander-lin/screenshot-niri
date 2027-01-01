#!/bin/sh
set -eu

tools=$(CDPATH= cd -- "$(dirname -- "$0")/.." && pwd)
binary=$(realpath "$1")
xvfb=$(realpath "$2")
results=$(realpath "$3")
entry=$4
shift 4
assets=$tools
if [ "${1:-}" = --assets ]; then
    assets=$(realpath "$2")
    shift 2
fi

# Never expose the host display, D-Bus, home or network to a replay.
exec bwrap --unshare-net --unshare-pid --unshare-ipc --unshare-uts --hostname niri-lab --die-with-parent --new-session \
    --ro-bind /usr /usr --ro-bind-try /lib /lib --ro-bind-try /lib64 /lib64 \
    --ro-bind-try /bin /bin --ro-bind-try /etc/fonts /etc/fonts \
    --ro-bind-try /etc/ld.so.cache /etc/ld.so.cache \
    --proc /proc --dev /dev --tmpfs /dev/shm --tmpfs /run --tmpfs /tmp --dir /tmp/.X11-unix \
    --ro-bind "$tools" /test-tools --ro-bind "$assets" /test-assets --ro-bind "$binary" /test-bin/screenshot \
    --ro-bind "$xvfb" /test-bin/Xvfb --bind "$results" /test-results --chdir /test-results \
    --clearenv --setenv PATH /usr/local/bin:/usr/bin:/bin --setenv LANG C.UTF-8 \
    --setenv HOME /tmp/home --setenv XDG_RUNTIME_DIR /tmp/runtime \
    --setenv XDG_CONFIG_HOME /tmp/config --setenv XDG_DATA_HOME /tmp/data \
    --setenv XDG_CACHE_HOME /tmp/cache --setenv TMPDIR /tmp \
    --setenv DBUS_SESSION_BUS_ADDRESS unix:path=/tmp/runtime/no-dbus \
    --setenv LIBGL_ALWAYS_SOFTWARE 1 --setenv XDG_SESSION_TYPE x11 \
    /usr/bin/python3 -u "/test-tools/$entry" "$@" </dev/null
