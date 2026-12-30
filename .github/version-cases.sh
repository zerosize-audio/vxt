#!/usr/bin/env bash
# Runs one set of version_cases on both versions, four at a time, and compares what they print.
set -euo pipefail
export ZIP="${ZIP:-$RUNNER_TEMP/os/VSYNTHXTv202.zip}" CACHE="${CACHE:-$RUNNER_TEMP/cache}"
mkdir -p out states-base states-new

one() { # version timing case first count [states]
  "$1/target/release/examples/version_cases" "$ZIP" "$CACHE" "$2" "$3" "$4" "$5" ${6:+"$6"} \
    > "out/$1-$2-$3-$4${6:+-$6}.txt" 2> "out/$1-$2-$3-$4${6:+-$6}.err" || { echo "FAILED: $*"; tail -5 "out/$1-$2-$3-$4${6:+-$6}.err"; return 1; }
}
export -f one
both() { while read -r line; do printf 'base %s\nnew %s\n' "$line" "$line"; done; }
all() { xargs -P 4 -L 1 bash -c 'one "$@"' _; }

n() { echo $((($1 + ${DIVIDE:-1} - 1) / ${DIVIDE:-1})); }
if [ "$SET" = effects ]; then
  {
    for i in 0 1 2 3; do echo "exact types $((i * 252)) $(n 252)"; echo "exact live $i $(n 400)"; done
    for i in 0 1; do echo "block types $((2000 + i * 126)) $(n 126)"; echo "block live $((10 + i)) $(n 300)"; done
  } | both | all
else
  {
    for i in 0 1 2; do echo "exact switch $i $(n 120)"; done
    for i in 0 1; do echo "block switch $((10 + i)) $(n 120)"; echo "exact card-vc1 $i $(n 120)"; echo "exact card-vc2 $i $(n 120)"; done
    echo "block card-vc1 10 $(n 80)"; echo "block card-vc2 10 $(n 80)"
  } | both | all
  # Each version saves, and both versions continue both sets of files.
  printf '%s\n' "base exact save 0 $(n 40) states-base" "new exact save 0 $(n 40) states-new" | all
  for from in base new; do for v in base new; do echo "$v exact resume 0 $(n 40) states-$from"; done; done | all
  rm -r states-base states-new
fi

bad=0
compare() { # name, 0.3.1's file, the other file
  local total different
  total=$(wc -l < "$2" | tr -d ' ')
  different=$(diff "$2" "$3" | grep -c '^>' || true)
  echo "$1: $total cases, $different different, $(awk '$NF == 1' "$3" | wc -l | tr -d ' ') with sound"
  if [ "$total" -eq 0 ] || [ "$different" -ne 0 ] || [ "$total" -ne "$(wc -l < "$3")" ]; then bad=1; fi
}
for f in out/base-*.txt; do
  case "$f" in *-states-*) continue ;; esac
  compare "$(basename "$f" .txt | cut -d- -f2-)" "$f" "out/new-${f#out/base-}"
done
if [ "$SET" = changes ]; then
  compare "saved mid-sound" out/base-exact-save-0-states-base.txt out/new-exact-save-0-states-new.txt
  compare "0.3.1's saves continued by the new version" out/base-exact-resume-0-states-base.txt out/new-exact-resume-0-states-base.txt
  compare "the new version's saves continued by 0.3.1" out/base-exact-resume-0-states-base.txt out/base-exact-resume-0-states-new.txt
  compare "the new version's saves continued by itself" out/base-exact-resume-0-states-base.txt out/new-exact-resume-0-states-new.txt
  for v in base new; do "$v/target/release/examples/version_cases" "$ZIP" "$CACHE" block memory "$(n 8)" | sed "s/^/[$v] /"; done
fi
exit $bad
