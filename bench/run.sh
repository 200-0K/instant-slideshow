#!/bin/bash
# Run every benchmark scenario for the new app and, if OLD_APP is set, the
# original Python app (a checkout of commit e3afb34).  See BENCHMARKS.md.
# Usage: [OLD_APP=dir] run.sh BENCHDIR OUT.jsonl
set -u
HERE=$(cd "$(dirname "$0")" && pwd)
NEW=${NEW_APP:-$HERE/../target/release/instant-slideshow}
OLD=${OLD_APP:-}
B=$1; OUT=$2
export DISPLAY=${DISPLAY:-:99}
: > "$OUT"
run() {  # app scenario mode target runs
  [ "$1" = old ] && [ -z "$OLD" ] && return 0
  for i in $(seq 1 "$5"); do
    if [ "$1" = new ]; then
      rm -rf "$B/newcfg"; mkdir -p "$B/newcfg"
      r=$(XDG_CONFIG_HOME=$B/newcfg T0=$(date +%s%N) timeout 180 "$NEW" "$4" -s native -d 3600 --bench "$3" 2>/dev/null)
    else
      rm -f "$B"/bench_recents.json*
      r=$(cd "$B" && APP_DIR=$OLD TMPDIR=$B T0=$(date +%s%N) timeout 180 python3 "$HERE/bench_original.py" "$3" "$4" 2>/dev/null)
    fi
    r=$(echo "$r" | grep '^RESULT' | cut -c8-)
    [ -n "$r" ] && echo "{\"app\":\"$1\",\"scenario\":\"$2\",\"run\":$i,\"r\":$r}" >> "$OUT"
    sleep 0.5
  done
}
run_new() { run new "$@"; }
run_old() { run old "$@"; }
# Warm the page cache for both.
run_new warm startup "$B/nav.txt" 1; run_old warm startup "$B/nav.txt" 1
for s in 1k 100k 1m; do
  run_new "startup_list_$s" startup "$B/tree_$s.txt" 5
  run_old "startup_list_$s" startup "$B/tree_$s.txt" 3
  run_new "startup_folder_$s" startup "$B/tree_$s" 5
done
run_new startup_24mp startup "$B/nav.txt" 5; run_old startup_24mp startup "$B/nav.txt" 5
run_new nav nav "$B/nav.txt" 3;      run_old nav nav "$B/nav.txt" 3
run_new rapid rapid "$B/rapid.txt" 3; run_old rapid rapid "$B/rapid.txt" 3
run_new idle idle "$B/idle.txt" 2;   run_old idle idle "$B/idle.txt" 2
run_new anim anim "$B/gif.txt" 2;    run_old anim gif "$B/gif.txt" 2
run_new soak soak "$B/tree_1k.txt" 1; run_old soak soak "$B/tree_1k.txt" 1
echo done
