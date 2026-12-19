#!/usr/bin/env bash
# Package only the executable and fixture. Never bind a host directory or display.
set -euo pipefail
cd "$(dirname "$0")/.."
mode=${1:-test}
case "$mode" in
    test|wayland|x11) ;;
    *) echo 'usage: docker/run.sh [test|wayland|x11]' >&2; exit 2 ;;
esac
cargo build --locked --profile harness -p desktop-harness
target=$(cargo metadata --locked --no-deps --format-version 1 | jq -r .target_directory)
image=$(tar -cf - docker/*.py docker/start.sh tests/*.py linux/*.py \
    -C "$target/harness" desktop-harness -C "$PWD/docker" Dockerfile | docker build -q -)
flags=(--rm --init --network none --cap-drop ALL --security-opt no-new-privileges
       --read-only --tmpfs '/tmp:rw,mode=1777,size=192m' --shm-size=192m
       --pids-limit 384 --memory 1536m)
if [[ "$mode" == test ]]; then
    exec docker run "${flags[@]}" "$image" sh docker/start.sh test
fi
id=$(docker run -d "${flags[@]}" "$image" sh docker/start.sh "$mode")
trap 'docker stop -t 2 "$id" >/dev/null 2>&1 || true' EXIT
for ((t=0; t<100; t++)); do
    if docker exec "$id" test -s /tmp/desktop.json; then
        printf '%s\n' "$id"
        trap - EXIT
        exit 0
    fi
    sleep .1
done
docker logs --tail 15 "$id" >&2
exit 1
