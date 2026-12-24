#!/bin/bash
# Gets RE2 and the parts of Abseil that it needs, and compiles them together with `re2.cc` into `target/re2`. Nothing else
# uses them, and nothing is installed.
set -euo pipefail
cd "$(dirname "$0")/../.."
RE2=2026-12-08 ABSEIL=20260817.0
bench="$PWD/scripts/regex/re2.cc"
mkdir -p target/re2/re2-src target/re2/abseil-src target/re2/build
cd target/re2
[ -e re2-src/re2 ] || curl -sSL "https://github.com/google/re2/archive/refs/tags/$RE2.tar.gz" | tar xz -C re2-src --strip-components=1
[ -e abseil-src/absl ] || curl -sSL "https://github.com/abseil/abseil-cpp/archive/refs/tags/$ABSEIL.tar.gz" | tar xz -C abseil-src --strip-components=1
unused='_test|test_|benchmark|/testing|_testing|mock|gentables|print_hash_of|absl/random|absl/status|absl/flags|_win.cc'
{ find abseil-src/absl -name '*.cc' | grep -vE "$unused"; ls re2-src/re2/*.cc re2-src/util/rune.cc re2-src/util/strutil.cc 2>/dev/null; } > files
flags="-std=c++20 -O3 -DNDEBUG -w -Iabseil-src -Ire2-src"
xargs -a files -P 2 -I{} bash -c 'o=build/$(tr / _ <<< {}).o; [ -f "$o" ] || clang++ '"$flags"' -c {} -o "$o"'
rm -f build/libre2all.a
ar rcs build/libre2all.a build/*.o
clang++ $flags "$bench" build/libre2all.a -lpthread -o bench
