#!/bin/bash
# Build once and start a separate disposable desktop for each profile.
set -euo pipefail
cd "$(dirname "$0")/../.."
image=mensor-arch-desktops:local
profile=${1:-}
case "$profile" in
    build)
        cargo build --locked --profile harness -p desktop-harness
        target=$(cargo metadata --locked --no-deps --format-version 1 | jq -r .target_directory)
        tar -cf - docker/arch/{session.sh,sway.conf} docker/{app,exec}.py linux/{accessibility,wayland}.py \
            -C "$target/harness" desktop-harness -C "$PWD/docker/arch" Dockerfile |
            docker build -t "$image" -
        exit ;;
    xfce|mate|gnome|sway|xfce-web) ;;
    *) echo "Usage: $0 build|xfce|mate|gnome|sway|xfce-web" >&2; exit 2 ;;
esac
name=desktop-arch-$profile
network=none
if [[ $profile == xfce-web ]]; then
    gateway=arch-net-xfce
    if ! docker inspect --type container "$gateway" >/dev/null 2>&1; then
        docker run -d --name "$gateway" --label mensor.arch=xfce --network bridge \
            --user 0:0 --cap-drop ALL --cap-add NET_ADMIN --cap-add SETPCAP --cap-add SETUID \
            --cap-add SETGID --security-opt no-new-privileges --read-only \
            --tmpfs /run:rw,mode=755,size=4m --dns 1.1.1.1 --dns 8.8.8.8 --dns-search . \
            --sysctl net.ipv6.conf.all.disable_ipv6=1 --entrypoint /bin/bash "$image" \
            -c "$(cat docker/arch/internet.sh)" >/dev/null
    fi
    [[ $(docker inspect -f '{{index .Config.Labels "mensor.arch"}}' "$gateway") == xfce ]]
    docker start "$gateway" >/dev/null
    for _ in {1..50}; do
        if docker exec "$gateway" grep -qx 'sleep' /proc/1/comm; then break; fi
        sleep .1
    done
    docker exec "$gateway" grep -qx 'sleep' /proc/1/comm
    network=container:$gateway
fi
id=$(docker run -d --rm --name "$name" --label "mensor.arch=${profile%-web}" --init \
    --network "$network" --cap-drop ALL --security-opt no-new-privileges --read-only \
    --tmpfs /tmp:rw,mode=1777,size=384m --tmpfs /home/lab:rw,uid=1000,gid=1000,mode=700,size=512m \
    --shm-size=256m --pids-limit 512 --memory 2g --cpus 2 "$image" "${profile%-web}")
for _ in {1..100}; do
    if docker exec "$id" test -s /tmp/desktop.json 2>/dev/null; then
        echo "$id"
        exit 0
    fi
    sleep .15
done
docker logs --tail 15 "$id" >&2
exit 1
