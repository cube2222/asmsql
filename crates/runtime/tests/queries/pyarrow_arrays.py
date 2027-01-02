"""Parquet files with arrays, which Arrow calls lists of a fixed size. Prints what PyArrow and Polars read from `ours.parquet`, and writes others with the same values: <directory>"""

import sys

import polars as pl
import pyarrow as pa
import pyarrow.parquet as pq

directory = sys.argv[1]
ours = f"{directory}/ours.parquet"
table = pq.read_table(ours)
table.validate(full=True)
for field in [*table.schema, *pq.read_table(f"{directory}/interval.parquet").schema]:
    print(f"{field.name}: {field.type}")
print(table.to_pylist()[0])
print(pl.read_parquet(ours, columns=["v", "d"]).schema)
assert pl.read_parquet(ours).to_arrow()["v"].to_pylist() == table["v"].to_pylist()

pq.write_table(table, f"{directory}/pyarrow.parquet")
pl.read_parquet(ours, columns=["id", "v", "d"]).write_parquet(f"{directory}/polars.parquet")
# The same lists, without anything that says how long they are.
pq.write_table(table, f"{directory}/lists.parquet", store_schema=False)


# Files whose two schemas contradict each other: lists of any length with the schema of arrays, other columns, and something that isn't a schema. PyArrow doesn't write a wrong one, so it gets another
# name first.
def with_schema_of(name, table, other):
    path = f"{directory}/{name}.parquet"
    schema = b"AAAA/////w=="
    if other is not None:
        pq.write_table(other, path)
        schema = pq.ParquetFile(path).metadata.metadata[b"ARROW:schema"]
    pq.write_table(table.replace_schema_metadata({"arrow:schema": schema}), path)
    with open(path, "rb") as file:
        content = file.read()
    with open(path, "wb") as file:
        file.write(content.replace(b"ARROW:schema", b"other:schema").replace(b"arrow:schema", b"ARROW:schema"))


fixed = pa.list_(pa.float32(), 3)
lists = pa.table({"id": [1, 2, 3, 4], "v": pa.array([[1, 2, 3], [1, 2], [1, None, 3], None], type=pa.list_(pa.float32()))})
arrays = pa.table({"id": [1], "v": pa.array([[1, 2, 3]], type=fixed)})
with_schema_of("wrong_length", lists, arrays)
with_schema_of("other_columns", lists, pa.table({"v": arrays["v"]}))
with_schema_of("other_types", lists, pa.table({"id": arrays["v"], "v": ["a"]}))
with_schema_of("no_schema", lists, None)
