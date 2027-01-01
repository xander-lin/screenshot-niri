#!/bin/sh
set -eu

usage='Usage: sh tools/wayland-lab/demo.sh [--xvfb Xvfb] [--test-only] SCREENSHOT NEW_OUTPUT_DIR'
die() { printf '%s\n' "$*" >&2; exit 2; }
here=$(CDPATH= cd -- "$(dirname -- "$0")" && pwd)
xvfb=
test_only=
while [ "$#" -gt 0 ]; do
    case $1 in
        --xvfb) [ "$#" -ge 2 ] || die "$usage"; xvfb=$2; shift 2 ;;
        --test-only) test_only=--test-only; shift ;;
        --help|-h) printf '%s\n' "$usage"; exit 0 ;;
        *) break ;;
    esac
done
[ "$#" -eq 2 ] || die "$usage"
[ -f "$1" ] && [ -x "$1" ] || die "Not an executable: $1"
if [ -z "$xvfb" ]; then xvfb=$(command -v Xvfb) || die 'Xvfb missing; pass --xvfb PATH.'; fi
[ -f "$xvfb" ] && [ -x "$xvfb" ] || die "Not an executable: $xvfb"
for tool in bwrap python3 niri xdotool cc pkg-config wayland-scanner rsvg-convert magick wl-paste; do
    command -v "$tool" >/dev/null || die "Missing dependency: $tool"
done
if [ -z "$test_only" ]; then
    for tool in ffmpeg ffprobe; do
        command -v "$tool" >/dev/null || die "Missing dependency: $tool"
    done
    pkg-config --exists x11 xext || die 'Recording needs X11 and Xext development files.'
fi
umask 077
mkdir -- "$2" || die "Choose a new output directory: $2"
exec sh "$here/sandbox.sh" "$1" "$xvfb" "$2" wayland-lab/demo.py ${test_only:+"$test_only"}
