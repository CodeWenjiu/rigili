#!/usr/bin/env bash
set -euo pipefail

script_dir="$(cd "$(dirname "$0")" && pwd -P)"
root="$(cd "$script_dir/.." && pwd -P)"
target_arg=""

while [ "$#" -gt 0 ]; do
    case "$1" in
        --root)
            root="${2:?missing value for --root}"
            shift 2
            ;;
        --target)
            target_arg="${2:?missing value for --target}"
            shift 2
            ;;
        -h|--help)
            echo "usage: $0 [--root DIR] [--target DIR]" >&2
            exit 2
            ;;
        *)
            echo "unknown argument: $1" >&2
            exit 2
            ;;
    esac
done

root="$(cd "$root" && pwd -P)"
target_dir="${target_arg:-$root/target/profile}"
if [ ! -d "$target_dir" ]; then
    echo "missing profile directory $target_dir" >&2
    exit 1
fi
target_dir="$(cd "$target_dir" && pwd -P)"

raw_dir="$target_dir/raw"
binary="$target_dir/release/rigili"
merged="$target_dir/merged.profdata"
report_dir="$target_dir/report"
perf_data="$target_dir/perf.data"
frame_log="$target_dir/frame.log"

profdata="$(sh "$script_dir/llvm-tool.sh" llvm-profdata)"
cov="$(sh "$script_dir/llvm-tool.sh" llvm-cov)"
for tool in c++filt awk sort; do
    if ! command -v "$tool" >/dev/null 2>&1; then
        echo "missing $tool; enter or reload the dev shell first" >&2
        exit 1
    fi
done
if [ ! -x "$binary" ]; then
    echo "missing $binary; run just profile first" >&2
    exit 1
fi
if [ ! -d "$raw_dir" ]; then
    echo "missing $raw_dir; run just profile first" >&2
    exit 1
fi
mapfile -t raws < <(find "$raw_dir" -maxdepth 1 -name '*.profraw' -type f -size +0c | sort)
if [ "${#raws[@]}" -eq 0 ]; then
    echo "no non-empty .profraw files in $raw_dir; run just profile and close the window normally" >&2
    exit 1
fi

rm -rf "$report_dir"
mkdir -p "$report_dir/annotated"
"$profdata" merge -o "$merged" "${raws[@]}"
"$cov" report "$binary" -instr-profile="$merged" > "$report_dir/summary.txt"
"$cov" export "$binary" -instr-profile="$merged" -format=lcov > "$report_dir/coverage.lcov"
"$profdata" show --all-functions --counts "$merged" > "$report_dir/profdata.txt"
touch "$report_dir/functions.tsv" "$report_dir/lines.tsv" "$report_dir/files.tsv"
awk -v root="$root" -v outdir="$report_dir" -f "$script_dir/profile-lcov.awk" "$report_dir/coverage.lcov"

if [ -f "$perf_data" ] && command -v perf >/dev/null 2>&1; then
    perf report --stdio -i "$perf_data" -g none --no-children --sort dso,symbol --percent-limit 0.1 > "$report_dir/perf-symbols.txt" || echo "perf symbols report failed" >&2
    perf report --stdio -i "$perf_data" -g none --no-children --sort comm --percent-limit 0.5 > "$report_dir/perf-threads.txt" || echo "perf thread report failed" >&2
    perf report --stdio -i "$perf_data" --children --sort symbol --percent-limit 0.2 > "$report_dir/perf-children.txt" || echo "perf children report failed" >&2
    perf report --stdio -i "$perf_data" -g none --no-children --sort comm --percent-limit 0.5 2>/dev/null | grep -E '^# (Total Lost Samples|Samples|Event count)' > "$report_dir/perf-summary.txt" || true
    perf report --stdio -i "$perf_data" --header-only 2>/dev/null | grep 'sample duration' >> "$report_dir/perf-summary.txt" || true
    if command -v stackcollapse-perf.pl >/dev/null 2>&1 && command -v flamegraph.pl >/dev/null 2>&1; then
        perf script -i "$perf_data" 2>/dev/null | stackcollapse-perf.pl 2>/dev/null | flamegraph.pl > "$report_dir/flamegraph.svg" || echo "flamegraph generation failed" >&2
    fi
else
    printf 'no perf.data; run just profile to sample time\n' > "$report_dir/perf-summary.txt"
fi

if [ -f "$frame_log" ]; then
    awk '/^fps: / { print $2 }' "$frame_log" > "$report_dir/fps-values.txt"
    if [ -s "$report_dir/fps-values.txt" ]; then
        sort -n "$report_dir/fps-values.txt" -o "$report_dir/fps-values.txt"
        awk '
            { values[NR] = $1; sum += $1 }
            END {
                if (NR == 0) exit
                median = (NR % 2 == 1) ? values[(NR + 1) / 2] : (values[NR / 2] + values[NR / 2 + 1]) / 2
                printf "samples: %d\nmin: %.1f\nmedian: %.1f\nmean: %.1f\nmax: %.1f\n", NR, values[1], median, sum / NR, values[NR]
            }
        ' "$report_dir/fps-values.txt" > "$report_dir/fps-summary.txt"
    else
        printf 'no fps samples; set RIGILI_FRAME_LOG=1 while running the app\n' > "$report_dir/fps-summary.txt"
    fi
else
    printf 'no frame.log; run just profile to collect frame rate\n' > "$report_dir/fps-summary.txt"
fi

tab=$'\t'
{
    printf 'count\tlocation\tfunction\n'
    sort -t "$tab" -k3,3nr "$report_dir/functions.tsv" |
        awk -F '\t' -v OFS='\t' 'NR <= 200 { print $3, $1 ":" $2, $4 }' |
        c++filt |
        sed 's/\[[0-9a-f]*\]//g'
} > "$report_dir/hot-functions.tsv"
{
    printf 'location\tfunction\n'
    awk -F '\t' '$3 + 0 == 0 { print $1 ":" $2 "\t" $4 }' "$report_dir/functions.tsv" |
        c++filt |
        sed 's/\[[0-9a-f]*\]//g' |
        sort
} > "$report_dir/cold-functions.tsv"
{
    printf 'count\tlocation\n'
    awk -F '\t' '$3 + 0 > 0 { print $3 "\t" $1 ":" $2 }' "$report_dir/lines.tsv" |
        sort -t "$tab" -k1,1nr |
        awk 'NR <= 200'
} > "$report_dir/hot-lines.tsv"
{
    printf 'executed_lines\tlines_hit/lines_total\tfile\n'
    sort -t "$tab" -k1,1nr "$report_dir/files.tsv" |
        awk -F '\t' -v OFS='\t' '{ print $1, $2 "/" $3, $4 }'
} > "$report_dir/hot-files.tsv"

if [ -s "$report_dir/hot-files.tsv" ]; then
    awk -F '\t' 'NR > 1 && NR <= 11 { print $3 }' "$report_dir/hot-files.tsv" |
        while IFS= read -r source; do
            [ -f "$source" ] || continue
            name="$(printf '%s' "$source" | sed 's#^/##; s#/#__#g')"
            if "$cov" show "$binary" -instr-profile="$merged" \
                --show-line-counts-or-regions "$source" \
                > "$report_dir/annotated/$name.txt" \
                2> "$report_dir/annotated/$name.err"; then
                [ -s "$report_dir/annotated/$name.err" ] || rm -f "$report_dir/annotated/$name.err"
            else
                rm -f "$report_dir/annotated/$name.txt" "$report_dir/annotated/$name.err"
                echo "skip annotation for $source" >&2
            fi
        done
fi

{
    printf 'generated: %s\n' "$(date -Iseconds)"
    printf 'workspace: %s\n' "$root"
    printf 'binary: %s\n' "$binary"
    printf 'raw profiles: %s\n' "${#raws[@]}"
    if [ -f "$perf_data" ]; then printf 'perf data: yes\n'; else printf 'perf data: no\n'; fi
    if [ -f "$frame_log" ]; then printf 'frame log: yes\n'; else printf 'frame log: no\n'; fi
    rustc -vV
    if git rev-parse --is-inside-work-tree >/dev/null 2>&1; then
        printf 'git: %s\n' "$(git rev-parse HEAD)"
    fi
} > "$report_dir/info.txt"

cp "$script_dir/profile-report-readme.txt" "$report_dir/README.txt"

echo "reports: $report_dir"
echo
sed -n '1,16p' "$report_dir/hot-functions.tsv"
