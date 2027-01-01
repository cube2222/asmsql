#!/usr/bin/env python3
"""Writes the files that the tests of `crates/vortex` read: small Vortex files from the official library in three versions and from DuckDB, and next to each one a
Parquet file with the values that the official library reads from it.

    scripts/vortex_files.py <folder for packages, about 1 GB> [part of a name]

It needs `uv`. The files with encodings that the library never chooses on its own are from `scripts/vortex_encodings`, a small program in Rust that compiles for
some minutes. With a part of a name, only these files are written. Their values are the same each time, but version 0.54 writes its columns in
another order.
"""

import os
import subprocess
import sys

FILES = os.path.join(os.path.dirname(os.path.abspath(__file__)), "../crates/vortex/tests/files")

# What each environment has. The last frozen format before 1.0 is from 0.36, and everything since then has to stay readable.
PACKAGES = {
    "0.36.0": ["vortex-data==0.36.0", "pyarrow<24"],
    "0.54.0": ["vortex-data==0.54.0", "pyarrow<24", "typing-extensions", "substrait==0.23.0"],
    "0.99.0": ["vortex-data==0.99.0", "pyarrow", "duckdb==2.0.1"],
}


def main():
    packages, only = os.path.abspath(sys.argv[1]), sys.argv[2] if len(sys.argv) > 2 else ""
    os.makedirs(FILES, exist_ok=True)
    for version, names in PACKAGES.items():
        folder = f"{packages}/v{version}"
        if not os.path.exists(folder):
            subprocess.run(["uv", "venv", "--quiet", "--python", "3.11", folder], check=True)
            subprocess.run(["uv", "pip", "install", "--quiet", *names], check=True, env={**os.environ, "VIRTUAL_ENV": folder})
    program = f"{packages}/encodings"
    source = os.path.join(os.path.dirname(os.path.abspath(__file__)), "vortex_encodings")
    if only in "encodings blocks":
        subprocess.run(["cargo", "run", "--release", "--quiet", "--manifest-path", f"{source}/Cargo.toml", "--target-dir", program, "--", FILES], check=True)
    for version in PACKAGES:
        subprocess.run([f"{packages}/v{version}/bin/python", "-I", os.path.abspath(__file__), "--write", version, only], check=True)
    # The newest version reads all of them, as it has to.
    subprocess.run([f"{packages}/v0.99.0/bin/python", "-I", os.path.abspath(__file__), "--read", only], check=True)


# ---- What's in them ----


class Random:
    """The same numbers in every version of Python."""

    def __init__(self, seed):
        self.state = seed

    def next(self):
        self.state = (self.state + 0x9E3779B97F4A7C15) % 2**64
        z = self.state
        z = (z ^ z >> 30) * 0xBF58476D1CE4E5B9 % 2**64
        z = (z ^ z >> 27) * 0x94D049BB133111EB % 2**64
        return z ^ z >> 31

    def below(self, n):
        return self.next() % n


WORDS = "the quick brown fox jumps over lazy dogs while seven wizards quietly mix strange potions near old wooden bridges".split()


def with_nulls(values, random, one_in):
    return [None if random.below(one_in) == 0 else value for value in values]


def runs(count, random, longest, value):
    values = []
    while len(values) < count:
        values += [value()] * (1 + random.below(longest))
    return values[:count]


def url(random):
    host = ["example.com", "shop.example.org", "news.example.net"][random.below(3)]
    return f"https://{host}/{WORDS[random.below(len(WORDS))]}/{WORDS[random.below(len(WORDS))]}?id={random.below(100000)}"


def sentence(random, most):
    return " ".join(WORDS[random.below(len(WORDS))] for _ in range(random.below(most)))


def numbers(pa, count):
    """Whole numbers with every size, and shapes that lead to different encodings."""
    r = Random(1)
    columns = {}
    for bits in [8, 16, 32, 64]:
        columns[f"i{bits}"] = pa.array([r.next() % 2**bits - 2 ** (bits - 1) for _ in range(count)], getattr(pa, f"int{bits}")())
        columns[f"u{bits}"] = pa.array([r.next() % 2**bits for _ in range(count)], getattr(pa, f"uint{bits}")())
    columns |= {
        "sequence": pa.array([5 + 3 * i for i in range(count)], pa.int64()),
        "one_value": pa.array([42] * count, pa.int32()),
        "only_nulls": pa.array([None] * count, pa.int32()),
        "small": pa.array([r.below(1000) for _ in range(count)], pa.int32()),
        "far_away": pa.array([10**15 + r.below(5000) for _ in range(count)], pa.int64()),
        "around_zero": pa.array([r.below(200) - 100 for _ in range(count)], pa.int64()),
        "outliers": pa.array([r.next() % 2**62 if r.below(200) == 0 else r.below(16) for _ in range(count)], pa.int64()),
        "outliers_and_nulls": pa.array(with_nulls([r.next() % 2**30 if r.below(300) == 0 else r.below(64) for _ in range(count)], r, 5), pa.int32()),
        "few": pa.array([[7, 123456789, -5 * 10**12][r.below(3)] for _ in range(count)], pa.int64()),
        "few_and_nulls": pa.array(with_nulls([[7, 123456789, -5 * 10**12][r.below(3)] for _ in range(count)], r, 4), pa.int64()),
        "runs": pa.array(runs(count, r, 60, lambda: r.below(10**9)), pa.int64()),
        "runs_and_nulls": pa.array(runs(count, r, 60, lambda: None if r.below(4) == 0 else r.below(10**9)), pa.int64()),
        "short_runs": pa.array(runs(count, r, 9, lambda: r.below(50000)), pa.uint32()),
        "mostly_one": pa.array([r.below(10**6) if r.below(100) == 0 else 77 for _ in range(count)], pa.int64()),
        "mostly_nulls": pa.array([r.below(10**6) if r.below(50) == 0 else None for _ in range(count)], pa.int64()),
        "booleans": pa.array([r.below(2) == 0 for _ in range(count)], pa.bool_()),
        "booleans_and_nulls": pa.array(with_nulls([r.below(2) == 0 for _ in range(count)], r, 3), pa.bool_()),
        "boolean_runs": pa.array(runs(count, r, 400, lambda: r.below(2) == 0), pa.bool_()),
        "mostly_true": pa.array([r.below(200) != 0 for _ in range(count)], pa.bool_()),
    }
    return columns


def fractions(pa, count):
    """Floats and decimals."""
    import struct

    r = Random(2)
    special = [float("nan"), float("inf"), float("-inf"), -0.0, 5e-324]
    double = lambda: struct.unpack("<d", struct.pack("<Q", r.next()))[0]
    columns = {
        "price": pa.array([r.below(10**6) / 100 for _ in range(count)], pa.float64()),
        "price_and_nulls": pa.array(with_nulls([r.below(10**5) / 1000 for _ in range(count)], r, 6), pa.float64()),
        "price32": pa.array([r.below(10**4) / 10 for _ in range(count)], pa.float32()),
        "some_long": pa.array([r.next() / 2**64 if r.below(100) == 0 else r.below(5000) / 10 for _ in range(count)], pa.float64()),
        "between": pa.array([r.next() / 2**64 for _ in range(count)], pa.float64()),
        "between32": pa.array([r.next() / 2**64 for _ in range(count)], pa.float32()),
        "between_and_nulls": pa.array(with_nulls([1 + r.next() / 2**64 for _ in range(count)], r, 6), pa.float64()),
        "anything": pa.array([special[r.below(5)] if r.below(10) == 0 else double() for _ in range(count)], pa.float64()),
        "few": pa.array([[0.1, 2.5e300, -7.25][r.below(3)] for _ in range(count)], pa.float64()),
        "runs": pa.array(runs(count, r, 50, lambda: r.next() / 2**64), pa.float64()),
    }
    return columns


def decimals(pa, count):
    from decimal import Context, Decimal

    # Without that, everything is rounded to 28 digits.
    exact = Context(prec=80)
    r = Random(3)
    columns = {}
    for digits, scale in [(3, 1), (7, 2), (9, 0), (15, 2), (18, 9), (19, 4), (30, 10), (38, 0), (38, 38)]:
        most = 10 ** min(digits, 38)
        wide = lambda: (r.next() << 64 | r.next()) % (2 * most - 1) - most + 1
        columns[f"d{digits}_{scale}"] = pa.array([exact.scaleb(Decimal(wide()), -scale) for _ in range(count)], pa.decimal128(digits, scale))
    columns["small_in_38"] = pa.array(with_nulls([exact.scaleb(Decimal(r.below(10**6) - 500000), -3) for _ in range(count)], r, 7), pa.decimal128(38, 3))
    columns["prices"] = pa.array([exact.scaleb(Decimal(90000 + r.below(10**7)), -2) for _ in range(count)], pa.decimal128(15, 2))
    columns["few"] = pa.array([exact.scaleb(Decimal(100 * r.below(50)), -2) for _ in range(count)], pa.decimal128(15, 2))
    return columns


def moments(pa, count):
    r = Random(4)
    day, start = 86400, 1_600_000_000
    second = lambda: start + r.below(300 * day)
    columns = {
        "date": pa.array([19000 + r.below(2000) for _ in range(count)], pa.date32()),
        "date_ms": pa.array([(r.below(40000) - 10000) * day * 1000 for _ in range(count)], pa.date64()),
        "time_s": pa.array([r.below(day) for _ in range(count)], pa.time32("s")),
        "time_ms": pa.array([r.below(day * 1000) for _ in range(count)], pa.time32("ms")),
        "time_us": pa.array([r.below(day * 10**6) for _ in range(count)], pa.time64("us")),
        "time_ns": pa.array([r.below(day * 10**9) for _ in range(count)], pa.time64("ns")),
        "s": pa.array([second() for _ in range(count)], pa.timestamp("s")),
        "ms": pa.array([second() * 1000 + r.below(1000) for _ in range(count)], pa.timestamp("ms")),
        "us": pa.array([second() * 10**6 + r.below(10**6) for _ in range(count)], pa.timestamp("us")),
        "ns": pa.array([second() * 10**9 + r.below(10**9) for _ in range(count)], pa.timestamp("ns")),
        "before_1970": pa.array(with_nulls([-second() * 10**6 - r.below(10**6) for _ in range(count)], r, 9), pa.timestamp("us")),
        "with_zone": pa.array([second() * 10**6 for _ in range(count)], pa.timestamp("us", "UTC")),
        "in_warsaw": pa.array(with_nulls([second() * 1000 for _ in range(count)], r, 9), pa.timestamp("ms", "Europe/Warsaw")),
    }
    return columns


def texts(pa, count):
    r = Random(5)
    word = lambda: WORDS[r.below(len(WORDS))]
    columns = {
        "few": pa.array([word() for _ in range(count)], pa.string()),
        "few_and_nulls": pa.array(with_nulls([word() for _ in range(count)], r, 4), pa.string()),
        "runs": pa.array(runs(count, r, 90, lambda: word() + " and something that's longer than twelve bytes"), pa.string()),
        "one_value": pa.array(["always the same text"] * count, pa.string()),
        "urls": pa.array([url(r) for _ in range(count)], pa.string()),
        "sentences": pa.array(with_nulls([sentence(r, 15) for _ in range(count)], r, 8), pa.string()),
        "numbers": pa.array([str(r.next()) for _ in range(count)], pa.string()),
        "short": pa.array([hex(r.below(4096)) for _ in range(count)], pa.string()),
        "unicode": pa.array(["".join("aäß€語🦊\u0000 "[r.below(8)] for _ in range(r.below(12))) for _ in range(count)], pa.string()),
        "mostly_nulls": pa.array([url(r) if r.below(60) == 0 else None for _ in range(count)], pa.string()),
        "bytes": pa.array([r.next().to_bytes(8, "little")[: r.below(9)] for _ in range(count)], pa.binary()),
    }
    return columns


def nested(pa, count):
    r = Random(6)
    some = lambda make, most: [make() for _ in range(r.below(most))]
    number = lambda: None if r.below(9) == 0 else r.below(1000) - 500
    point = lambda: {"x": r.below(100), "name": None if r.below(5) == 0 else url(r), "deep": {"flag": r.below(2) == 0, "values": some(number, 4)}}
    point_type = pa.struct([("x", pa.int32()), ("name", pa.string()), ("deep", pa.struct([("flag", pa.bool_()), ("values", pa.list_(pa.int64()))]))])
    columns = {
        "numbers": pa.array(with_nulls([some(number, 6) for _ in range(count)], r, 8), pa.list_(pa.int32())),
        "floats": pa.array([some(lambda: r.below(1000) / 10, 5) for _ in range(count)], pa.list_(pa.float64())),
        "booleans": pa.array([some(lambda: r.below(2) == 0, 5) for _ in range(count)], pa.list_(pa.bool_())),
        "texts": pa.array(with_nulls([some(lambda: None if r.below(7) == 0 else sentence(r, 5), 5) for _ in range(count)], r, 8), pa.list_(pa.string())),
        "lists": pa.array([some(lambda: None if r.below(6) == 0 else some(number, 4), 4) for _ in range(count)], pa.list_(pa.list_(pa.int64()))),
        "three": pa.array(with_nulls([[r.below(100) / 4 for _ in range(3)] for _ in range(count)], r, 8), pa.list_(pa.float32(), 3)),
        "point": pa.array([point() for _ in range(count)], point_type),
        "maybe_point": pa.array(with_nulls([point() for _ in range(count)], r, 4), point_type),
        "points": pa.array([some(lambda: None if r.below(6) == 0 else point(), 4) for _ in range(count)], pa.list_(point_type)),
    }
    return columns


def maps(pa, count):
    r = Random(7)
    entry = lambda: {word: r.below(1000) if r.below(5) else None for word in sorted({WORDS[r.below(len(WORDS))] for _ in range(r.below(5))})}
    return {"map": pa.array([None if r.below(8) == 0 else list(entry().items()) for _ in range(count)], pa.map_(pa.string(), pa.int32()))}


def others(pa, count):
    """Types that only newer versions know."""
    r = Random(8)
    return {
        "uuid": pa.ExtensionArray.from_storage(pa.uuid(), pa.array([None if r.below(9) == 0 else (r.next() << 64 | r.next()).to_bytes(16, "big") for _ in range(count)], pa.binary(16))),
        "float16": pa.array([None if r.below(9) == 0 else r.below(1000) / 8 for _ in range(count)], pa.float16()),
        "nothing": pa.array([None] * count, pa.null()),
    }


def many_rows(pa, count):
    """Several zones and pieces, and values that differ between these."""
    r = Random(9)
    return {
        "id": pa.array([i // 3 for i in range(count)], pa.int64()),
        "zone": pa.array([i // 8192 for i in range(count)], pa.int32()),
        "text": pa.array([f"zone {i // 8192}" if r.below(50) else None for i in range(count)]),
        "price": pa.array([(i // 8192) * 1000 + r.below(8) / 4 for i in range(count)], pa.float64()),
    }


def many_texts(pa, count):
    """So many different ones that it's worth it to decode only some of them. And keys that can be null, because these get dictionaries: one with runs, and one without."""
    r = Random(10)
    pages = [f"https://{WORDS[r.below(18)]}.example.com/{WORDS[r.below(18)]}/{WORDS[r.below(18)]}?page={r.below(1000)}" for _ in range(count // 5)]
    page = with_nulls([pages[r.below(len(pages))] for _ in range(count)], r, 30)
    store = runs(count, r, 12, lambda: None if r.below(20) == 0 else 1 + 3 * r.below(40))
    numbers = [r.below(2**50) for _ in range(200)]
    account = with_nulls([numbers[r.below(len(numbers))] for _ in range(count)], r, 25)
    return {"page": pa.array(page), "store": pa.array(store, pa.int64()), "account": pa.array(account, pa.int64())}


# Which files there are: for each version, the name, the number of rows, and the columns. Files with the same name before the dot have the same values.
WRITTEN = {
    "0.36.0": {"small_numbers.0_36": (60, [numbers, fractions]), "small_texts.0_36": (100, [texts])},
    "0.54.0": {
        "small_numbers.0_54": (60, [numbers, fractions]),
        "small_texts.0_54": (100, [texts]),
        "small_moments.0_54": (50, [moments]),
        "small_nested.0_54": (50, [nested]),
    },
    # A block has 1,024 rows, and a zone 8,192.
    "0.99.0": {
        "numbers": (1100, [numbers]),
        "fractions": (300, [fractions]),
        "decimals": (60, [decimals]),
        "moments": (200, [moments]),
        "texts": (400, [texts]),
        "nested": (150, [nested]),
        "maps": (100, [maps]),
        "others": (100, [others]),
        "many_rows": (17000, [many_rows]),
        "many_texts": (4000, [many_texts]),
        "no_rows": (0, [numbers, texts, nested]),
    },
}


def write(version, only):
    import pyarrow as pa
    import vortex
    import vortex.io

    for name, (count, parts) in WRITTEN[version].items():
        if only not in name:
            continue
        columns = {}
        for part in parts:
            for column, values in part(pa, count).items():
                columns[column if column not in columns else f"{part.__name__}_{column}"] = values
        table = pa.table(columns)
        target = f"{FILES}/{name}.vortex"
        if version == "0.99.0":
            vortex.io.write(table.to_reader(), target)
        else:
            vortex.io.write(vortex.array(table), target)
    if version == "0.99.0":
        write_with_duckdb(only, pa)


def write_with_duckdb(only, pa):
    import duckdb

    if only not in "duckdb":
        return
    connection = duckdb.connect()
    connection.execute("INSTALL vortex; LOAD vortex")
    connection.execute("SET threads = 1")
    connection.execute(
        f"""COPY (
            SELECT i AS id, i % 7 AS few, hash(i) % 1000 AS small, (hash(i) % 100000) / 100.0 AS price, ((hash(i) % 1000000) / 100)::DECIMAL(15, 2) AS amount,
                DATE '2024-01-01' + (i % 400)::INTEGER AS day, TIMESTAMP '2024-01-01 12:00:00' + INTERVAL (hash(i) % 1000000) SECOND AS moment,
                CASE WHEN i % 5 > 0 THEN 'https://example.com/' || hash(i) END AS url, ['a', 'b', 'c'][1 + i % 3] AS letter, i % 3 = 0 AS flag,
                [i, NULL, i + 1] AS numbers, {{'a': i, 'b': 'text ' || i}} AS struct
            FROM range(300) AS t(i)
        ) TO '{FILES}/duckdb.vortex' (FORMAT vortex)"""
    )


def for_parquet(pa, ty):
    """The same type with the older ways to store texts and lists, because PyArrow can't write all of the newer ones."""
    of = lambda ty: for_parquet(pa, ty)
    if pa.types.is_string_view(ty):
        return pa.string()
    if pa.types.is_binary_view(ty):
        return pa.binary()
    if pa.types.is_list_view(ty) or pa.types.is_large_list_view(ty) or pa.types.is_list(ty):
        return pa.list_(of(ty.value_type))
    if pa.types.is_fixed_size_list(ty):
        return pa.list_(of(ty.value_type), ty.list_size)
    if pa.types.is_struct(ty):
        return pa.struct([pa.field(field.name, of(field.type), field.nullable) for field in ty])
    if pa.types.is_map(ty):
        return pa.map_(of(ty.key_type), of(ty.item_type))
    return ty


def read(only):
    import pyarrow as pa
    import pyarrow.parquet as pq
    import vortex

    written = set()
    for file in sorted(os.listdir(FILES)):
        if not file.endswith(".vortex") or only not in file:
            continue
        name = file.split(".")[0]
        table = vortex.open(f"{FILES}/{file}").to_arrow().read_all()
        # Parquet files don't have some of the types. These columns are left out here, and have tests of their own.
        kept = [field.name for field in table.schema if not (pa.types.is_null(field.type) or pa.types.is_float16(field.type))]
        table = table.select(kept)
        table = table.cast(pa.schema([pa.field(field.name, for_parquet(pa, field.type), field.nullable) for field in table.schema]))
        target = f"{FILES}/{name}.parquet"
        if name in written:
            # As text, NaN is the same as NaN.
            assert str(table.to_pylist()) == str(pq.read_table(target).to_pylist()), f"{file} has other values than the others with this name"
            continue
        written.add(name)
        pq.write_table(table, target, compression="zstd", compression_level=19)
        print(f"{name}: {table.num_rows} rows, {len(table.schema)} columns, {os.path.getsize(f'{FILES}/{file}')} and {os.path.getsize(target)} bytes")


if __name__ == "__main__":
    if sys.argv[1] == "--write":
        write(sys.argv[2], sys.argv[3])
    elif sys.argv[1] == "--read":
        read(sys.argv[2])
    else:
        main()
