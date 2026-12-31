"""Writes Parquet files with bytes of a fixed length in several ways: <output directory>. The values are the same every time."""

import random
import sys
from itertools import accumulate

import pyarrow as pa
import pyarrow.parquet as pq

ROWS = 20_000
random.seed(8)


def fixed(size, values):
    return pa.array(values, type=pa.binary(size))


# A hash for each row, and shorter and longer ones that some rows share.
hashes = [random.randbytes(20) for _ in range(ROWS)]
codes = [b"EUR", b"PLN", b"USD", b"\0\0\0", b"\xff\xff\xff", None]
few = [random.randbytes(13) for _ in range(6)] + [None]
lists = [[hashes[i - j][:16] for j in range(i % 4)] for i in range(ROWS)]
table = pa.table(
    {
        "id": pa.array(range(ROWS)),
        "hash": fixed(20, [value if i % 11 else None for i, value in enumerate(hashes)]),
        "sorted": fixed(20, sorted(hashes)),
        "code": fixed(3, [random.choice(codes) for _ in range(ROWS)]),
        "few": fixed(13, [random.choice(few) for _ in range(ROWS)]),
        "one": fixed(1, [bytes([i % 256]) for i in range(ROWS)]),
        "long": fixed(300, [hashes[i // 3] * 15 for i in range(ROWS)]),
        "s": pa.StructArray.from_arrays([fixed(20, hashes[::-1])], names=["hash"]),
        "l": pa.ListArray.from_arrays(
            pa.array(accumulate((len(values) for values in lists), initial=0), type=pa.int32()),
            fixed(16, [value for values in lists for value in values]),
        ),
    }
)
columns = ["hash", "sorted", "code", "few", "one", "long"]
variants = {
    "default": dict(),
    "index": dict(write_page_index=True, data_page_size=2000, write_batch_size=100, row_group_size=7000, bloom_filter_options={"hash": True}, use_dictionary=["few", "code"]),
    "split": dict(use_dictionary=False, column_encoding={name: "BYTE_STREAM_SPLIT" for name in columns}, data_page_size=900, write_batch_size=77),
    "delta": dict(use_dictionary=False, column_encoding={name: "DELTA_BYTE_ARRAY" for name in columns}, data_page_version="2.0", row_group_size=3000),
    "plain": dict(use_dictionary=False, write_statistics=False, compression="none"),
    "zstd": dict(use_dictionary=False, compression="zstd", data_page_size=1 << 20),
}
for name, options in variants.items():
    pq.write_table(table, f"{sys.argv[1]}/{name}.parquet", **options)
