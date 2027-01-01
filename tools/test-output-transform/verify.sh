#!/bin/sh
set -eu

die() { printf '%s\n' "$*" >&2; exit 2; }
usage='Usage: sh verify.sh [--xvfb-dir DIR] /path/to/screenshot'
script_dir=$(CDPATH= cd -- "$(dirname -- "$0")" && pwd)
xvfb_dir=
if [ "${1:-}" = --xvfb-dir ]; then
    [ "$#" -ge 3 ] && [ -d "$2" ] || die "$usage"
    xvfb_dir=$2
    shift 2
fi
[ "$#" -eq 1 ] || die "$usage"

export PATH=/usr/local/bin:/usr/bin:/bin
[ "$(uname -s)" = Linux ] || die 'This test requires Linux.'
for tool in bwrap uv python3 niri grim xdotool magick import cc pkg-config wayland-scanner; do
    command -v "$tool" >/dev/null || die "Missing dependency: $tool (no automatic installation)."
done
python=$(command -v python3)
if [ -n "$xvfb_dir" ]; then
    xvfb=$xvfb_dir/Xvfb
    [ -x "$xvfb" ] || xvfb=$xvfb_dir/usr/bin/Xvfb
    [ -f "$xvfb" ] && [ -x "$xvfb" ] || die "No executable Xvfb in $xvfb_dir or its usr/bin."
else
    xvfb=$(command -v Xvfb) || die 'Missing Xvfb: use --xvfb-dir to point at an existing copy.'
fi
[ -f "$1" ] && [ -x "$1" ] || die "Not an executable file: $1"
binary=$(realpath -- "$1")
xvfb=$(realpath -- "$xvfb")

umask 077
tmp=/tmp
if [ -d /tmp/opencode ] && [ -w /tmp/opencode ]; then
    tmp=/tmp/opencode
fi
results=$(mktemp -d "$tmp/screenshot-output-transform.XXXXXX")
printf 'Test artifacts: %s\n' "$results"

# Only the sandbox can launch the compositor, X11 clients, or screenshot.
# The host display and session sockets are not mounted or inherited.
exec bwrap --unshare-net --unshare-pid --unshare-ipc --die-with-parent --new-session \
    --ro-bind /usr /usr --ro-bind-try /lib /lib --ro-bind-try /lib64 /lib64 \
    --ro-bind-try /bin /bin --ro-bind-try /etc/fonts /etc/fonts \
    --ro-bind-try /etc/ld.so.cache /etc/ld.so.cache \
    --proc /proc --dev /dev --tmpfs /dev/shm --tmpfs /run --tmpfs /tmp --dir /tmp/.X11-unix \
    --ro-bind "$script_dir/verify.py" /test-input/verify.py \
    --ro-bind "$script_dir/page.c" /test-input/page.c \
    --ro-bind "$script_dir/niri.kdl" /test-input/niri.kdl \
    --ro-bind "$binary" /test-input/screenshot --ro-bind "$xvfb" /test-input/Xvfb \
    --bind "$results" /test-results --chdir /test-results --clearenv \
    --setenv PATH "$PATH" --setenv HOME /tmp/home --setenv XDG_RUNTIME_DIR /tmp/runtime \
    --setenv XDG_CONFIG_HOME /tmp/config --setenv XDG_DATA_HOME /tmp/data \
    --setenv XDG_CACHE_HOME /tmp/cache --setenv TMPDIR /tmp \
    --setenv DBUS_SESSION_BUS_ADDRESS unix:path=/tmp/runtime/no-dbus \
    --setenv LIBGL_ALWAYS_SOFTWARE 1 --setenv XDG_SESSION_TYPE x11 \
    uv run --no-project --no-config --offline --no-cache --no-python-downloads \
    --no-managed-python --python "$python" -- "$python" -u /test-input/verify.py </dev/null
