#!/bin/sh
# Links programs on Linux with the LLD that Rust brings along, which takes much less time than the system's linker. `.cargo/config.toml` asks for it. When Rust calls a linker, its own programs
# come first in `PATH`, so this works for everybody without installing anything.
#
# Debug information is compressed, so much less has to be written after each change. It has to be zlib: with zstd, backtraces have no line numbers, because Rust's library can't read it.
#
# Release builds still use the system's linker. With another one, functions are in other places, so measurements couldn't be compared with older ones.
case " $* " in
  *" -o "*/release/*) exec cc "$@" ;;
esac
exec cc -fuse-ld=lld -Wl,--compress-debug-sections=zlib -B"$(dirname "$(command -v rust-lld)")/gcc-ld" "$@"
