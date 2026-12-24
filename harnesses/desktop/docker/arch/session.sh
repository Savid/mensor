#!/bin/bash
# Private, software-rendered desktop. Never use a host display or bus.
set -euo pipefail
test -f /.dockerenv
cd /opt/lab
if [[ $# == 1 ]]; then
    umask 077
    mkdir -p "$HOME" "$XDG_RUNTIME_DIR" "$XDG_CONFIG_HOME"
    export DBUS_SYSTEM_BUS_ADDRESS=unix:path=/tmp/system-bus
    dbus-daemon --session --address="$DBUS_SYSTEM_BUS_ADDRESS" --fork
    case "$1" in
        xfce|mate)
            export XDG_SESSION_TYPE=x11 GDK_BACKEND=x11
            if [[ $1 == xfce ]]; then export XDG_CURRENT_DESKTOP=XFCE; else export XDG_CURRENT_DESKTOP=MATE; fi
            exec xvfb-run -s '-screen 0 1440x900x24 -nolisten tcp' dbus-run-session -- bash "$0" "$1" session ;;
        gnome|sway)
            export XDG_SESSION_TYPE=wayland GDK_BACKEND=wayland
            if [[ $1 == gnome ]]; then export XDG_CURRENT_DESKTOP=GNOME; else export XDG_CURRENT_DESKTOP=sway; fi
            exec dbus-run-session -- bash "$0" "$1" session ;;
        *) exit 2 ;;
    esac
fi
export XDG_SESSION_DESKTOP=$XDG_CURRENT_DESKTOP
gdbus call --session --dest org.a11y.Bus --object-path /org/a11y/bus --method org.a11y.Bus.GetAddress >/dev/null
gdbus call --session --dest org.a11y.Bus --object-path /org/a11y/bus --method org.freedesktop.DBus.Properties.Set \
    org.a11y.Status IsEnabled '<true>' >/dev/null
case "$1" in
    xfce)
        backend=x11
        settings=$XDG_CONFIG_HOME/xfce4/xfconf/xfce-perchannel-xml
        mkdir -p "$settings"
        cp /etc/xdg/xfce4/panel/default.xml "$settings/xfce4-panel.xml"
        xfsettingsd --no-daemon &
        xfwm4 --compositor=off & wm=$!
        xfce4-panel &
        xfdesktop & ;;
    mate)
        backend=x11
        mate-settings-daemon --no-daemon &
        marco --no-composite & wm=$!
        mate-panel &
        caja --no-default-window --force-desktop & ;;
    gnome)
        backend=mutter-test
        export WAYLAND_DISPLAY=wayland-test
        gsettings set org.gnome.desktop.interface cursor-blink false
        gsettings set org.gnome.desktop.session idle-delay 0
        gsettings set org.gnome.desktop.interface enable-animations false
        gsettings set org.gnome.desktop.screensaver lock-enabled false
        pipewire &
        for _ in {1..100}; do
            [[ -S "$XDG_RUNTIME_DIR/pipewire-0" ]] && break
            sleep .05
        done
        test -S "$XDG_RUNTIME_DIR/pipewire-0"
        wireplumber &
        gnome-shell --headless --wayland --no-x11 --virtual-monitor 1440x900 --wayland-display "$WAYLAND_DISPLAY" & wm=$! ;;
    sway)
        backend=sway
        export WLR_BACKENDS=headless WLR_RENDERER=pixman WLR_LIBINPUT_NO_DEVICES=1
        sway -c /opt/lab/docker/arch/sway.conf & wm=$!
        export SWAYSOCK="$XDG_RUNTIME_DIR/sway-ipc.$UID.$wm.sock"
        export WAYLAND_DISPLAY=wayland-1 ;;
    *) exit 2 ;;
esac
if [[ $GDK_BACKEND == wayland ]]; then
    for _ in {1..200}; do
        [[ -S "$XDG_RUNTIME_DIR/$WAYLAND_DISPLAY" ]] && break
        kill -0 "$wm"
        sleep .05
    done
    test -S "$XDG_RUNTIME_DIR/$WAYLAND_DISPLAY"
fi
if [[ $1 == sway ]]; then
    # Keep one virtual keyboard attached so the headless seat retains
    # keyboard focus between commands. No key events are sent here.
    sleep infinity | wtype - &
fi
dbus-update-activation-environment DISPLAY WAYLAND_DISPLAY XDG_CURRENT_DESKTOP XDG_SESSION_TYPE
sleep 1
gnome-text-editor --standalone &
python3 -I docker/exec.py --ready "$backend"
wait "$wm"
