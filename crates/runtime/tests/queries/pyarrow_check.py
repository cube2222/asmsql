"""Checks Parquet files that COPY has written against the rules of the format, reads them, compares what they say about their columns and pages with the values, and writes them again
next to them: <file>..."""

import decimal
import sys

import pyarrow as pa
import pyarrow.compute as pc
import pyarrow.parquet as pq

import parquet_rules

# As many digits as decimals can have.
decimal.getcontext().prec = 38


def physical(values):
    """The numbers that a file has for dates and timestamps."""
    type = values.type
    if pa.types.is_date32(type):
        return values.cast(pa.int32())
    return values.cast(pa.int64()) if pa.types.is_temporal(type) else values


def innermost(values, names):
    """The values without the structs and lists around them, given the rest of their path. If one of these is missing, its values are missing as well."""
    while names:
        if pa.types.is_struct(values.type):
            values = pc.struct_field(values, [values.type.get_field_index(names[0].decode())])
            names = names[1:]
        else:
            values = pc.list_flatten(values)
            names = names[2:]
    return values


def bounds_of(values, element):
    """The smallest and the largest value, as numbers or bytes."""
    found = pc.min_max(physical(values)).as_py().values()
    if pa.types.is_decimal(values.type):
        return [value and int(value.scaleb(values.type.scale)) for value in found]
    return [value.encode() if isinstance(value, str) else value for value in found]


def is_fine(bounds, found, longest):
    """Whether these are the bounds of the values. Longer texts are cut."""
    if isinstance(found[0], bytes) and max(map(len, found)) > longest:
        return max(map(len, bounds)) <= longest and bounds[0] <= found[0] and bounds[1] >= found[1]
    return list(bounds) == found


for path in sys.argv[1:]:
    indexes = parquet_rules.check(path)
    table = pq.read_table(path)
    # 24:00:00 is a time for DuckDB and for us, but not here.
    table.select([field.name for field in table.schema if "time64" not in str(field.type)]).validate(full=True)
    # JSON is only text there, because PyArrow can't take it out of lists.
    file = pq.ParquetFile(path, arrow_extensions_enabled=False)
    assert table.num_rows == file.metadata.num_rows
    for number in range(file.num_row_groups):
        group, rows = file.metadata.row_group(number), file.read_row_group(number)
        assert group.num_rows == rows.num_rows, path
        for place in range(group.num_columns):
            column, (names, first_rows, pages, element) = group.column(place), indexes[number, place]
            around = rows.column(rows.schema.get_field_index(names[0].decode()))
            values, statistics = innermost(around, names[1:]), column.statistics
            where = f"{path}, row group {number}, {column.path_in_schema} ({values.type})"
            # Without a value, there can still be a list or a struct.
            assert statistics.null_count == column.num_values - pc.count(values).as_py(), where
            has_nan = pa.types.is_floating(values.type) and pc.any(pc.is_nan(values)).as_py()
            # Intervals are bytes here, and have no order. A text can have no larger one that's short enough.
            may_be_unknown = has_nan or element.get(6) == 21 or element[1] == parquet_rules.BYTE_ARRAY
            assert statistics.has_min_max or may_be_unknown or pc.count(values).as_py() == 0, where
            if statistics.has_min_max:
                said = [parquet_rules.bound(bound, element) for bound in indexes[number, place, "bounds"]]
                found = bounds_of(values, element)
                assert is_fine(said, found, 256), f"{where}: {said} and {found}"
            assert pages is not None or may_be_unknown, where
            for start, end, page in zip(first_rows, first_rows[1:] + [group.num_rows], pages or []):
                found = bounds_of(innermost(around.slice(start, end - start), names[1:]), element)
                assert found == [None, None] if page is None else is_fine(page, found, 64), f"{where}: a page says {page}, but it has {found}"
    pq.write_table(table, path + ".again.parquet", compression="none", use_dictionary=False)
