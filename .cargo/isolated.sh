#!/usr/bin/env bash
# Builds each side alone: mensor's crates without harnesses/, and the harnesses without crates/.
# Each is a copy of the working tree, untracked files included, made outside the repository, with
# the other side's folder gone and the root Cargo.toml naming only its own; git is out of reach of
# the build. Whatever reaches the other side, a dependency or a path built at compile time, fails
# to build. Each side keeps its target dir, at target/isolated/<side>, so a rerun is incremental.
set -euo pipefail

root=$(git rev-parse --show-toplevel)
cd "$root"
target=$(cargo metadata --format-version 1 --no-deps --locked | jq -r .target_directory)
# Every dependency is in the cache before a copy is built offline.
cargo fetch --locked --quiet

outside=$(mktemp -d)
trap 'rm -rf "$outside"' EXIT

for side in crates harnesses; do
  other=$([ "$side" = crates ] && echo harnesses || echo crates)
  copy="$outside/$side"
  echo "isolated: $side, without $other/" >&2
  mkdir -p "$copy"
  # A file deleted but not yet staged is still listed: only those that exist are copied.
  git ls-files -z --cached --others --exclude-standard -- ":!:$other/" \
    | while IFS= read -r -d '' f; do if [ -e "$f" ] || [ -L "$f" ]; then printf '%s\0' "$f"; fi; done \
    | tar --null -T - -cf - | tar -xf - -C "$copy"
  sed -i -e "s|^members *=.*|members = [\"$side/*\"]|" -e '/^default-members *=/d' \
    -e "\\|^[A-Za-z0-9_-]* *= *{.*path *= *\"$other/|d" "$copy/Cargo.toml"
  if grep -n "\"$other/" "$copy/Cargo.toml" >&2; then
    echo "the root Cargo.toml still names $other/: teach .cargo/isolated.sh to drop it" >&2
    exit 1
  fi
  (cd "$copy" && CARGO_TARGET_DIR="$target/isolated/$side" GIT_DIR=/nonexistent GIT_CEILING_DIRECTORIES="$outside" \
    cargo check --workspace --all-targets --all-features --offline --quiet) \
    || { echo "$side/ does not build without $other/" >&2; exit 1; }
done
