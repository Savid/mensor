#!/bin/sh
set -eu
test -f /.dockerenv
cd /opt/lab
case "$1" in
    test|wayland|x11)
        mkdir -m700 "$HOME" "$XDG_RUNTIME_DIR"
        if [ "$1" = test ]; then
            timeout 120 dbus-run-session -- sh docker/start.sh mutter-test test
            timeout 45 xvfb-run -a -s '-screen 0 1200x720x24 -nolisten tcp -noreset' python3 -I tests/x11_test.py
            exec timeout 60 xvfb-run -a -s '-screen 0 1280x720x24 -nolisten tcp' dbus-run-session -- sh docker/start.sh x11-test test
        elif [ "$1" = wayland ]; then
            exec dbus-run-session -- sh docker/start.sh mutter-test sandbox
        else
            exec xvfb-run -a -s '-screen 0 1280x720x24 -nolisten tcp' dbus-run-session -- sh docker/start.sh x11-test sandbox
        fi ;;
    mutter-test)
        backend=mutter-test
        export GDK_BACKEND=wayland WAYLAND_DISPLAY=wayland-test
        pipewire >/tmp/pipewire.log 2>&1 &
        wireplumber >/tmp/wireplumber.log 2>&1 &
        mutter --headless --wayland --no-x11 --virtual-monitor 1280x720 --wayland-display "$WAYLAND_DISPLAY" >/tmp/mutter.log 2>&1 &
        for _ in $(seq 1 150); do
            if [ -S "$XDG_RUNTIME_DIR/$WAYLAND_DISPLAY" ] && [ -S "$XDG_RUNTIME_DIR/pipewire-0" ]; then break; fi
            sleep .05
        done
        if [ "$2" = test ]; then
            python3 -I tests/accessibility_test.py
            python3 -I tests/hyprland_test.py
            python3 -I tests/targets_test.py
            python3 -I tests/wayland_test.py
        fi ;;
    x11-test)
        backend=x11
        export GDK_BACKEND=x11 XDG_SESSION_TYPE=x11
        openbox >/tmp/openbox.log 2>&1 & ;;
esac
if [ "$2" = test ]; then
    python3 -I docker/app.py >/tmp/app.log 2>&1 &
    exec python3 -I tests/desktop_test.py "$backend"
fi
gnome-text-editor --standalone >/tmp/editor.log 2>&1 &
python3 -I docker/exec.py --ready "$backend"
exec sleep infinity
