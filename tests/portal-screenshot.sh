#!/usr/bin/env bash
# Run inside a private D-Bus session with a headless Wayland display. Exercise
# the real automatic capture path, but never read or produce screen pixels.
set -euo pipefail
# With two arguments, start a private test desktop and run each synthetic case
# on a private bus. Otherwise the caller already supplied that environment.
if [ "$#" = 2 ]; then
    bin=$1 portal=$2
    work=$(mktemp -d)
    export XDG_RUNTIME_DIR=$work/run XDG_CONFIG_HOME=$work/config XDG_STATE_HOME=$work/state XDG_DATA_HOME=$work/data HOME=$work/home
    mkdir -m 700 "$XDG_RUNTIME_DIR" "$HOME"
    printf 'output HEADLESS-1 resolution 300x200\nseat seat0 fallback true\n' > "$work/sway.conf"
    WLR_BACKENDS=headless WLR_RENDERER=pixman WLR_LIBINPUT_NO_DEVICES=1 sway -c "$work/sway.conf" > "$work/sway.log" 2>&1 &
    compositor=$!
    trap 'kill "$compositor" 2>/dev/null || true; rm -rf "$work"' EXIT
    unset WAYLAND_DISPLAY
    for _ in $(seq 100); do
        for sock in "$XDG_RUNTIME_DIR"/wayland-*; do
            if [ -S "$sock" ]; then export WAYLAND_DISPLAY=${sock##*/}; break 2; fi
        done
        sleep 0.05
    done
    test -n "${WAYLAND_DISPLAY:-}" || { cat "$work/sway.log"; exit 1; }
    for response in absent 1 2; do
        dbus-run-session -- bash "$0" "$bin" "$portal" "$work/$response" "$response"
    done
    exit 0
fi
bin=$1 portal=$2 work=$3 response=$4
mkdir -p "$work/bin"
for tool in gnome-screenshot grim; do
    printf '#!/bin/sh\ntouch "%s/fallback"\nexit 1\n' "$work" > "$work/bin/$tool"
    chmod +x "$work/bin/$tool"
done
export PATH="$work/bin:$PATH" XDG_CURRENT_DESKTOP=GNOME
if [ "$response" != absent ]; then export FAKE_PORTAL_SCREENSHOT="$response"; else unset FAKE_PORTAL_SCREENSHOT; fi
"$portal" > "$work/portal.log" 2>&1 &
pid=$!
trap 'kill "$pid" 2>/dev/null || true' EXIT
for _ in $(seq 100); do grep -q 'fake portal ready' "$work/portal.log" && break; sleep 0.05; done
grep -q 'fake portal ready' "$work/portal.log"

rc=0
timeout 10 "$bin" -v -r 64x48+0+0 --no-copy -o "$work/out.png" > "$work/capture.log" 2>&1 || rc=$?
case "$response" in
    absent) test "$rc" = 2 && test -e "$work/fallback" || { cat "$work/capture.log"; exit 1; } ;;
    1|2)
        grep -q "portal: screenshot response $response" "$work/portal.log"
        test "$rc" = "$response" && test ! -e "$work/fallback" || { cat "$work/capture.log"; exit 1; }
        ;;
    *) exit 1 ;;
esac
test ! -e "$work/out.png"
