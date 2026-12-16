#!/system/bin/sh
# Speed settings for a phone android-harness works, run as root on the phone:
#   setup.sh           animations off, Chrome and Settings compiled with "speed", Wi-Fi low-latency mode
#   setup.sh --boot    the same, and a service.d hook that runs it again after every boot
#   setup.sh --revert  animations back to 1, the two apps' compile reset, low-latency mode off, the hook gone
# It prints what it changed, and nothing when there was nothing to change.
set -u
APPS="com.android.chrome com.android.settings"
SCALES="window_animation_scale transition_animation_scale animator_duration_scale"
HOOK=/data/adb/service.d/android-harness-setup.sh
COPY=/data/adb/android-harness-setup.sh

compiled() {
  s=$(pm art dump "$1" 2>/dev/null | grep -m1 'arm64: \[status=')
  [ -n "$s" ] || s=$(dumpsys package dexopt 2>/dev/null | awk -v p="[$1]" '$1 == p { f = 1; next } f && /^  \[/ { exit } f && /status=/ { print; exit }')
  echo "$s" | sed -n 's/.*status=\([^]]*\)].*/\1/p'
}

scales() {
  for k in $SCALES; do
    v=$(settings get global "$k")
    [ "$v" = "$1" ] || { settings put global "$k" "$1" && echo "$k: $v -> $1"; }
  done
}

case "${1:-}" in
  "" | --boot)
    scales 0
    for p in $APPS; do
      s=$(compiled "$p")
      [ "$s" = speed ] || { cmd package compile -m speed -f "$p" >/dev/null 2>&1 && echo "$p: ${s:-unknown} -> $(compiled "$p")"; }
    done
    # Android neither keeps this across a boot nor reports it, so it is set every run.
    [ "$(settings get global wifi_on)" = 1 ] && cmd wifi force-low-latency-mode enabled >/dev/null 2>&1
    if [ "${1:-}" = --boot ]; then
      # The hook runs a root-only copy, never a file the shell user can change.
      cmp -s "$0" "$COPY" || { cp "$0" "$COPY" && chmod 700 "$COPY" && echo "boot: $COPY copied"; }
      if [ ! -f "$HOOK" ]; then
        # shellcheck disable=SC2016
        printf '#!/system/bin/sh\nuntil [ "$(getprop sys.boot_completed)" = 1 ]; do sleep 5; done\nsh %s >/dev/null 2>&1\n' "$COPY" > "$HOOK" &&
          chmod 700 "$HOOK" && echo "boot: $HOOK runs it after every boot"
      fi
    fi
    ;;
  --revert)
    scales 1
    for p in $APPS; do
      s=$(compiled "$p")
      [ "$s" = speed ] && cmd package compile --reset "$p" >/dev/null 2>&1 && echo "$p: speed -> $(compiled "$p")"
    done
    cmd wifi force-low-latency-mode disabled >/dev/null 2>&1
    [ -f "$HOOK" ] && rm -f "$HOOK" "$COPY" && echo "boot: $HOOK removed"
    ;;
  *)
    echo "usage: setup.sh [--boot | --revert]" >&2
    exit 64
    ;;
esac
exit 0
