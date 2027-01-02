# Prints a number for each name of a function that stays the same from one build to the next, and then the name. `list.txt` has these numbers.
#
# Rust's names have a lot in them that changes: hashes of crates, which crate has asked for a generic function, and how many other blocks with functions come before it in its module. All of that is
# left out, except for the numbers of closures. Names also refer to places within themselves, as `B`, a number with 62 digits and `_`, so these become smaller. That's how they're made:
# https://rust-lang.github.io/rfcs/2603-rust-symbol-name-mangling-v0.html
BEGIN {
  digits = "0123456789abcdefghijklmnopqrstuvwxyzABCDEFGHIJKLMNOPQRSTUVWXYZ"
  for (i = 1; i < 256; i++) code[sprintf("%c", i)] = i
}

function stable(name,   rest, out, left_out, ends, lengths, count, i, place) {
  sub(/\.llvm\..*/, "", name)
  rest = name
  while (match(rest, /Cs[0-9a-zA-Z]+_|s[0-9a-zA-Z]?[0-9a-zA-Z]?_|B[0-9a-zA-Z]?[0-9a-zA-Z]?[0-9a-zA-Z]?_/)) {
    out = out substr(rest, 1, RSTART - 1)
    found = substr(rest, RSTART, RLENGTH)
    rest = substr(rest, RSTART + RLENGTH)
    if (found ~ /^B/) {
      place = 0
      for (i = 2; i < length(found); i++) place = place * 62 + index(digits, substr(found, i, 1)) - 1
      place += length(found) > 2
      left_out = 0
      for (i = 1; i <= count && ends[i] <= place + 2; i++) left_out += lengths[i]
      out = out "B" (place - left_out) "_"
    } else if (rest ~ /^0/) {
      # That's the number of a closure.
      out = out found
    } else {
      ends[++count] = length(name) - length(rest)
      lengths[count] = length(found)
    }
  }
  out = out rest
  sub(/E(C[0-9]+[a-z_0-9]+|B-?[0-9]+_)$/, "E", out)
  return out
}

{
  name = $1
  # On macOS, every name starts with one more of these.
  sub(/^__R/, "_R", name)
  name = stable(name)
  number = 0
  for (i = 1; i <= length(name); i++) number = (number * 33 + code[substr(name, i, 1)]) % 4294967291
  print number, $1
}
