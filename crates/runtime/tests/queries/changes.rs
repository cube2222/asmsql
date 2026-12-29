//! Replaces single numbers in a Parquet file while it's written, for tests with broken files. Everything else stays valid.

/// What a number in a file stands for.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash)]
pub enum Number {
    // The footer.
    FooterLen,
    SchemaLen,
    Children,
    PhysicalType,
    TypeLen,
    Repetition,
    Meaning,
    Digits,
    Scale,
    RowGroups,
    Chunks,
    RowGroupRows,
    CodecNumber,
    ChunkSize,
    FirstPage,
    DictionaryPage,
    Nulls,
    Bound,
    FilterStart,
    FilterLen,
    IndexStart,
    IndexLen,
    // Bloom filters.
    FilterBlocks,
    FilterKind,
    FilterWord,
    // Page indexes.
    IndexedPages,
    PageStart,
    PageLen,
    FirstRow,
    HasOnlyNulls,
    PageBound,
    PageNulls,
    // Page headers.
    PageType,
    UncompressedLen,
    CompressedLen,
    Values,
    DictionaryValues,
    Encoding,
    LevelEncoding,
    LevelsLen,
    /// Only in columns with lists or structs.
    Level,
    IsCompressed,
    // Content.
    RunsLen,
    Width,
    Run,
    RunValue,
    Code,
    BlockLen,
    Miniblocks,
    DeltaCount,
    First,
    LeastDelta,
    DeltaWidth,
    TextLen,
    SharedLen,
    // Snappy.
    SnappyLen,
    LiteralLen,
    CopyLen,
    CopyOffset,
    // zstd.
    FrameDescriptor,
    BlockKind,
    BlockSize,
    LiteralsKind,
    LiteralsFormat,
    Literals,
    CodesHeader,
    StreamLen,
    Sequences,
    Modes,
}

/// How to change a number.
#[derive(Clone, Copy, Debug)]
pub enum To {
    Value(i64),
    Plus(i64),
    Times(i64),
}

#[derive(Clone, Copy, Debug)]
pub struct Change {
    pub number: Number,
    /// Which one of its kind, in the order in which they are written.
    pub nth: usize,
    pub to: To,
}

/// The changes to make, and how many numbers of each kind there were so far.
#[derive(Default)]
pub struct Changes {
    /// If not, nothing is counted or changed. Looking for numbers in compressed data takes some time.
    pub is_active: bool,
    pub changes: Vec<Change>,
    pub seen: Vec<(Number, usize)>,
}

impl Changes {
    pub fn new(changes: Vec<Change>) -> Self {
        Changes { is_active: true, changes, seen: vec![] }
    }

    /// What to write for a number.
    pub fn apply(&mut self, number: Number, value: i64) -> i64 {
        if !self.is_active {
            return value;
        }
        let nth = match self.seen.iter_mut().find(|(seen, _)| *seen == number) {
            Some((_, count)) => {
                *count += 1;
                *count - 1
            }
            None => {
                self.seen.push((number, 1));
                0
            }
        };
        match self.changes.iter().find(|change| change.number == number && change.nth == nth) {
            Some(Change { to, .. }) => match to {
                To::Value(value) => *value,
                To::Plus(more) => value.wrapping_add(*more),
                To::Times(times) => value.wrapping_mul(*times),
            },
            None => value,
        }
    }

    /// The same for the numbers in compressed data. They keep their size, so whatever doesn't fit is cut off.
    pub fn apply_to(&mut self, fields: Vec<Bits>, data: &mut [u8]) {
        for Bits { number, start, len } in fields {
            let value = read_bits(data, start, len);
            let new = self.apply(number, value as i64) as u64;
            for bit in 0..len {
                let (byte, mask) = ((start + bit) / 8, 1 << ((start + bit) % 8));
                data[byte] = if new >> bit & 1 == 1 { data[byte] | mask } else { data[byte] & !mask };
            }
        }
    }
}

/// Where a number is, counting bits from the lowest one of the first byte.
pub struct Bits {
    number: Number,
    start: usize,
    len: usize,
}

fn read_bits(data: &[u8], start: usize, len: usize) -> u64 {
    (0..len).fold(0, |value, bit| value | (data[(start + bit) / 8] as u64 >> ((start + bit) % 8) & 1) << bit)
}

/// The numbers in valid data that Snappy compressed.
pub fn in_snappy(data: &[u8]) -> Vec<Bits> {
    let mut fields = vec![];
    let mut at = 0;
    // The length of the output has 7 bits in each byte.
    let len = data.iter().take_while(|byte| **byte >= 0x80).count() + 1;
    for byte in 0..len {
        fields.push(Bits { number: Number::SnappyLen, start: byte * 8, len: 7 });
    }
    at += len;
    while at < data.len() {
        let tag = data[at] as usize;
        let mut add = |number, start, len| fields.push(Bits { number, start: at * 8 + start, len });
        at += match tag & 3 {
            0 if tag >> 2 < 60 => {
                add(Number::LiteralLen, 2, 6);
                2 + (tag >> 2)
            }
            0 => {
                let extra = (tag >> 2) - 59;
                add(Number::LiteralLen, 8, extra * 8);
                2 + extra + read_bits(data, (at + 1) * 8, extra * 8) as usize
            }
            1 => {
                add(Number::CopyLen, 2, 3);
                add(Number::CopyOffset, 5, 11);
                2
            }
            kind => {
                add(Number::CopyLen, 2, 6);
                add(Number::CopyOffset, 8, if kind == 2 { 16 } else { 32 });
                if kind == 2 { 3 } else { 5 }
            }
        };
    }
    fields
}

/// The numbers in valid data that zstd compressed, apart from those in its streams of bits.
pub fn in_zstd(data: &[u8]) -> Vec<Bits> {
    let mut fields = vec![];
    let mut at = 0;
    let number = |at: usize, len: usize| read_bits(data, at * 8, len * 8) as usize;
    while at < data.len() {
        if number(at, 4) != 0xfd2f_b528 {
            // Something to skip.
            at += 8 + number(at + 4, 4);
            continue;
        }
        let descriptor = data[at + 4];
        fields.push(Bits { number: Number::FrameDescriptor, start: (at + 4) * 8, len: 8 });
        let is_single = descriptor >> 5 & 1 == 1;
        let size = if descriptor >> 6 == 0 { is_single as usize } else { 1 << (descriptor >> 6) };
        at += 5 + !is_single as usize + size;
        loop {
            let header = number(at, 3);
            fields.push(Bits { number: Number::BlockKind, start: at * 8 + 1, len: 2 });
            fields.push(Bits { number: Number::BlockSize, start: at * 8 + 3, len: 21 });
            let (kind, len) = (header >> 1 & 3, header >> 3);
            at += 3;
            if kind == 2 {
                in_block(&data[at..at + len], at, &mut fields);
            }
            at += if kind == 1 { 1 } else { len };
            if header & 1 == 1 {
                break;
            }
        }
        at += if descriptor >> 2 & 1 == 1 { 4 } else { 0 };
    }
    fields
}

/// How many bytes of a compressed block come before its sequences.
pub fn literals_len(block: &[u8]) -> usize {
    in_block(block, 0, &mut vec![])
}

/// The same for a compressed block, which starts at byte `first`. Returns how many bytes come before its sequences.
fn in_block(block: &[u8], first: usize, fields: &mut Vec<Bits>) -> usize {
    let mut add = |number, byte: usize, start, len| fields.push(Bits { number, start: (first + byte) * 8 + start, len });
    let (kind, format) = (block[0] & 3, block[0] >> 2 & 3);
    add(Number::LiteralsKind, 0, 0, 2);
    add(Number::LiteralsFormat, 0, 2, 2);
    let rest = if kind < 2 {
        let (size, start, len) = [(1, 3, 5), (2, 4, 12), (1, 3, 5), (3, 4, 20)][format as usize];
        add(Number::Literals, 0, start, len);
        size + if kind == 0 { read_bits(block, start, len) as usize } else { 1 }
    } else {
        let (size, bits) = [(3, 10), (3, 10), (4, 14), (5, 18)][format as usize];
        add(Number::Literals, 0, 4, bits);
        add(Number::Literals, 0, 4 + bits, bits);
        if kind == 2 {
            add(Number::CodesHeader, size, 0, 8);
        }
        if format > 0 {
            let codes = if kind == 3 { 0 } else if block[size] < 128 { 1 + block[size] as usize } else { 1 + (block[size] as usize - 127).div_ceil(2) };
            (0..3).for_each(|i| add(Number::StreamLen, size + codes, i * 16, 16));
        }
        size + read_bits(block, 4 + bits, bits) as usize
    };
    let len = match block[rest] {
        255 => 3,
        128.. => 2,
        _ => 1,
    };
    add(Number::Sequences, rest, 0, len * 8);
    if block[rest] > 0 {
        add(Number::Modes, rest + len, 0, 8);
    }
    rest
}
