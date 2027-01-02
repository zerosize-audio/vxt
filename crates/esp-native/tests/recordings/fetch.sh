#!/usr/bin/env bash
# Gets gearmulator's recordings of a real ESP2 chip and turns them into the file chip_recordings.rs
# reads: fetch.sh <new directory>, which then holds cases.txt.
#
# The recordings are not in this repository: some of them come from Roland firmware. They are taken
# from the commit our ESP sources come from; Git checks what it gets against that commit's hash.
set -euo pipefail

commit=39caafa2c8ff1681d312a2991a919d8f35aa91ab
tests=source/ronaldo/custom_chips/esp/tests
here=$(cd "$(dirname "$0")" && pwd)

mkdir "$1"
cd "$1"
git init -q gearmulator
git -C gearmulator remote add origin https://github.com/dsp56300/gearmulator.git
# No leading slash: Git Bash on Windows would make a Windows path of it.
git -C gearmulator sparse-checkout set --no-cone "$tests/fixtures/"
for try in 1 2 3; do
  git -C gearmulator fetch -q --depth 1 --filter=blob:none origin "$commit" && break
  [ "$try" = 3 ] && exit 1
  sleep 10
done
git -C gearmulator -c advice.detachedHead=false checkout -q "$commit"

# Static, so that the Windows runner finds no runtime library missing; macOS has no such option.
static=-static
[ "$(uname)" = Darwin ] && static=
"${CXX:-c++}" -std=c++17 -w $static -I "gearmulator/$tests" "$here/export.cpp" -o export
./export > cases.txt
echo "$(grep -c . cases.txt) cases"
