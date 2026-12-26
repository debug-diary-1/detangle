#!/usr/bin/env bash
# recompare-corpus.sh [detangle-binary] : re-join every corpus project that already has an oracle file (no oracle re-run).
H="$(cd "$(dirname "$0")" && pwd)"; J="${CONFORMANCE_DIR:-$H/../../target/conformance}"; BIN="${1:-$H/../../target/release/detangle}"
for f in "$J"/results/oracle/*__*.install-free.jsonl; do
  d="$(basename "$f" .install-free.jsonl)"; [ -d "$J/corpus/$d" ] || continue
  node "$H/compare.mjs" "$J/corpus/$d" "$BIN" --reuse-oracle 2>/dev/null | tail -n 1 | cut -c1-400
done
