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
for tool in bwrap python3 niri grim xdotool magick import cc pkg-config wayland-scanner; do
    command -v "$tool" >/dev/null || die "Missing dependency: $tool (no automatic installation)."
done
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

exec sh "$script_dir/../wayland-lab/sandbox.sh" "$binary" "$xvfb" "$results" test-output-transform/verify.py
