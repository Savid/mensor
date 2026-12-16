#!/usr/bin/env bash
# Builds helper/reader.jar (classes.dex) from helper/src, byte for byte the same each time with the same tools: JDK
# 17, and the Android SDK's build-tools 34.0.0 (d8) and android-34 platform. ANDROID_HOME defaults to ~/Android/Sdk.
# With --check, fails if the jar it builds is not the one committed, and leaves that one be.
set -euo pipefail
here="$(cd "$(dirname "$0")" && pwd)"
sdk="${ANDROID_HOME:-$HOME/Android/Sdk}"
tools="$sdk/build-tools/34.0.0"
platform="$sdk/platforms/android-34"
grep -q '^javac 17\.' <<<"$(javac -version 2>&1)" || { echo "needs JDK 17's javac" >&2; exit 1; }
work="$(mktemp -d)"
trap 'rm -rf "$work"' EXIT
mapfile -t sources < <(find "$here/src" -name '*.java')
javac --release 8 -nowarn -Xlint:-options -cp "$platform/android.jar" -d "$work/classes" "${sources[@]}"
mapfile -t classes < <(find "$work/classes" -name '*.class')
"$tools/d8" --release --min-api 30 --lib "$platform/android.jar" --output "$work/reader.jar" "${classes[@]}"
if [[ ${1:-} == --check ]]; then
  cmp "$work/reader.jar" "$here/reader.jar" || { echo "helper/reader.jar is not what helper/src builds" >&2; exit 1; }
  echo "helper/reader.jar is what helper/src builds"
else
  cp "$work/reader.jar" "$here/reader.jar"
  echo "built $here/reader.jar ($(stat -c %s "$here/reader.jar") bytes)"
fi
