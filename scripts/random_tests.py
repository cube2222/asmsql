#!/usr/bin/env python3
"""Runs all random tests with new seeds for some minutes, prints how to repeat each failure, and goes on:

    scripts/heavy.sh scripts/random_tests.py 45
    scripts/heavy.sh scripts/random_tests.py 5 expressions:: joins::   # only tests with one of these in their name

- Each test runs in a process of its own, with another `RANDOM_SEED` each time. All of them run once, and quick ones run more often after that. But they don't get as much
  time in total as those that take long. Tests that make up whole queries get the most, see `MORE_TIME`.
- Tests that never ask for a random number only run once.
- If a test tries each query in several ways, such as with other options, these runs only take the usual one and one or two others. See `some_of` in `crates/random/`.
- How many run at the same time depends on the memory limit. With `ALONE=1`, that's as many as there are cores.
- It works with copies of the test programs, so the next build can start while it runs.
- At the end, `target/random-tests/times.txt` has the runs, time and memory of each test, and the folder has the whole output of each failure.
"""

import argparse, json, os, re, shutil, signal, subprocess, sys, time
from pathlib import Path

ROOT = Path(__file__).resolve().parent.parent
LOGS = ROOT / "target/random-tests"
# These are about fixed queries on large data, or only for other tests.
LEFT_OUT = ["by_hand::", "tpcds::", "real_files::", "child"]
# How many times as many runs as others these get. They make up whole queries, and most wrong results were in subqueries.
MORE_TIME = {
    "subqueries::random": 12,
    **dict.fromkeys(["joins::random", "needed_rows::", "needed_values::random", "expressions::random", "recursion::random", "sets::random", "windows::random"], 4),
    **dict.fromkeys(["lists::random_lists", "json_values::random", "best_rows::random", "pairs::random"], 4),
}
# A test that needs more than this is stopped, and counts as failed. The memory is in GB.
MOST_SECONDS, MOST_MEMORY = 1200, 3.0
# Those that still run this long after the end are stopped, and don't count.
SECONDS_AFTER_THE_END = 180


class Test:
    def __init__(self, folder, target, program, name):
        self.folder, self.program, self.name = folder, program, name
        # Several programs can have a test with the same name.
        self.log = re.sub("[^a-z0-9_]+", "-", f"{folder.name}-{target}-{name}")
        arguments = {"lib": "--lib", "broken": "--release --test broken"}.get(target, f"--test {target}")
        self.command = f"cargo test --workspace {arguments} -- --exact {name}"
        self.runs = self.failures = self.seconds = self.expected = self.memory = 0
        self.is_random = True
        self.weight = next((weight for part, weight in MORE_TIME.items() if part in name), 1)


def build(*arguments):
    """The test programs: the folder of the crate, the name, and the path."""
    command = ["cargo", "test", "--workspace", "--no-run", "--quiet", "--message-format=json-render-diagnostics", *arguments]
    output = subprocess.run(command, cwd=ROOT, stdout=subprocess.PIPE, text=True)
    if output.returncode:
        sys.exit(output.returncode)
    for line in output.stdout.splitlines():
        message = json.loads(line)
        if message.get("executable") and message["profile"]["test"]:
            target = message["target"]
            yield Path(message["manifest_path"]).parent, "lib" if "lib" in target["kind"] else target["name"], message["executable"]


def find_tests(wanted):
    # Broken files are read without debug assertions, as in `scripts/test.sh`.
    programs = [*(program for program in build() if program[1] != "broken"), *build("--release", "--test", "broken")]
    for folder, target, program in programs:
        program = shutil.copy2(program, LOGS / "programs")
        listed = lambda *more: re.findall("^(.+): test$", subprocess.run([program, "--list", "--format", "terse", *more], cwd=folder, stdout=subprocess.PIPE, text=True).stdout, re.M)
        ignored = listed("--ignored")
        for name in listed():
            full = f"{folder.name} {target} {name}"
            if name not in ignored and not name.startswith(tuple(LEFT_OUT)) and (not wanted or any(part in full for part in wanted)):
                yield Test(folder, target, program, name)


def places():
    """How many tests fit into the memory limit of `scripts/heavy.sh`."""
    group = Path("/proc/self/cgroup")
    limit = Path("/sys/fs/cgroup" + group.read_text().split("::")[-1].strip() + "/memory.max") if group.exists() else None
    limit = limit.read_text().strip() if limit and limit.exists() else "max"
    gigabytes = 7 if limit == "max" else int(limit) / 2**30
    return max(1, min(os.cpu_count(), int(gigabytes / 2.2)))


class Run:
    def __init__(self, test, seed):
        self.test, self.seed, self.start, self.problem, self.memory = test, seed, time.time(), None, 0
        self.log = LOGS / f"{test.log}-{seed}.txt"
        environment = {**os.environ, "RANDOM_SEED": str(seed), "TMPDIR": str(LOGS / "tmp")}
        with open(self.log, "w") as log:
            command = [test.program, "--exact", test.name, "--nocapture"]
            self.process = subprocess.Popen(command, cwd=test.folder, env=environment, stdin=subprocess.DEVNULL, stdout=log, stderr=log, start_new_session=True)

    def is_done(self):
        if self.process.poll() is not None:
            return True
        try:
            status = Path(f"/proc/{self.process.pid}/status").read_text()
            self.memory = max(self.memory, int(re.search(r"VmHWM:\s+(\d+)", status)[1]) / 2**20)
        except (OSError, TypeError):
            return False
        if time.time() - self.start > MOST_SECONDS:
            self.problem = f"it takes more than {MOST_SECONDS} seconds"
        elif self.memory > MOST_MEMORY:
            self.problem = f"it needs more than {MOST_MEMORY} GB"
        if self.problem:
            os.killpg(self.process.pid, signal.SIGKILL)
        return False

    def finish(self):
        test, output = self.test, self.log.read_text(errors="replace")
        test.runs += 1
        test.seconds += time.time() - self.start
        test.memory = max(test.memory, self.memory)
        test.is_random = "Random numbers with RANDOM_SEED" in output
        if self.process.returncode == 0:
            self.log.unlink()
            return
        test.failures += 1
        # The rest is in the files.
        if test.failures <= 3:
            panic = re.search(r"panicked at .*?:\n(.*?)(?=\n(?:note: |thread |stack backtrace)|\Z)", output, re.S)
            problem = self.problem or (panic[1] if panic else f"it ended with {self.process.returncode}: {output[-500:]}")
            print(f"\n{test.name} failed: {problem.strip()[:1500]}\nTo repeat this: RANDOM_SEED={self.seed} {test.command}\nIts output: {self.log}", flush=True)


def main():
    parser = argparse.ArgumentParser(description=__doc__, formatter_class=argparse.RawDescriptionHelpFormatter)
    parser.add_argument("minutes", type=float)
    parser.add_argument("tests", nargs="*", help="only those with one of these in their name")
    parser.add_argument("--seed", type=int, default=int(time.time()) % 10**8, help="the first one, for all tests. Usually, it depends on the time")
    options = parser.parse_args()
    shutil.rmtree(LOGS, ignore_errors=True)
    (LOGS / "tmp").mkdir(parents=True)
    (LOGS / "programs").mkdir()
    tests = list(find_tests(options.tests))
    count, end = places(), time.time() + options.minutes * 60
    print(f"{len(tests)} tests for {options.minutes:g} minutes, {count} at a time, with seeds from {options.seed} on", flush=True)
    running = []
    # If somebody stops this, there's still a summary.
    signal.signal(signal.SIGTERM, lambda *_: signal.raise_signal(signal.SIGINT))
    try:
        while running or time.time() < end:
            for run in [run for run in running if run.is_done()]:
                running.remove(run)
                run.finish()
            started = lambda test: sum(run.test is test for run in running)
            # Something between the same time for all tests, and the same number of runs.
            share = lambda test: (test.runs + started(test)) * max(test.seconds / max(test.runs, 1), 0.01) ** 0.5 / test.weight
            possible = [test for test in tests if test.is_random and (test.runs or not started(test))]
            if len(running) < count and possible and time.time() < end:
                test = min(possible, key=share)
                running.append(Run(test, options.seed + test.runs + started(test)))
            elif running and time.time() < end + SECONDS_AFTER_THE_END:
                time.sleep(0.02)
            else:
                break
    except KeyboardInterrupt:
        pass
    for run in running:
        os.killpg(run.process.pid, signal.SIGKILL)
    shutil.rmtree(LOGS / "tmp", ignore_errors=True)
    shutil.rmtree(LOGS / "programs", ignore_errors=True)

    tests.sort(key=lambda test: -test.seconds / max(test.runs, 1))
    lines = [f"{test.runs:6} runs, {test.failures:4} failed, {test.seconds / max(test.runs, 1):7.2f} s each, {test.memory:5.2f} GB{'' if test.is_random else ', not random'}: {test.folder.name} {test.name}" for test in tests]
    (LOGS / "times.txt").write_text("\n".join(lines) + "\n")
    ran = [test for test in tests if test.runs]
    random, failed = [test for test in ran if test.is_random], [test for test in ran if test.failures]
    print(f"\n{sum(test.runs for test in random)} runs of {len(random)} random tests, and one of {len(ran) - len(random)} others. {sum(test.failures for test in failed)} runs of {len(failed)} tests failed")
    if len(ran) < len(tests):
        print(f"There was no time for {len(tests) - len(ran)} tests")
    for test in failed:
        print(f"{test.failures:5} of {test.runs} runs of {test.name}")
    print(f"All times are in {LOGS / 'times.txt'}")
    sys.exit(bool(failed))


main()
