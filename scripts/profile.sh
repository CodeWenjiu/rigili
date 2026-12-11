#!/usr/bin/env bash
set -euo pipefail

script_dir="$(cd "$(dirname "$0")" && pwd -P)"
root="$(cd "$script_dir/.." && pwd -P)"
target_dir="$root/target/profile"
raw_dir="$target_dir/raw"
binary="$target_dir/release/rigili"
frame_log="$target_dir/frame.log"
perf_data="$target_dir/perf.data"

mkdir -p "$raw_dir" "$target_dir/build"

rm -f "$raw_dir"/*.profraw "$target_dir/merged.profdata" "$perf_data" "$frame_log"
rm -rf "$target_dir/report"

export CARGO_TARGET_DIR="$target_dir"
# RUSTFLAGS 会覆盖 .cargo/config.toml 的 target rustflags，这里保留 mold。
export RUSTFLAGS="${RUSTFLAGS:-} -Cinstrument-coverage -Cdebuginfo=line-tables-only -Clink-arg=-fuse-ld=mold"
# 构建脚本也会被插桩；把它们的计数写到单独目录，避免混入应用报告。
export LLVM_PROFILE_FILE="$target_dir/build/build-%p.profraw"
echo "building instrumented binary (incremental) ..."
cargo build --release -p rigili_app
rm -f "$target_dir"/build/*.profraw

stamp="$(date +%Y%m%d-%H%M%S)"
export LLVM_PROFILE_FILE="$raw_dir/rigili-$stamp-%p.profraw"
export RIGILI_FRAME_LOG=1
printf 'run: %s\n' "$stamp" > "$frame_log"
echo "profile: use the app normally, then close the main window when done."
echo "runtime log: $frame_log"

status=0
if command -v perf >/dev/null 2>&1 && perf stat -e cycles:u true >/dev/null 2>&1; then
    perf record -e cycles:u --user-callchains -g -F 999 -o "$perf_data" -- "$binary" >> "$frame_log" 2>&1 || status=$?
else
    echo "perf sampling unavailable; collecting coverage and frame rate only" >&2
    "$binary" >> "$frame_log" 2>&1 || status=$?
fi

profile="$(find "$raw_dir" -maxdepth 1 -name '*.profraw' -type f -size +0c -print -quit)"
if [ -n "$profile" ]; then
    bash "$script_dir/profile-report.sh"
else
    echo "no coverage profile was written; app exit status: $status; see $frame_log" >&2
fi

exit "$status"
