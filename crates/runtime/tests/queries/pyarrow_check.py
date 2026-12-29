"""Checks Parquet files that COPY has written against the rules of the format, reads them, compares what they say about their columns with the values, and writes them again next to
them: <file>..."""

import sys

import pyarrow as pa
import pyarrow.compute as pc
import pyarrow.parquet as pq

import parquet_rules


def physical(values):
    """The numbers that a file has for dates and timestamps, and texts instead of JSON."""
    type = values.type
    if isinstance(type, pa.BaseExtensionType):
        return pa.chunked_array([chunk.storage for chunk in values.chunks], type.storage_type)
    if pa.types.is_date32(type):
        return values.cast(pa.int32())
    return values.cast(pa.int64()) if pa.types.is_temporal(type) else values


for path in sys.argv[1:]:
    parquet_rules.check(path)
    file = pq.ParquetFile(path)
    table = file.read()
    # 24:00:00 is a time for DuckDB and for us, but not here.
    table.select([field.name for field in table.schema if "time64" not in str(field.type)]).validate(full=True)
    assert table.num_rows == file.metadata.num_rows
    for number in range(file.num_row_groups):
        group, rows = file.metadata.row_group(number), file.read_row_group(number)
        assert group.num_rows == rows.num_rows, path
        places = {name: rows.schema.get_field_index(name) for name in rows.schema.names}
        for column in map(group.column, range(group.num_columns)):
            if column.path_in_schema not in places:
                continue
            values, statistics = rows.column(places[column.path_in_schema]), column.statistics
            where = f"{path}, row group {number}, {column.path_in_schema} ({values.type})"
            assert statistics.null_count == values.null_count, where
            if not statistics.has_min_max:
                has_nan = pa.types.is_floating(values.type) and pc.any(pc.is_nan(values)).as_py()
                # Intervals are bytes here, and have no order.
                has_no_order = pa.types.is_binary(values.type) or values.type == pa.binary(12)
                assert has_nan or values.null_count == len(values) or has_no_order, where
                continue
            found = pc.min_max(physical(values)).as_py()
            is_decimal = pa.types.is_decimal(values.type)
            said = (statistics.min, statistics.max) if is_decimal else (statistics.min_raw, statistics.max_raw)
            if pa.types.is_uint64(values.type):
                # They are the same bits, but it returns them with a sign.
                said = tuple(bound % 2**64 for bound in said)
            as_bytes = lambda value: value.encode() if isinstance(value, str) else value
            said, found = [tuple(map(as_bytes, pair)) for pair in (said, (found["min"], found["max"]))]
            # Longer texts are cut.
            assert said == found or isinstance(found[1], bytes) and max(map(len, found)) > 256 and said[0] <= found[0] and said[1] >= found[1], f"{where}: {said} and {found}"
    pq.write_table(table, path + ".again.parquet", compression="none", use_dictionary=False)
