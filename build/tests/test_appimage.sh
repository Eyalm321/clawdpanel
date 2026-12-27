#!/bin/sh
# Starts an AppImage as a user does and waits until the window of the bar is visible.
# Needs a screen (xvfb-run gives one) and xwininfo.
#
#   xvfb-run -a sh build/tests/test_appimage.sh dist/ClawdPanel-x86_64.AppImage
#
# Not on a PC where the bar runs: a second one only reveals the first and ends.

set -eu

APPIMAGE="$(readlink -f "$1")"
SECONDS_TO_START="${SECONDS_TO_START:-60}"

# Own folders, so no settings of this user are read or changed.
DIR="$(mktemp -d)"
mkdir -m 700 "$DIR/home" "$DIR/config" "$DIR/run"
PID=

finish() {
  [ -z "$PID" ] || kill "$PID" 2>/dev/null || true
  [ -z "$PID" ] || wait "$PID" 2>/dev/null || true
  rm -rf "$DIR"
}
trap finish EXIT

fail() {
  echo "FAILED: $1"
  echo "--- output of the AppImage:"
  cat "$DIR/log"
  exit 1
}

chmod +x "$APPIMAGE"
# Unset: with it the runtime unpacks the AppImage instead of mounting it.
unset APPIMAGE_EXTRACT_AND_RUN
# Drawn without OpenGL, which a hidden screen may lack.
HOME="$DIR/home" XDG_CONFIG_HOME="$DIR/config" XDG_RUNTIME_DIR="$DIR/run" \
  SLINT_BACKEND=winit-software "$APPIMAGE" >"$DIR/log" 2>&1 &
PID=$!

i=0
# A window can exist without being shown, so its state counts too.
until xwininfo -name ClawdPanel >"$DIR/window" 2>/dev/null &&
  grep -q "Map State: IsViewable" "$DIR/window"; do
  kill -0 "$PID" 2>/dev/null || fail "it ended before its window was visible"
  i=$((i + 1))
  [ "$i" -le "$SECONDS_TO_START" ] || fail "no visible window after $SECONDS_TO_START s"
  sleep 1
done

# The runtime turns into the program, so this is the program inside the mount.
PROGRAM="$(readlink "/proc/$PID/exe")" || fail "it ended right after its window was visible"
case "$PROGRAM" in
  */.mount_*/usr/bin/clawdpanel) ;;
  *) fail "runs $PROGRAM, not the program in the AppImage" ;;
esac

sleep 5
kill -0 "$PID" 2>/dev/null || fail "it ended within 5 s"

echo "OK: the bar runs from $PROGRAM"
grep -E 'Width|Height|Map State' "$DIR/window"
