#!/usr/bin/env bash
# remeasure.sh <binary> : re-join corpus and installed projects against saved oracle answers (no oracle re-run).
H="$(cd "$(dirname "$0")" && pwd)"; J="${CONFORMANCE_DIR:-$H/../../target/conformance}"; BIN="$1"; L="$(basename "$BIN")"
mkdir -p "$J/tmp/logs/re-$L"
ls "$J"/results/oracle/*__*.install-free.jsonl | xargs -n1 basename | sed 's/.install-free.jsonl$//' | while read -r d; do [ -d "$J/corpus/$d" ] && echo "$d"; done \
 | xargs -P 4 -I{} bash -c 'timeout 300 node "$2/compare.mjs" "$3/corpus/$1" "$4" --reuse-oracle 2>/dev/null | tail -n 1 | cut -c1-300' _ {} "$H" "$J" "$BIN" > "$J/tmp/logs/re-$L/corpus.txt"
tail -n +2 "$J/installed/installed.tsv" | cut -f1 | while read -r d; do [ -d "$J/installed/$d/node_modules" ] && echo "$d"; done \
 | xargs -P 2 -I{} bash -c 'timeout 300 node "$2/compare.mjs" "$3/installed/$1" "$4" --installed --reuse-oracle 2>/dev/null | tail -n 1 | cut -c1-300' _ {} "$H" "$J" "$BIN" > "$J/tmp/logs/re-$L/installed.txt"
wc -l "$J/tmp/logs/re-$L/"*.txt
