#!/usr/bin/env bash
set -euo pipefail
# Called on a synthetic display and a fresh session bus by e2e-x11.sh.
F=$(mktemp -d)
BIN=$(realpath "${BIN:-target/debug/flatshot-rs}")
EX=$(realpath target/debug/examples)
export HOME="$F/home" XDG_CONFIG_HOME="$F/config" XDG_STATE_HOME="$F/state" XDG_DATA_HOME="$F/data" XDG_RUNTIME_DIR="$F/run"
export TMPDIR="$F/tmp" XDG_CACHE_HOME="$F/cache"
mkdir -p "$TMPDIR" "$HOME" "$XDG_RUNTIME_DIR" "$XDG_CONFIG_HOME/flatshot-rs"; chmod 700 "$XDG_RUNTIME_DIR"
unset WAYLAND_DISPLAY SWAYSOCK HYPRLAND_INSTANCE_SIGNATURE
cfg() {
 printf '{"save_to_disk":false,"clipboard":"%s","sound":false,"notify":true,"scan_codes":false,"run_command":"true"}\n' "$1" > "$XDG_CONFIG_HOME/flatshot-rs/config.json"
}
popup() {
 printf '[Event/screenshot]\nAction=%s\n' "$1" > "$XDG_CONFIG_HOME/flatshot-rs.notifyrc"
}
wait_for() { for ((i=0;i<180;i++)); do if "$@"; then return 0; fi; sleep 0.05; done; echo "Timed out: $*" >&2; return 1; }
old_sweep() { touch -d '2 days ago' "$1"; "$BIN" --no-copy -o - -r 64x48+0+0 >/dev/null; }
unlocked() { test -d "$(dirname "$1")" && flock -n "$(dirname "$1")" true; }
noted() { grep -q "$1" "$2"; }
png_seen() { ls "$XDG_RUNTIME_DIR"/flatshot-rs/temporary-captures/*/*.png > /dev/null 2>&1; }
cfg path
popup Popup
FAKE_NOTIFY_CLICK=annotate "$EX/fake_notify" >"$F/notify.log" 2>&1 & daemon=$!
wait_for noted 'server ready' "$F/notify.log"
"$BIN" --tray -v >"$F/tray.log" 2>&1 & tray=$!
cleanup() {
    kill "$tray" "$daemon" 2>/dev/null || true
    if [ "$1" -ne 0 ]; then tail -50 "$F/"*.log >&2; fi
    rm -rf "$F"
}
trap 'cleanup $?' EXIT
wait_for test -S "$XDG_RUNTIME_DIR/flatshot-rs/ipc"
"$BIN" -r 900x700+0+0
wait_for png_seen
p=$(ls "$XDG_RUNTIME_DIR"/flatshot-rs/temporary-captures/*/*.png)
original=$(stat -c %i "$p")
wait_for noted 'clicked annotate' "$F/notify.log"
# The action opens the editor; wait for its window before driving it.
editor_open() { xwininfo -root -tree | grep -q 'Annotate'; }
wait_for editor_open
"$EX/xinject" move 400 300 sleep 200 key b drag 300 250 450 380 sleep 200 key ctrl+s sleep 400 key ctrl+w sleep 300
test "$original" != "$(stat -c %i "$p")" || { echo "Editor did not replace PNG"; exit 1; }
test "$("$EX/xpaste" UTF8_STRING)" = "$p"
id=$(sed -n 's/.*clicked annotate on \([0-9][0-9]*\):.*/\1/p' "$F/notify.log" | head -n1)
gdbus call --session --dest org.freedesktop.Notifications --object-path /org/freedesktop/Notifications --method org.freedesktop.Notifications.CloseNotification "$id"
old_sweep "$p"
test -f "$p"
echo "ok: Annotate → Save replaced the inode; the active clipboard path survived closure and expiry."
cfg image
popup None
"$BIN" -r 64x48+0+0
wait_for unlocked "$p"
old_sweep "$p"
test ! -e "$p"
p=$(ls "$XDG_RUNTIME_DIR"/flatshot-rs/temporary-captures/*/*.png)
wait_for unlocked "$p"
old_sweep "$p"
test ! -e "$p"
echo "ok: replacing the clipboard released the old capture; disabled popup did not retain the next one."
kill "$daemon"; wait "$daemon" || true
"$EX/fake_notify" --fail >"$F/fail.log" 2>&1 & daemon=$!
wait_for noted 'server ready' "$F/fail.log"
popup Popup
"$BIN" -r 64x48+0+0
wait_for png_seen
p=$(ls "$XDG_RUNTIME_DIR"/flatshot-rs/temporary-captures/*/*.png)
wait_for noted 'notification over D-Bus failed' "$F/tray.log"
wait_for unlocked "$p"
old_sweep "$p"
test ! -e "$p"
echo "ok: failed notification send released last capture with the tray still running."
"$BIN" --quit
