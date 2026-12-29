"""Checks Parquet files that COPY has written against the rules of the format, reads them, compares what they say about their columns with the values, and writes them again next to
them: <file>..."""

import decimal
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


# As many digits as decimals can have.
decimal.getcontext().prec = 38


def as_bytes(value):
    return value.encode() if isinstance(value, str) else value


def without_lists(values):
    """The values of all lists, one after the other."""
    if pa.types.is_list(values.type) and "extension" in str(values.type):
        # That's JSON, which PyArrow can't take out of lists.
        def texts(items):
            for item in items:
                yield from texts(item) if isinstance(item, list) else [item]

        return pa.chunked_array([pa.array(list(texts(values.to_pylist())), pa.string())])
    while pa.types.is_list(values.type):
        values = pc.list_flatten(values)
    return values


def check_pages(values, index, where):
    """The bounds of each page have to be those of its values."""
    first_rows, bounds, element = index
    if bounds is None:
        values = without_lists(values)
        has_nan = pa.types.is_floating(values.type) and pc.any(pc.is_nan(values)).as_py()
        # Intervals have no order, and texts sometimes no larger one that's short enough.
        assert has_nan or element.get(6) == 21 or element[1] == parquet_rules.BYTE_ARRAY, where
        return
    for start, end, bound in zip(first_rows, first_rows[1:] + [len(values)], bounds):
        page = physical(without_lists(values.slice(start, end - start)))
        found = [as_bytes(value) for value in pc.min_max(page).as_py().values()]
        if pa.types.is_decimal(page.type) and bound:
            found = [int(value.scaleb(page.type.scale)) for value in found]
        if bound is None:
            assert found == [None, None], where
        elif isinstance(bound[0], bytes) and max(map(len, found)) > 64:
            assert max(map(len, bound)) <= 64 and bound[0] <= found[0] and bound[1] >= found[1], where
        else:
            assert list(bound) == found, f"{where}: a page says {bound}, but it has {found}"


for path in sys.argv[1:]:
    indexes = parquet_rules.check(path)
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
            check_pages(rows.column(places[column.path_in_schema.split(".")[0]]), indexes[number, column.path_in_schema], f"{path}, row group {number}, {column.path_in_schema}")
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
            said, found = [tuple(map(as_bytes, pair)) for pair in (said, (found["min"], found["max"]))]
            # Longer texts are cut.
            assert said == found or isinstance(found[1], bytes) and max(map(len, found)) > 256 and said[0] <= found[0] and said[1] >= found[1], f"{where}: {said} and {found}"
    pq.write_table(table, path + ".again.parquet", compression="none", use_dictionary=False)
