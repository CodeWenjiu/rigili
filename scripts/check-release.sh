#!/usr/bin/env bash
set -euo pipefail

work="$(mktemp -d)"
trap 'rm -r -- "$work"' EXIT
tar -xzf "$1" -C "$work"
flake="path:$work/rigili"
package="$(nix build --no-update-lock-file --no-link --print-out-paths "$flake")"
test -x "$package/bin/rigili"
test -s "$package/share/applications/rigili.desktop"
test -s "$package/share/icons/hicolor/scalable/apps/rigili.svg"
test -s "$package/share/licenses/rigili/LICENSE"
if RIGILI_DATA_DIR="$work/data" "$package/bin/rigili" --file >"$work/start.log" 2>&1; then
  exit 1
fi
grep -q '请提供视频路径' "$work/start.log" || { cat "$work/start.log" >&2; exit 1; }
