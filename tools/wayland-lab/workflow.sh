#!/bin/sh
# Example adapter: screenshot returns one action and a path, even with spaces.
result=$(screenshot "$@") || exit $?
action=${result%% *}
image=${result#* }
printf '%s\n' "$result"

case "$action" in
    e) [ -z "${SHOT_EDITOR:-}" ] || exec "$SHOT_EDITOR" "$image" ;;
    p) [ -z "${SHOT_PINNER:-}" ] || exec "$SHOT_PINNER" "$image" ;;
esac
