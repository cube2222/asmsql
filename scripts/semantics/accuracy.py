#!/usr/bin/env -S uv run --quiet --no-project --script
# /// script
# dependencies = ["mpmath"]
# ///
"""How far our `sin`, `ln`, `power` and so on are away from the exact results, in units of the last digit. 0.5 would be perfect.

    scripts/semantics/accuracy.py [how many random numbers for each function]

It calculates the same as the compiler's test `print_results`, but with many more digits.
"""
import collections, math, os, pathlib, struct, subprocess, sys, tempfile
import mpmath
from mpmath import mpf

ROOT = pathlib.Path(__file__).resolve().parents[2]
# Enough for the closest float to a multiple of pi, and for the sine of the largest float.
mpmath.mp.prec = 1400


def exact(name, arguments):
    x = arguments[0]
    if name == "cbrt":
        return mpmath.sign(x) * mpmath.cbrt(abs(x))
    if name.startswith("log"):
        return mpmath.log(x) / mpmath.log(int(name[3:]))
    return getattr(mpmath, name)(*arguments)


def distance(ours, theirs):
    """In units of the last digit of the result, or of the smallest float."""
    if math.isinf(ours):
        # The first number that's rounded to infinity.
        limit = mpf(2) ** 1024 - mpf(2) ** 970
        return 0.5 if abs(theirs) >= limit and (theirs > 0) == (ours > 0) else math.inf
    unit = math.ulp(float(theirs)) if abs(theirs) < mpf(sys.float_info.max) else math.ulp(sys.float_info.max)
    return float(abs(mpf(ours) - theirs) / mpf(unit))


def main():
    count = sys.argv[1] if len(sys.argv) > 1 else "20000"
    with tempfile.NamedTemporaryFile("r") as results:
        command = ["cargo", "test", "--workspace", "--lib", "--quiet", "--", "--ignored", "math::tests::print_results"]
        subprocess.run([ROOT / "scripts/heavy.sh", *command], cwd=ROOT, check=True, stdout=subprocess.DEVNULL, env={**os.environ, "MATH_COUNT": count, "MATH_RESULTS": results.name})
        worst = collections.defaultdict(lambda: (0, None))
        for line in results:
            name, *bits = line.split()
            *arguments, ours = [struct.unpack(">d", bytes.fromhex(number))[0] for number in bits]
            # These are in the test `unusual_numbers`.
            if any(not math.isfinite(x) or x == 0 for x in arguments):
                continue
            worst[name] = max(worst[name], (distance(ours, exact(name, [mpf(x) for x in arguments])), arguments, ours), key=lambda one: one[0])
    for name, (most, arguments, ours) in sorted(worst.items()):
        print(f"{name:6} {most:.3f}   {name}({', '.join(map(repr, arguments))}) = {ours!r}")


main()
