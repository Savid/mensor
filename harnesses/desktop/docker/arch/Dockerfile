FROM archlinux:latest@sha256:41533ff3bb032b592d715e3b9cb77853bb2135778af096eb618cec6e80eac08c
RUN sed -i 's/^#*ParallelDownloads.*/ParallelDownloads = 10/' /etc/pacman.conf && \
    pacman -Syu --needed --noconfirm \
      dbus at-spi2-core python-gobject python-pillow python-xlib gtk4 mesa ttf-dejavu \
      xorg-server-xvfb xorg-xauth xorg-xdpyinfo xterm gnome-text-editor firefox \
      xfce4-session xfce4-panel xfce4-settings xfwm4 xfdesktop thunar xfce4-terminal \
      mate-session-manager mate-panel mate-settings-daemon marco caja mate-terminal mate-themes \
      gnome-shell gnome-backgrounds pipewire pipewire-pulse wireplumber gst-plugin-pipewire \
      gstreamer gst-plugins-base gst-plugins-good \
      sway swaybg foot grim wtype jq xorg-xwayland && \
    rm -rf /var/cache/pacman/pkg/* && useradd -m -u 1000 -s /bin/bash lab
RUN pacman -S --needed --noconfirm pkgconf python-pywayland wlr-protocols && \
    rm -rf /var/cache/pacman/pkg/* && dbus-uuidgen --ensure=/etc/machine-id && \
    dst="$(python3 -c 'import site; print(site.getsitepackages()[0])')/mensor_pointer" && \
    mkdir -p "$dst" && python3 -m pywayland.scanner -o "$dst" -i /usr/share/wayland/wayland.xml \
      /usr/share/wlr-protocols/unstable/wlr-virtual-pointer-unstable-v1.xml
RUN setcap -r /usr/bin/sway
ENV HOME=/home/lab XDG_RUNTIME_DIR=/tmp/xdg GTK_A11Y=atspi GSK_RENDERER=cairo \
    LIBGL_ALWAYS_SOFTWARE=1 XDG_CONFIG_HOME=/home/lab/.config LANG=C.UTF-8
USER 1000:1000
WORKDIR /opt/lab
COPY . .
ENTRYPOINT ["/bin/bash", "docker/arch/session.sh"]
