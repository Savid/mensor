#!/bin/bash
# Build on a Mac with the Command Line Tools. No package manager or network required.
set -eu
out=${1:?"usage: build.sh OUTPUT_DIRECTORY"}
mkdir -p "$out"
out=$(cd "$out" && pwd)
cd "$(dirname "$0")"
work=$(mktemp -d)
trap 'rm -r "$work"' EXIT
arch=$(uname -m)
flags=(-parse-as-library -target "$arch-apple-macosx14.0" -warnings-as-errors)
xcrun swiftc "${flags[@]}" -D TESTING ./*.swift -o "$work/check"
"$work/check"
xcrun swiftc "${flags[@]}" -O ./*.swift -o "$work/desktop-macos"
codesign --force --sign "${CODESIGN_IDENTITY:--}" "$work/desktop-macos"
codesign --verify "$work/desktop-macos"
install -m 700 "$work/desktop-macos" "$out/desktop-macos"
