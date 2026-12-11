Program/profile guide: docs/profiling.md

summary.txt        per-file region/function/line coverage
hot-functions.tsv  most executed functions, with source location
cold-functions.tsv functions with zero executions in workspace crates
hot-lines.tsv      most executed source lines
hot-files.tsv      workspace files by total executed lines
annotated/         line-count annotations for the top 10 hot files
coverage.lcov      raw LCOV data for custom queries
profdata.txt       LLVM profile dump with per-function block counts
info.txt           build, revision and session metadata
perf-symbols.txt   perf self-time by symbol
perf-threads.txt   perf time by thread/frame log
perf-children.txt  perf inclusive time by symbol
perf-summary.txt   perf event counts and sample duration
flamegraph.svg     interactive perf flame graph (when stackcollapse-perf.pl and flamegraph.pl are available)
fps-summary.txt    frame-rate samples: min/median/mean/max
fps-values.txt     raw per-second frame-rate samples
