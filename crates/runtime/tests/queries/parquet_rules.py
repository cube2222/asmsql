"""Checks a Parquet file against the rules of the format, from its bytes. Readers forgive a lot, so they can't show that a file is right.

The rules are in https://github.com/apache/parquet-format, mostly in LogicalTypes.md, PageIndex.md, BloomFilter.md and parquet.thrift. The numbers of fields and types are those of parquet.thrift."""

import struct

BOOLEAN, INT32, INT64, INT96, FLOAT, DOUBLE, BYTE_ARRAY, FIXED = range(8)
REQUIRED, OPTIONAL, REPEATED = 0, 1, 2
PLAIN, RLE, DELTA_BINARY_PACKED, DELTA_LENGTH, DELTA_BYTES, RLE_DICTIONARY, SPLIT = 0, 3, 5, 6, 7, 8, 9

# Which types can have which encodings. The levels aren't meant by that.
ENCODINGS = {
    PLAIN: set(range(8)),
    RLE: {BOOLEAN},
    DELTA_BINARY_PACKED: {INT32, INT64},
    DELTA_LENGTH: {BYTE_ARRAY},
    DELTA_BYTES: {BYTE_ARRAY, FIXED},
    RLE_DICTIONARY: set(range(8)) - {BOOLEAN},
    SPLIT: {INT32, INT64, FLOAT, DOUBLE, FIXED},
}


class Thrift:
    """Reads structs of the compact protocol, as a dictionary with the number of each field."""

    def __init__(self, data, at):
        self.data, self.at = data, at

    def byte(self):
        self.at += 1
        return self.data[self.at - 1]

    def varint(self):
        number = shift = 0
        while True:
            byte = self.byte()
            number |= (byte & 0x7F) << shift
            shift += 7
            if byte < 0x80:
                return number

    def zigzag(self):
        number = self.varint()
        return number >> 1 ^ -(number & 1)

    def value(self, kind):
        if kind in (1, 2):
            return kind == 1
        if kind == 3:
            return struct.unpack("b", bytes([self.byte()]))[0]
        if kind in (4, 5, 6):
            return self.zigzag()
        if kind == 8:
            length = self.varint()
            self.at += length
            return self.data[self.at - length : self.at]
        if kind == 9:
            first = self.byte()
            count = self.varint() if first >> 4 == 15 else first >> 4
            of = first & 15
            return [self.byte() == 1 if of in (1, 2) else self.value(of) for _ in range(count)]
        assert kind == 12, f"type {kind} in thrift"
        return self.struct()

    def struct(self):
        fields, number = {}, 0
        while (first := self.byte()) != 0:
            number = number + (first >> 4) if first >> 4 else self.zigzag()
            assert number not in fields
            fields[number] = self.value(first & 15)
        return fields


def digits_of(length):
    """How many digits always fit in a signed number with so many bytes."""
    return len(str(2 ** (8 * length - 1) - 1)) - 1


def check_leaf(element):
    """What a column says about its type, in the new way and in the old one, which has to be there as well."""
    type, length, old, logical = element[1], element.get(2), element.get(6), element.get(10, {})
    assert (length is not None) == (type == FIXED) and length != 0
    assert len(logical) <= 1
    if not logical:
        # Intervals only have an old one.
        assert old is None or old == 21 and (type, length) == (FIXED, 12)
        return
    [(kind, detail)] = logical.items()
    if kind != 5:
        assert 7 not in element and 8 not in element
    if kind in (1, 12):
        assert (type, old) == (BYTE_ARRAY, {1: 0, 12: 19}[kind])
    elif kind == 5:
        scale, digits = detail[1], detail[2]
        assert (old, element[7], element[8]) == (5, scale, digits)
        most = {INT32: 9, INT64: 18, FIXED: digits_of(length or 1)}[type]
        assert 1 <= digits <= most and 0 <= scale <= digits, f"{digits} digits, {scale} of them after the point, in type {type} with {length} bytes"
    elif kind == 6:
        assert (type, old) == (INT32, 6)
    elif kind in (7, 8):
        assert isinstance(detail[1], bool)
        [unit] = detail[2]
        # Milliseconds, microseconds and nanoseconds. There's no old way for the last one.
        expected = {7: [(INT32, 7), (INT64, 8), (INT64, None)], 8: [(INT64, 9), (INT64, 10), (INT64, None)]}[kind]
        assert (type, old) == expected[unit - 1], f"unit {unit} of {kind}: type {type}, and {old} in the old way"
    elif kind == 10:
        bits, is_signed = detail[1], detail[2]
        assert type == (INT64 if bits == 64 else INT32) and old == {8: 0, 16: 1, 32: 2, 64: 3}[bits] + (15 if is_signed else 11)
    else:
        raise AssertionError(f"nothing is known about the type {kind}")


def leaves_of(schema):
    """The type, the path and the element of all columns with values."""
    root, at, leaves = schema[0], 1, []
    assert 3 not in root

    def element(path, repetition=OPTIONAL):
        nonlocal at
        this = schema[at]
        assert this[3] == repetition
        at += 1
        path = path + [this[4]]
        if 5 not in this:
            check_leaf(this)
            leaves.append((path, this))
            return this
        assert 1 not in this and this[5] >= 1
        if this.get(6) == 1:
            # Only the keys of a map always have to be there.
            assert this[10] == {2: {}} and this[5] == 1
            middle = schema[at]
            at += 1
            assert middle[4] == b"key_value" and middle[3] == REPEATED and middle[5] == 2 and not {1, 6, 10} & set(middle)
            key, value = element(path + [b"key_value"], REQUIRED), element(path + [b"key_value"])
            assert (key[4], value[4]) == (b"key", b"value")
            return this
        if 6 not in this and 10 not in this:
            # Nothing says that it's a struct, and each field has a name.
            fields = [element(path) for _ in range(this[5])]
            assert all(field[4] for field in fields) and len({field[4] for field in fields}) == len(fields)
            return this
        # Lists have three levels, whose names are given as well.
        assert (this.get(6), this.get(10)) == (3, {3: {}}) and this[5] == 1
        middle = schema[at]
        at += 1
        assert middle[4] == b"list" and middle[3] == REPEATED and middle[5] == 1 and not {1, 6, 10} & set(middle)
        value = element(path + [b"list"])
        assert value[4] == b"element"
        return this

    for _ in range(root[5]):
        element([])
    assert at == len(schema)
    return leaves


def check_pages(data, start, metadata, type):
    """Every page of a column. Returns where those with values start, how long they are, and how many values they have."""
    at, values, uncompressed, used, dictionary, pages = start, 0, 0, set(), None, []
    while at < start + metadata[7]:
        reader = Thrift(data, at)
        header = reader.struct()
        if header[1] == 2:
            assert at == start == metadata[11] and header[7][2] == PLAIN
            dictionary = header[7][1]
            used.add(PLAIN)
        else:
            if values == 0:
                assert at == metadata[9]
            assert header[1] == 0
            count, encoding, definition, repetition = (header[5][field] for field in (1, 2, 3, 4))
            assert definition == repetition == RLE and type in ENCODINGS[encoding] and (encoding != RLE_DICTIONARY or dictionary is not None)
            used |= {encoding, RLE}
            values += count
            pages.append((at, reader.at - at + header[3], count))
        assert metadata[4] != 0 or header[2] == header[3]
        uncompressed += reader.at - at + header[2]
        at = reader.at + header[3]
    assert (at, values, uncompressed) == (start + metadata[7], metadata[5], metadata[6])
    assert used == set(metadata[2]), f"the encodings {used}, but the column says {metadata[2]}"
    assert (dictionary is None) == (11 not in metadata)
    return pages


def is_unsigned(element):
    """Whether these are numbers of 32 or 64 bits without a sign."""
    return element.get(6) in (13, 14)


def bound(data, element):
    """A value from the statistics."""
    type = element[1]
    if is_unsigned(element):
        return int.from_bytes(data, "little")
    if type == FIXED:
        return int.from_bytes(data, "big", signed=True)
    formats = {BOOLEAN: "<b", INT32: "<i", INT64: "<q", FLOAT: "<f", DOUBLE: "<d"}
    return struct.unpack(formats[type], data)[0] if type in formats else data


def check_index(data, chunk, pages, element, is_flat, rows):
    """What the end of the file says about these pages. Returns the first row of each, and its smallest and largest value, or `None` if it has none."""
    reader = Thrift(data, chunk[4])
    places = reader.struct()[1]
    assert reader.at == chunk[4] + chunk[5]
    assert [(place[1], place[2]) for place in places] == [page[:2] for page in pages]
    first_rows = [place[3] for place in places]
    assert first_rows[0] == 0 and all(a < b for a, b in zip(first_rows, first_rows[1:] + [rows]))
    if is_flat:
        assert [end - start for start, end in zip(first_rows, first_rows[1:] + [rows])] == [page[2] for page in pages]
    if 6 not in chunk:
        return first_rows, None
    reader = Thrift(data, chunk[6])
    index = reader.struct()
    assert reader.at == chunk[6] + chunk[7]
    are_empty, nulls = index[1], index[5]
    assert len(are_empty) == len(index[2]) == len(index[3]) == len(nulls) == len(pages)
    assert sum(nulls) == chunk[3][12][3] and all((count == page[2]) == is_empty for count, page, is_empty in zip(nulls, pages, are_empty))
    bounds = [None if is_empty else (bound(low, element), bound(high, element)) for is_empty, low, high in zip(*(index[field] for field in (1, 2, 3)))]
    known = [pair for pair in bounds if pair]
    pairs = list(zip(known, known[1:]))
    rises = all(a[0] <= b[0] and a[1] <= b[1] for a, b in pairs)
    falls = all(a[0] >= b[0] and a[1] >= b[1] for a, b in pairs)
    assert index[4] == (1 if rises else 2 if falls else 0), f"order {index[4]} of {bounds}"
    return first_rows, bounds


def filter_of(data, metadata):
    """The Bloom filter of a column, as a function that says whether a value with this hash may be there."""
    if 14 not in metadata:
        return None
    reader = Thrift(data, metadata[14])
    header = reader.struct()
    assert header == {1: header[1], 2: {1: {}}, 3: {1: {}}, 4: {1: {}}} and reader.at + header[1] == metadata[14] + metadata[15]
    # Some readers insist on that.
    assert header[1] >= 32 and header[1] & header[1] - 1 == 0
    words = struct.unpack_from(f"<{header[1] // 4}I", data, reader.at)
    salts = [0x47B6137B, 0x44974D91, 0x8824AD5B, 0xA2B7289D, 0x705495C7, 0x2DF1424B, 0x9EFC4947, 0x5C6BFB31]

    def may_have(hash):
        block = (hash >> 32) * (len(words) // 8) >> 32
        return all(words[8 * block + place] >> ((hash * salt & 0xFFFFFFFF) >> 27) & 1 for place, salt in enumerate(salts))

    return may_have


def check(path):
    """Returns the path, what [check_index] does, and the element, for each row group and column. For the same with `"bounds"`, it's those of the whole
    column, and with `"filter"`, its [Bloom filter](filter_of)."""
    data = open(path, "rb").read()
    length = int.from_bytes(data[-8:-4], "little")
    assert data[:4] == data[-4:] == b"PAR1"
    reader = Thrift(data, len(data) - 8 - length)
    footer = reader.struct()
    assert reader.at == len(data) - 8
    leaves = leaves_of(footer[2])
    # Without these, nobody knows how the bounds were compared.
    assert footer[7] == [{1: {}}] * len(leaves)
    assert footer[3] == sum(group[3] for group in footer[4])
    end, indexes = 4, {}
    for number, group in enumerate(footer[4]):
        assert len(group[1]) == len(leaves)
        assert group[2] == sum(chunk[3][6] for chunk in group[1]) and group[6] == sum(chunk[3][7] for chunk in group[1])
        for place, (chunk, (names, element)) in enumerate(zip(group[1], leaves)):
            metadata = chunk[3]
            where = f"{path}, {b'.'.join(names).decode()}"
            try:
                assert (metadata[1], metadata[3]) == (element[1], names)
                start = metadata.get(11, metadata[9])
                assert start >= end
                pages = check_pages(data, start, metadata, element[1])
                is_flat = metadata[5] == group[3] and (b"list", b"element") not in zip(names, names[1:])
                indexes[number, place] = (names, *check_index(data, chunk, pages, element, is_flat, group[3]), element)
                end = start + metadata[7]
                statistics = metadata[12]
                # These are for programs that don't know how to compare them.
                assert 1 not in statistics and 2 not in statistics
                bounds = indexes[number, place, "bounds"] = [statistics[field] for field in (6, 5) if field in statistics]
                sizes = {BOOLEAN: 1, INT32: 4, FLOAT: 4, INT64: 8, DOUBLE: 8, FIXED: element.get(2)}
                assert all(len(bound) == sizes.get(element[1], len(bound)) for bound in bounds)
                assert not bounds or element.get(6) != 21, "intervals have no order"
                indexes[number, place, "filter"] = filter_of(data, metadata)
            except AssertionError as error:
                raise AssertionError(f"{where}: {error}") from error
        # The Bloom filters of a row group come right after its columns.
        for metadata in (chunk[3] for chunk in group[1] if 14 in chunk[3]):
            assert metadata[14] == end
            end += metadata[15]
    # The bounds of all pages come right after the last row group, then all places, and then the footer.
    for field in (6, 4):
        for chunk in (chunk for group in footer[4] for chunk in group[1] if field in chunk):
            assert chunk[field] == end
            end += chunk[field + 1]
    assert end == len(data) - 8 - length
    return indexes
