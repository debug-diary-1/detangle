#!/usr/bin/env bash
# clone-corpus.sh [list.tsv] : fetch each project of the list (owner/repo <TAB> commit) at its commit, without
# history, into $CONFORMANCE_DIR/corpus/<owner>__<repo>. One at a time; a project already there is skipped.
H="$(cd "$(dirname "$0")" && pwd)"; J="${CONFORMANCE_DIR:-$H/../../target/conformance}"; LIST="${1:-$H/corpus.tsv}"
mkdir -p "$J/corpus"
tail -n +2 "$LIST" | while IFS=$'\t' read -r repo sha _; do
  [ -n "$repo" ] && [ -n "$sha" ] || continue
  d="$J/corpus/${repo/\//__}"; [ -d "$d/.git" ] && continue
  mkdir -p "$d" && git -C "$d" init -q && git -C "$d" remote add origin "https://github.com/$repo" \
    && GIT_LFS_SKIP_SMUDGE=1 git -C "$d" fetch -q --depth 1 origin "$sha" && git -C "$d" checkout -q FETCH_HEAD \
    && echo "ok $repo" || { echo "FAILED $repo"; rm -rf "$d"; }
done
