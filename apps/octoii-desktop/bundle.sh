#!/bin/sh
set -eu

desktop_dir=$(CDPATH='' cd -- "$(dirname -- "$0")" && pwd)
cd "$desktop_dir/../.."
target_dir="$PWD/target"
bundle="$target_dir/Octoii.app"
contents="$bundle/Contents"

cargo build --locked --target-dir "$target_dir" -p octoii-cli -p octoii-desktop

mkdir -p "$contents/MacOS"
install -m 644 "$desktop_dir/Info.plist" "$contents/Info.plist"
install -m 755 "$target_dir/debug/octoii-desktop" "$contents/MacOS/octoii-desktop"
install -m 755 "$target_dir/debug/octoii" "$contents/MacOS/octoii"
codesign --force --sign - "$contents/MacOS/octoii"
codesign --force --sign - "$bundle"

printf '%s\n' "$bundle"
