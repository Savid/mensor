#!/bin/bash
# Builds desktop-harness.app, the helper, into a folder: on a Mac with the Command Line Tools, no
# package manager or network. It is a bundle as macOS 26.1 and later list no bare program among those
# that a person can give access, and has the hardened runtime so that no code is loaded into it.
set -eu
out=${1:?"usage: build.sh OUTPUT_DIRECTORY"}
mkdir -p "$out"
out=$(cd "$out" && pwd)
cd "$(dirname "$0")"
work=$(mktemp -d)
trap 'rm -r "$work"' EXIT
arch=$(uname -m)
flags=(-parse-as-library -target "$arch-apple-macosx14.2" -warnings-as-errors)
xcrun swiftc "${flags[@]}" -D TESTING ./*.swift -o "$work/check"
"$work/check"
app=$work/desktop-harness.app
mkdir -p "$app/Contents/MacOS"
cp Info.plist "$app/Contents/Info.plist"
xcrun swiftc "${flags[@]}" -O ./*.swift -o "$app/Contents/MacOS/desktop-macos"
codesign --force --options runtime --sign "${CODESIGN_IDENTITY:--}" "$app"
codesign --verify --strict "$app"
# Moved in whole, as macOS kills a program whose file was written over.
if [ -e "$out/desktop-harness.app" ]; then mv "$out/desktop-harness.app" "$work/old"; fi
mv "$app" "$out/desktop-harness.app"
