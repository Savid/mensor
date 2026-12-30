FROM debian:13-slim@sha256:a72b4433de1cf7d6bae0c4cee74d0547f58601a643b3375f070c51600d63b6b2
RUN echo 'deb http://deb.debian.org/debian trixie-backports main' >/etc/apt/sources.list.d/backports.list
RUN apt-get update -qq && DEBIAN_FRONTEND=noninteractive apt-get -y --no-install-recommends install \
    mutter dbus-daemon python3-gi gir1.2-gtk-4.0 gir1.2-gtk-3.0 gir1.2-atspi-2.0 at-spi2-core \
    libgl1-mesa-dri fonts-dejavu-core pipewire wireplumber pipewire-bin \
    gstreamer1.0-pipewire gstreamer1.0-tools gstreamer1.0-plugins-base gstreamer1.0-plugins-good \
    gstreamer1.0-plugins-bad gir1.2-gst-plugins-base-1.0 \
    python3-pil libglib2.0-bin && \
    DEBIAN_FRONTEND=noninteractive apt-get -y --no-install-recommends install -t trixie-backports \
    pipewire pipewire-bin gstreamer1.0-pipewire wireplumber && rm -rf /var/lib/apt/lists/*
RUN apt-get update -qq && DEBIAN_FRONTEND=noninteractive apt-get -y --no-install-recommends install \
    xvfb xauth openbox python3-xlib gnome-text-editor gtk-4-examples && rm -rf /var/lib/apt/lists/*
USER 65534:65534
ENV HOME=/tmp/home XDG_RUNTIME_DIR=/tmp/xdg GTK_A11Y=atspi GSK_RENDERER=cairo LIBGL_ALWAYS_SOFTWARE=1
WORKDIR /tmp

COPY . /opt/lab/
WORKDIR /opt/lab
