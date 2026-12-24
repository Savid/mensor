#!/system/bin/sh
# shellcheck shell=sh
# Speed settings for a phone android-harness works, run as root on the phone:
#   setup.sh           animations off, Chrome and Settings compiled with "speed", Wi-Fi low-latency mode
#   setup.sh --boot    the same, and a service.d hook that runs it again after every boot
#   setup.sh --revert  animations reset to 1, the two apps reset as installed, low latency off, the hook gone
# It prints what it changed; a step that fails says so on stderr, and it exits 1, or 64 on a bad argument.
set -u
umask 077
APPS="com.android.chrome com.android.settings"
SCALES="window_animation_scale transition_animation_scale animator_duration_scale"
HOOK=${SETUP_HOOK:-/data/adb/service.d/android-harness-setup.sh}
COPY=${SETUP_COPY:-/data/adb/android-harness-setup.sh}
LOG=${COPY%.sh}.log
rc=0

usage() { echo "usage: setup.sh [--boot | --revert]" >&2; exit 64; }
fail() { echo "setup.sh: $*" >&2; rc=1; }

# art PACKAGE: whether ART Service (Android 14 and later) answers for it.
art() { pm art dump "$1" 2>/dev/null | grep -q 'arm64: \[status='; }

compiled() {
  s=$(pm art dump "$1" 2>/dev/null | grep -m1 'arm64: \[status=')
  [ -n "$s" ] || s=$(dumpsys package dexopt 2>/dev/null | awk -v p="[$1]" '$1 == p { f = 1; next } f && /^  \[/ { exit } f && /status=/ { print; exit }')
  echo "$s" | sed -n 's/.*status=\([^]]*\)].*/\1/p'
}

# scales VALUE: the three animation scales at VALUE; unset already reads as 1.
scales() {
  for k in $SCALES; do
    v=$(settings get global "$k")
    case $v in "$1" | "$1.0") continue ;; null) [ "$1" = 1 ] && continue ;; esac
    if settings put global "$k" "$1"; then echo "$k: $v -> $1"; else fail "$k not set"; fi
  done
}

# apps FILTER: the apps compiled with FILTER. apps reset: the apps compiled with speed, reset as installed (on
# Android 14 and later; before it, compiled with speed-profile, the nearest).
apps() {
  for p in $APPS; do
    # Of an app that is not there it says nothing.
    path=$(pm path "$p" 2>&1) || { [ -z "$path" ] || fail "$p not looked up: $path"; continue; }
    s=$(compiled "$p")
    # Unread, it would be compiled again on every run and every boot, which takes minutes.
    [ -n "$s" ] || { fail "$p: compiler filter not read"; continue; }
    if [ "$1" = reset ]; then
      [ "$s" = speed ] || continue
      if art "$p"; then out=$(cmd package compile --reset "$p" 2>&1); else out=$(cmd package compile -m speed-profile -f "$p" 2>&1); fi
    else
      [ "$s" != "$1" ] || continue
      out=$(cmd package compile -m "$1" -f "$p" 2>&1)
    fi
    now=$(compiled "$p")
    # As installed can be speed too.
    case $out in *Success*) [ "$1" = reset ] || [ "$now" = "$1" ] ;; *) false ;; esac || { fail "$p still $s, not $1: $out"; continue; }
    [ "$now" = "$s" ] || echo "$p: $s -> $now"
  done
}

# Android neither keeps this across a boot nor shows it while disconnected, so it is set every run.
wifi() {
  # It exits 0 when it fails too, saying so.
  if out=$(cmd wifi force-low-latency-mode "$1" 2>&1); then
    case $out in *ailed* | *xception*) ;; *) return ;; esac
  fi
  fail "wifi low-latency mode not $1: $out"
}

# loose FILE: whether FILE is missing, or not mode 700.
loose() { [ "$(stat -c %a "$1" 2>/dev/null)" != 700 ]; }

[ $# -le 1 ] || usage
case ${1:-} in "" | --boot | --revert) ;; *) usage ;; esac
[ "$(id -u)" = 0 ] || { echo "setup.sh: run it as root (su -c)" >&2; exit 1; }

case ${1:-} in
  "" | --boot)
    if [ "${1:-}" = --boot ]; then
      { [ -f "$0" ] && [ -r "$0" ]; } || { echo "setup.sh: --boot needs it run from a file" >&2; exit 1; }
      [ -d "${HOOK%/*}" ] || { echo "setup.sh: --boot needs ${HOOK%/*}, from Magisk, KernelSU or APatch" >&2; exit 1; }
    fi
    scales 0
    apps speed
    wifi enabled
    if [ "${1:-}" = --boot ]; then
      # The hook runs a root-only copy, never a file the shell user can change.
      if ! cmp -s "$0" "$COPY" || loose "$COPY"; then
        { cp "$0" "$COPY" && chmod 700 "$COPY"; } || { echo "setup.sh: $COPY not written" >&2; exit 1; }
        echo "boot: $COPY copied"
      fi
      # The log goes through a pipe: a settings or cmd call given a file under /data/adb fails.
      # shellcheck disable=SC2016
      want=$(printf '#!/system/bin/sh\nuntil [ "$(getprop sys.boot_completed)" = 1 ]; do sleep 5; done\nsh %s 2>&1 | cat >%s\n' "$COPY" "$LOG")
      # Magisk skips a hook that is not executable.
      if [ "$(cat "$HOOK" 2>/dev/null)" != "$want" ] || loose "$HOOK"; then
        if printf '%s\n' "$want" >"$HOOK" && chmod 700 "$HOOK"; then
          echo "boot: $HOOK runs it after every boot, logging to $LOG"
        else
          fail "$HOOK not written"
        fi
      fi
    fi
    ;;
  --revert)
    scales 1
    apps reset
    wifi disabled
    if [ -e "$HOOK" ] || [ -e "$COPY" ]; then
      if rm -f "$HOOK" "$COPY" "$LOG"; then echo "boot: $HOOK removed"; else fail "$HOOK not removed"; fi
    fi
    ;;
esac
exit "$rc"
