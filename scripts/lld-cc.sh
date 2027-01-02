#!/bin/sh
# Links programs on Linux with the LLD that Rust brings along, which takes much less time than the system's linker. `.cargo/config.toml` asks for it. When Rust calls a linker, its own programs
# come first in `PATH`, so this works for everybody without installing anything.
#
# Debug information is compressed, so much less has to be written after each change. It has to be zlib: with zstd, backtraces have no line numbers, because Rust's library can't read it.
#
# In release builds of `asmsql`, the functions that most queries need come first, so that it starts faster if it isn't in memory yet. See `first_functions/remake.py`. Apple's linker can do that as
# well, but nobody has tried it there: `CARGO_TARGET_AARCH64_APPLE_DARWIN_LINKER=$PWD/scripts/lld-cc.sh cargo build --release`.
#
# All other release builds still use the system's linker.
here=$(dirname "$0")/first_functions

# The names of these functions, as they are in the files that are going to be linked.
first_functions() {
  for file in "$@"; do
    case $file in *.o | *.rlib) printf '%s\0' "$file" ;; esac
  done | xargs -0 nm 2> /dev/null | awk '$2 ~ /^[tTwW]$/ { print $3 }' | awk -f "$here/stable_names.awk" |
    awk 'NR == FNR { place[$1] = NR; next } $1 in place { print place[$1], $2 }' "$here/list.txt" - | sort -n | uniq | cut -d ' ' -f 2
}

for argument in "$@"; do
  [ "$before" = -o ] && output=$argument
  before=$argument
done
case $output in
  */release/*/asmsql | */release/*/asmsql-*)
    lld=$(dirname "$(command -v rust-lld)")/gcc-ld
    order=$(mktemp)
    trap 'rm -f "$order"' EXIT
    first_functions "$@" > "$order"
    if [ "$(uname)" = Darwin ]; then
      cc "$@" -Wl,-order_file,"$order"
    elif [ -d "$lld" ]; then
      # Every address in the program's data changes when it starts. Packed, the list of these takes a few KB instead of 1.3 MB, but older systems couldn't start the program.
      case $(getconf GNU_LIBC_VERSION) in
        "glibc 2."[0-9] | "glibc 2."[12]? | "glibc 2.3"[0-5]) packed= ;;
        *) packed=-Wl,-z,pack-relative-relocs ;;
      esac
      cc -fuse-ld=lld -B"$lld" "$@" -Wl,--symbol-ordering-file="$order" -Wl,--no-warn-symbol-ordering $packed
    else
      cc "$@"
    fi
    exit
    ;;
  */release/*) exec cc "$@" ;;
esac
exec cc -fuse-ld=lld -Wl,--compress-debug-sections=zlib -B"$(dirname "$(command -v rust-lld)")/gcc-ld" "$@"
