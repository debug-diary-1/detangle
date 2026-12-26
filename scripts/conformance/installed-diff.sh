#!/usr/bin/env bash
# installed-diff.sh <old-binary> <new-binary> : per installed project, findings removed and added (rule, from, to), all severities.
J="${CONFORMANCE_DIR:-$(cd "$(dirname "$0")" && pwd)/../../target/conformance}"; OLD="$1"; NEW="$2"
for d in "$J"/installed/*/ "$J/../repos/excalidraw/" "$J/../repos/vite/"; do
  [ -d "$d/node_modules" ] || continue
  a=$(mktemp); b=$(mktemp)
  (cd "$d" && "$OLD" check -f json 2>/dev/null > "$a"; "$NEW" check -f json 2>/dev/null > "$b"; echo "$? " > "$b.rc")
  python3 - "$a" "$b" "$(basename "$d")" "$(cat "$b.rc")" <<'PY'
import json,sys,collections
def load(p):
    try: v=json.load(open(p))
    except Exception: return None
    return collections.Counter((x.get('severity'),x['rule'],x.get('from'),x.get('to')) for x in v)
a,b=load(sys.argv[1]),load(sys.argv[2])
if a is None or b is None: print(sys.argv[3],'UNREADABLE'); sys.exit()
rem=a-b; add=b-a
er=lambda c: sum(n for k,n in c.items() if k[0]=='error')
byrule=lambda c: dict(collections.Counter({k[1]:0 for k in c}) + collections.Counter(x for k,n in c.items() for x in [k[1]]*n))
print(f"{sys.argv[3]}: errors {er(a)} -> {er(b)} exit {sys.argv[4].strip()} | removed {byrule(rem)} | added {byrule(add)}")
for k,n in list(add.items())[:4]: print('   ADDED',k)
PY
  rm -f "$a" "$b" "$b.rc"
done
