#!/bin/bash
# Compiles DuckDB for the CPU of this machine, for benchmarks, into local/tools/bin/duckdb. The official version has to run
# on every ARM64 CPU, so it can't use newer instructions, while DataFusion and our engine are compiled for this one.
#
# Everything else is as in the official build for Linux: clang, -O3, link-time optimization, jemalloc, and the same
# extensions. It takes about 8 minutes with 4 cores. Its settings are in .github/workflows/Main.yml and
# scripts/ci/job_stages.py of DuckDB's repository.
#
# On Linux, it needs clang and lld. If lld isn't installed, it's downloaded into local/tools.
set -euo pipefail
cd "$(dirname "$0")/.."

version=2.0.1
mkdir -p local/tools/bin local/tools/duckdb-native
tools=$(cd local/tools && pwd)
here=$tools/duckdb-native

[ -d "$here/src" ] || git -c advice.detachedHead=false clone --quiet --depth 1 --branch "v$version" https://github.com/duckdb/duckdb.git "$here/src"
if [ ! -x "$here/tools/bin/cmake" ]; then
  uv venv --quiet "$here/tools"
  uv pip install --quiet --python "$here/tools/bin/python" cmake ninja
fi
export PATH=$here/tools/bin:$PATH

# What's linked into the official version, from .github/config/bundled_extensions.cmake.
printf 'duckdb_extension_load(%s)\n' icu json parquet autocomplete > "$here/extensions.cmake"
echo 'duckdb_extension_statically_link(autocomplete)' >> "$here/extensions.cmake"

options=()
if [ "$(uname)" = Linux ]; then
  llvm=$(clang -dumpversion | cut -d. -f1)
  if ! command -v ld.lld; then
    if [ ! -d "$here/lld" ]; then
      mkdir -p "$here/debs"
      (cd "$here/debs" && apt-get download "lld-$llvm" && dpkg -x "lld-$llvm"_*.deb "$here/lld")
    fi
    export PATH=$here/lld/usr/lib/llvm-$llvm/bin:$PATH
  fi
  options=(-DCMAKE_EXE_LINKER_FLAGS=-fuse-ld=lld -DCMAKE_SHARED_LINKER_FLAGS=-fuse-ld=lld -DENABLE_JEMALLOC=1
    -DCMAKE_AR="$(command -v "llvm-ar-$llvm")" -DCMAKE_RANLIB="$(command -v "llvm-ranlib-$llvm")")
fi

# The `+` is for the bash of macOS, where an empty array counts as unset. The profile would add -march=armv8-a and -mtune=generic.
jobs=$(getconf _NPROCESSORS_ONLN)
cmake -S "$here/src" -B "$here/build" -G Ninja -DCMAKE_BUILD_TYPE=Release -DCMAKE_C_COMPILER=clang -DCMAKE_CXX_COMPILER=clang++ \
  -DNATIVE_ARCH=1 -DDUCKDB_OPTIMIZATION_PROFILE=NONE -DCMAKE_LTO=thin -DCMAKE_LTO_JOBS="$jobs" -DBUILD_UNITTESTS=0 \
  -DDUCKDB_EXTENSION_CONFIGS="$here/extensions.cmake" -DOVERRIDE_GIT_DESCRIBE="v$version" ${options[@]+"${options[@]}"}
ninja -C "$here/build" -j "$jobs" shell

install "$here/build/duckdb" "$tools/bin/duckdb"
"$tools/bin/duckdb" -no-agent --version
