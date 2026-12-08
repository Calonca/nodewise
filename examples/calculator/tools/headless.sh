#!/usr/bin/env bash
# Runs the desktop build in a private headless weston (its own socket, DISPLAY unset, so nothing
# opens on the user's screen) and saves a screenshot of it. Needs weston and weston-screenshooter.
#   tools/headless.sh OUT.png [ENV=VALUE...]
# CALC_WINDOW=WxH (default 760x540) is the window size, and weston's. WAIT=SECONDS (default 5) is
# how long the app runs before the screenshot. CALC_SCRIPT=... replays keypad presses at start
# (see crates/calc-app/src/script.rs). APP_LOG=FILE keeps the app's log, KEEP=1 the run's folder.
set -euo pipefail
cd "$(dirname "$0")/.."
root="$PWD"
out=$(realpath -m "$1"); shift
# What tools/desktop.sh builds.
bin="${CARGO_TARGET_DIR:-$root/target}/fast/calc"
[ -x "$bin" ] || { echo "build it first: tools/desktop.sh" >&2; exit 1; }
export XDG_RUNTIME_DIR=${XDG_RUNTIME_DIR:-/run/user/$(id -u)}
socket=calc-test-$$
shots="$root/target/headless-shot-$$"
size=760x540
for kv in "$@"; do case $kv in CALC_WINDOW=*) size=${kv#*=};; esac; done
width=${size%x*}; height=${size#*x}
mkdir -p "$shots/data" "$(dirname "$out")"

env -u WAYLAND_DISPLAY -u DISPLAY weston --backend=headless --renderer=gl --width="$width" --height="$height" \
  --socket="$socket" --debug --idle-time=0 --no-config --shell=kiosk > "$shots/weston.log" 2>&1 &
weston_pid=$!
app_pid=
cleanup() {
  [ -z "$app_pid" ] || kill "$app_pid" 2>/dev/null || true
  kill "$weston_pid" 2>/dev/null || true
  wait 2>/dev/null || true
  [ -z "${KEEP:-}" ] && rm -rf "$shots" || echo "kept $shots" >&2
}
trap cleanup EXIT
for _ in $(seq 1 50); do [ -S "$XDG_RUNTIME_DIR/$socket" ] && break; sleep 0.2; done
[ -S "$XDG_RUNTIME_DIR/$socket" ] || { echo "weston did not start" >&2; cat "$shots/weston.log" >&2; exit 1; }

extra=("CALC_WINDOW=$size" "$@")
env WAYLAND_DISPLAY="$socket" GDK_BACKEND=wayland DISPLAY= XDG_DATA_HOME="$shots/data" \
  DBUS_SESSION_BUS_ADDRESS=unix:path=/nonexistent/calc-bus "${extra[@]}" \
  timeout $((${WAIT:-5} + 9)) "$bin" > "$shots/app.log" 2>&1 &
app_pid=$!
sleep "${WAIT:-5}"
(cd "$shots" && WAYLAND_DISPLAY=$socket weston-screenshooter > /dev/null 2>&1)
[ -z "${APP_LOG:-}" ] || cp "$shots/app.log" "$APP_LOG"
shot=$(ls "$shots"/wayland-screenshot-*.png 2>/dev/null | head -1 || true)
if [ -z "$shot" ]; then
  echo "no screenshot was taken" >&2
  echo "--- app log" >&2; cat "$shots/app.log" >&2
  echo "--- weston log" >&2; tail -20 "$shots/weston.log" >&2
  exit 1
fi
mv "$shot" "$out"
echo "$out"
