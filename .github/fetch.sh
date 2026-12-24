#!/usr/bin/env bash
# fetch.sh SHA256 URL: downloads a tool CI pins, checks it, unpacks it into
# $RUNNER_TEMP/tools and puts its folder on the job's PATH.
set -euo pipefail
archive="$RUNNER_TEMP/archive" tools="$RUNNER_TEMP/tools"
curl -fsSL --retry 3 -o "$archive" "$2"
echo "$1  $archive" | sha256sum --check --quiet
mkdir -p "$tools"
case $2 in
  *.deb) dpkg -x "$archive" "$tools" ;;
  *.zip) unzip -q "$archive" -d "$tools" ;;
  *) tar -xf "$archive" -C "$tools" ;;
esac
printf '%s\n' "$tools"/* >> "$GITHUB_PATH"
