#!/bin/sh
# Pin each hand to one specific, already-running container.
set -eu
case ${DESKTOP_CONTAINER:-} in
    ''|*[!0123456789abcdef]*) echo 'set DESKTOP_CONTAINER to the ID from docker/run.sh' >&2; exit 1 ;;
esac
test "${#DESKTOP_CONTAINER}" = 64 || { echo 'DESKTOP_CONTAINER needs the full 64 character ID' >&2; exit 1; }
exec docker exec "$DESKTOP_CONTAINER" python3 -I /opt/lab/docker/exec.py "$@"
