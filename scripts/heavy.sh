#!/bin/bash
# Runs a command that needs much memory or CPU, such as a build, a large test or a benchmark: `scripts/heavy.sh cargo test ...`. One of them can run for every 7.5 GB
# of the machine's memory, whichever copy of the repository it's in. All others wait, and whoever came first is next.
#
# - `FIRST=1 scripts/heavy.sh ...` goes to the front of the queue. That's for the main agent, because others wait for its merges.
# - `ALONE=1 scripts/heavy.sh ...` runs without anything next to it. That's for benchmarks, so they should be short. It waits for its turn like all others, and then until nothing else runs, and
#   nobody starts meanwhile. So several of them in a row don't keep others waiting. While a job with `LONG=1` runs, all others go first, because they would have to wait for that one as well.
# - After 30 minutes, a command is stopped if others are waiting, and this returns 124. So several things should be a job each, not one with `&&`. `LONG=1` is for what really takes longer, such
#   as a whole benchmark.
#
# If memory runs out, a machine without swap hangs completely, because it reads programs from the disk over and over. So a command only starts if enough memory is
# free, and can't take more than its limit. If there's hardly any left, the youngest one is stopped. Then this returns 75, and it can be tried again.
[ -n "$HEAVY" ] || ! command -v systemd-run > /dev/null && exec "$@"
# All copies of the repository share the data of the main one, so the queue is next to it.
folder=$(dirname "$(readlink -f "$(dirname "$0")/../local/data")")/heavy
mkdir -p "$folder/queue" "$folder/running"

memory() { awk "/^$1:/ {print int(\$2 / 1024)}" /proc/meminfo; }
total=$(memory MemTotal)
places=$((total / 7500 > 0 ? total / 7500 : 1))
build_jobs=$((($(nproc) + places - 1) / places))
# `lowest` is above the 10% where earlyoom starts to stop the largest programs.
limit=7000 needed=5000 lowest=$((total / 7)) order=2 longest=1800
[ -n "$FIRST" ] && order=1
# Other engines can take much memory, and nobody else needs it then.
[ -n "$ALONE" ] && limit=$((total - 4500)) lowest=$((total / 10)) build_jobs=$(nproc)
export CARGO_BUILD_JOBS=${CARGO_BUILD_JOBS:-$build_jobs}

# Everybody has a file that's locked as long as they wait or run. So one of a process that was stopped doesn't count.
alive() {
  for file in "$folder/$1"/*; do
    [ -e "$file" ] || continue
    if flock -n "$file" true 8>&- 9>&-; then rm -f "$file"; else basename "$file"; fi
  done
}
name=$order.$(date +%s%N).$$${LONG:+.long}
exec 8> "$folder/lock"
flock 8
exec 9> "$folder/queue/$name"
flock 9
flock -u 8
trap 'rm -f "$folder/queue/$name" "$folder/running/$name"' EXIT
trap 'exit 130' INT TERM

# Whether it's our turn. Only one of all that wait looks at a time.
starts() {
  local running=$(alive running)
  if [ -n "$ALONE" ]; then
    # Behind all others for as long as a long one runs.
    local place=$order.${name#*.}
    [[ $running = *.long* ]] && place=3.${name#*.}
    [ $place = $name ] || mv "$folder/queue/$name" "$folder/queue/$place"
    name=$place
  fi
  [ "$(alive queue | head -1)" = "$name" ] || return 1
  if [ -n "$running" ]; then
    # The name of one that runs alone starts with a 0.
    [ -n "$ALONE" ] || [[ $running = 0.* ]] || [ "$(wc -l <<< "$running")" -ge $places ] && return 1
  fi
  local own=$name
  [ -n "$ALONE" ] && own=0.${name#*.}
  mv "$folder/queue/$name" "$folder/running/$own"
  name=$own
}
until flock 8; starts; do flock -u 8; sleep 1 8>&- 9>&-; done
exec 8>&-
while [ "$(memory MemAvailable)" -lt $needed ]; do sleep 2 9>&-; done

# With other settings for builds, cargo makes everything again, and what's there would stay next to it, about 10 GB.
if [ "$1" = cargo ] && [ -e .cargo/config.toml ]; then
  settings=$(cat .cargo/config.toml <(sed -n '/^\[profile/,$p' Cargo.toml) | grep -v '^#' | sha256sum)
  if [ -e target/debug ] && [ "$(cat target/settings 2> /dev/null)" != "$settings" ]; then
    echo "heavy.sh: the settings for builds have changed, so everything in target/debug is built again" >&2
    rm -rf target/debug
  fi
  mkdir -p target && echo "$settings" > target/settings
fi
# Cargo never removes what it keeps for building a crate again faster. Whenever something that the crate depends on changes, there's a new set of several hundred MB, and mostly, nobody
# needs the old one anymore.
[ "$1" = cargo ] && find target/*/incremental -mindepth 1 -maxdepth 1 -mmin +75 -exec rm -rf {} + 2> /dev/null
# The same goes for programs and libraries with a newer version of the same name, which only has another number in it. But only for our own: others have files from build scripts, which cargo
# doesn't make again.
[ "$1" = cargo ] && find $(ls crates | sed 's#^#target/debug/build/#') -path '*/out/*' -type f -size +30M -printf '%T@ %p\n' 2> /dev/null | sort -rn |
    awk -v old=$(($(date +%s) - 3 * 3600)) '{ name = $2; sub(/.*\//, "", name); sub(/-[0-9a-f]+/, "", name); if (seen[name]++ && $1 < old) print $2 }' | xargs -r rm -f

started=$(date +%s)
# It can be the second time for the same process, see below.
unit=heavy-$$-$started.scope
trap 'systemctl --user kill --signal=KILL $unit 2> /dev/null; rm -f "$folder/queue/$name" "$folder/running/$name"' EXIT
HEAVY=1 systemd-run --user --scope --quiet --unit=$unit -p MemoryMax=${limit}M -p MemorySwapMax=0 "$@" <&0 9>&- &
job=$! low=0
while kill -0 $job 2> /dev/null; do
  if [ "$(memory MemAvailable)" -lt $lowest ]; then low=$((low + 1)); else low=0; fi
  if [ $low -ge 2 ] && [ "$(alive running | tail -1)" = "$name" ]; then
    systemctl --user kill --signal=KILL $unit
    echo "heavy.sh stopped this, because the machine had less than $lowest MB of memory left. Try it again." >&2
    exit 75
  fi
  if [ -z "$LONG" ] && [ $(($(date +%s) - started)) -ge $longest ] && [ -n "$(alive queue)" ]; then
    systemctl --user kill --signal=KILL $unit
    echo "heavy.sh stopped this after $((longest / 60)) minutes, because others are waiting. Split it into several jobs, or use LONG=1 if it can't be shorter." >&2
    exit 124
  fi
  sleep 1 9>&-
done
wait $job
code=$?
# Nobody else says so if something was killed for its memory: by the system, because of the limit, or by earlyoom, because the machine had too little.
if [ $code -ne 0 ]; then
  was_killed() { journalctl --user -u $unit --no-pager 2> /dev/null | grep -q "oom-kill\|OOM killer"; }
  # What's left of it gets a SIGTERM then, and may be gone before the reason is in the log.
  if [ $code -ge 128 ]; then
    for _ in 1 2 3 4 5; do was_killed && break; sleep 1; done
  fi
  if was_killed; then
    echo "heavy.sh: this was killed, because it needed more than its $limit MB of memory" >&2
    # Our largest crate takes nearly 4 GB to compile, and cargo does that for the crate itself and for its unit tests at the same time. What was done before that stays.
    if [ "$1" = cargo ] && [ "$CARGO_BUILD_JOBS" -gt 1 ]; then
      echo "heavy.sh: it starts again, and compiles one crate at a time" >&2
      rm -f "$folder/running/$name"
      exec 9>&-
      CARGO_BUILD_JOBS=1 exec "$0" "$@"
    fi
  fi
  journalctl -t earlyoom --since "@$started" --no-pager 2> /dev/null | grep "sending SIG" | cut -c1-200 | sed 's/^/heavy.sh: the machine had too little memory: /' >&2
fi
exit $code
