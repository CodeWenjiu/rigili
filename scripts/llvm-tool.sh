#!/usr/bin/env sh
set -eu
name="${1:?missing tool name}"
if command -v "$name" >/dev/null 2>&1; then
    command -v "$name"
    exit 0
fi
sysroot="$(rustc --print sysroot)"
host="$(rustc -vV | sed -n 's/^host: //p')"
tool="$sysroot/lib/rustlib/$host/bin/$name"
if [ ! -x "$tool" ]; then
    echo "missing $name; enter or reload the dev shell first" >&2
    exit 1
fi
printf '%s\n' "$tool"
