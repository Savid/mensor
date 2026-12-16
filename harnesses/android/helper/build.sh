#!/usr/bin/env bash
# Builds helper/reader.jar (classes.dex) from helper/src. Needs a JDK and the Android SDK: build-tools for d8 and
# a platform's android.jar. ANDROID_HOME defaults to ~/Android/Sdk; the newest of each is used.
set -euo pipefail
here="$(cd "$(dirname "$0")" && pwd)"
sdk="${ANDROID_HOME:-$HOME/Android/Sdk}"
tools="$(ls -d "$sdk"/build-tools/* | sort -V | tail -1)"
platform="$(ls -d "$sdk"/platforms/android-* | sort -V | tail -1)"
work="$(mktemp -d)"
trap 'rm -rf "$work"' EXIT
javac --release 8 -nowarn -Xlint:-options -cp "$platform/android.jar" -d "$work/classes" \
  $(find "$here/src" -name '*.java')
"$tools/d8" --release --min-api 30 --lib "$platform/android.jar" --output "$work/reader.jar" \
  $(find "$work/classes" -name '*.class')
cp "$work/reader.jar" "$here/reader.jar"
echo "built $here/reader.jar ($(stat -c %s "$here/reader.jar") bytes) with $(basename "$tools") against $(basename "$platform")"
