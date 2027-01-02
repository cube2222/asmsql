"""Prints what PyArrow reads from `ours.parquet` and `with_arrays.parquet`, and writes the first one again: <directory>"""

import sys

import pyarrow.parquet as pq

directory = sys.argv[1]
for name in ["ours", "with_arrays"]:
    table = pq.read_table(f"{directory}/{name}.parquet")
    table.validate(full=True)
    for field in table.schema:
        print(f"{name}.{field.name}: {field.type}")
    print(name, table.to_pylist()[1])
pq.write_table(pq.read_table(f"{directory}/ours.parquet"), f"{directory}/pyarrow.parquet")
