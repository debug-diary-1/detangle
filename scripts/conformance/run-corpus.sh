#!/usr/bin/env bash
# run-corpus.sh [detangle-binary] [parallel] : compare.mjs (fresh clone, nothing installed) over every project in $CONFORMANCE_DIR/corpus/.
# A project already present in results/ for this binary is skipped; delete its result file to re-run it.
H="$(cd "$(dirname "$0")" && pwd)"; J="${CONFORMANCE_DIR:-$H/../../target/conformance}"
BIN="${1:-$H/../../target/release/detangle}"; P="${2:-3}"; LABEL="$(basename "$BIN")"
mkdir -p "$J/tmp/logs/corpus" "$J/results"
ls "$J/corpus" | while read -r d; do
  [ -d "$J/corpus/$d" ] || continue
  [ -f "$J/results/$d.install-free.$LABEL.json" ] && continue
  echo "$d"
done | xargs -P "$P" -I{} bash -c '
  d="$1"; J="$2"; H="$3"; BIN="$4"
  ORACLE_HEAP_MB=3500 timeout 420 node "$H/compare.mjs" "$J/corpus/$d" "$BIN" --oracle-args "--budget-sec 150" > "$J/tmp/logs/corpus/$d.log" 2>&1
  rc=$?
  if [ $rc -ne 0 ]; then echo "$d FAILED rc=$rc $(tail -n 1 "$J/tmp/logs/corpus/$d.log" | cut -c1-200)" >> "$J/results/corpus-failures.txt"; fi
  tail -n 1 "$J/tmp/logs/corpus/$d.log" | grep -E "^\S+ \[install-free" >> "$J/results/corpus-summary.txt"
' _ {} "$J" "$H" "$BIN"
