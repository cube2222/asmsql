//! Writes small files where every number can be anything.

use crate::parquet_writer::{DATA_PAGE, DATA_PAGE_V2, DICTIONARY_PAGE, RLE, Struct, pack, varint, zigzag};

/// A column in a single row group. Its name is `a`, `b` and so on.
pub struct Chunk {
    pub physical: i64,
    pub type_len: i64,
    /// The older number for what the values mean, if there is one.
    pub meaning: Option<i64>,
    /// The digits of decimals, and how many of them come after the point.
    pub digits: (i64, i64),
    pub optional: bool,
    /// Its values are in lists. Both the lists and the values can be null, so the definition levels go up to 3.
    pub in_lists: bool,
    pub codec: i64,
    pub pages: Vec<Page>,
    /// The smallest and largest value, and how many nulls there are.
    pub bounds: Option<(Vec<u8>, Vec<u8>)>,
    pub nulls: Option<i64>,
    /// Where it claims to start and how long it claims to be, if that's not true.
    pub range: Option<(i64, i64)>,
}

pub const NONE: i64 = 0;
pub const SNAPPY: i64 = 1;
pub const ZSTD: i64 = 6;

/// Columns without compression and nulls.
pub fn chunk(physical: i64, pages: Vec<Page>) -> Chunk {
    Chunk { physical, type_len: 0, meaning: None, digits: (0, 0), optional: false, in_lists: false, codec: NONE, pages, bounds: None, nulls: None, range: None }
}

#[derive(Clone)]
pub struct Page {
    pub kind: i64,
    pub values: i64,
    pub encoding: i64,
    /// How long the levels claim to be, if they are separate.
    pub levels_len: i64,
    /// All that comes after the header, as it's stored.
    pub data: Vec<u8>,
    /// What the header says about that.
    pub uncompressed_len: i64,
    pub len: i64,
}

fn page(kind: i64, values: i64, encoding: i64, data: Vec<u8>) -> Page {
    let len = data.len() as i64;
    Page { kind, values, encoding, levels_len: 0, data, uncompressed_len: len, len }
}

pub fn dictionary(values: i64, data: Vec<u8>) -> Page {
    page(DICTIONARY_PAGE, values, 0, data)
}

pub fn data_page(values: i64, encoding: i64, data: Vec<u8>) -> Page {
    page(DATA_PAGE, values, encoding, data)
}

/// A page of a column with lists, given its repetition and definition levels.
pub fn list_page(values: i64, encoding: i64, levels: [Vec<u8>; 2], data: Vec<u8>) -> Page {
    let levels = levels.into_iter().flat_map(|levels| [(levels.len() as u32).to_le_bytes().to_vec(), levels].concat());
    data_page(values, encoding, levels.chain(data).collect())
}

pub fn data_page_v2(values: i64, encoding: i64, levels: Vec<u8>, data: Vec<u8>) -> Page {
    let levels_len = levels.len() as i64;
    Page { levels_len, ..page(DATA_PAGE_V2, values, encoding, [levels, data].concat()) }
}

impl Page {
    /// The same, with another size for what's in there.
    pub fn claiming(self, uncompressed_len: i64) -> Page {
        Page { uncompressed_len, ..self }
    }

    /// The same content, in Snappy without any copies.
    pub fn in_snappy(self) -> Page {
        let data = snappy(self.data.len() as u64, literals(&self.data));
        self.compressed(data)
    }

    /// The same content, given what it is when it's compressed.
    pub fn compressed(self, data: Vec<u8>) -> Page {
        Page { uncompressed_len: self.data.len() as i64, len: data.len() as i64, data, ..self }
    }

    fn bytes(&self) -> Vec<u8> {
        let detail = match self.kind {
            DICTIONARY_PAGE => (7, Struct::new().i32(1, self.values).i32(2, self.encoding)),
            DATA_PAGE_V2 => (8, Struct::new().i32(1, self.values).i32(2, 0).i32(3, self.values).i32(4, self.encoding).i32(5, self.levels_len).i32(6, 0)),
            _ => (5, Struct::new().i32(1, self.values).i32(2, self.encoding).i32(3, RLE).i32(4, RLE)),
        };
        let header = Struct::new().i32(1, self.kind).i32(2, self.uncompressed_len).i32(3, self.len).structure(detail.0, detail.1);
        [header.end(), self.data.clone()].concat()
    }
}

/// A file with these row groups, which all have the same columns. Each comes with the number of its rows.
pub fn file(row_groups: Vec<(i64, Vec<Chunk>)>) -> Vec<u8> {
    let mut bytes = b"PAR1".to_vec();
    let mut schema = vec![Struct::new().binary(4, b"schema").i32(5, row_groups[0].1.len() as i64)];
    for (i, chunk) in row_groups[0].1.iter().enumerate() {
        let name = [b'a' + i as u8];
        if chunk.in_lists {
            schema.push(Struct::new().i32(3, 1).binary(4, &name).i32(5, 1).i32(6, 3));
            schema.push(Struct::new().i32(3, 2).binary(4, b"list").i32(5, 1));
        }
        let (name, optional) = if chunk.in_lists { (&b"element"[..], true) } else { (&name[..], chunk.optional) };
        let element = Struct::new().i32(1, chunk.physical).i32(2, chunk.type_len).i32(3, optional as i64).binary(4, name);
        schema.push(match chunk.meaning {
            Some(meaning) => element.i32(6, meaning).i32(7, chunk.digits.1).i32(8, chunk.digits.0),
            None => element,
        });
    }
    let mut groups = vec![];
    for (rows, chunks) in row_groups {
        let mut columns = vec![];
        for chunk in chunks {
            let (start, mut data) = (bytes.len() as i64, None);
            for page in &chunk.pages {
                if page.kind != DICTIONARY_PAGE && data.is_none() {
                    data = Some(bytes.len() as i64);
                }
                bytes.extend(page.bytes());
            }
            let (start, len) = chunk.range.unwrap_or((start, bytes.len() as i64 - start));
            let data = if chunk.range.is_some() { start } else { data.unwrap_or(start) };
            let mut metadata = Struct::new().i32(1, chunk.physical).i32(4, chunk.codec).i64(5, rows).i64(7, len).i64(9, data);
            if start != data {
                metadata = metadata.i64(11, start);
            }
            let mut statistics = Struct::new();
            if let Some(nulls) = chunk.nulls {
                statistics = statistics.i64(3, nulls);
            }
            if let Some((min, max)) = &chunk.bounds {
                statistics = statistics.binary(5, max).binary(6, min);
            }
            metadata = metadata.structure(12, statistics);
            columns.push(Struct::new().i64(2, 0).structure(3, metadata));
        }
        groups.push(Struct::new().structs(1, columns).i64(2, 0).i64(3, rows));
    }
    let footer = Struct::new().i32(1, 1).structs(2, schema).i64(3, 0).structs(4, groups).end();
    with_footer(bytes, &footer)
}

pub fn with_footer(mut bytes: Vec<u8>, footer: &[u8]) -> Vec<u8> {
    bytes.extend(footer);
    bytes.extend((footer.len() as u32).to_le_bytes());
    bytes.extend(b"PAR1");
    bytes
}

// ---- Content ----

pub fn numbers(values: impl IntoIterator<Item = i64>) -> Vec<u8> {
    values.into_iter().flat_map(i64::to_le_bytes).collect()
}


/// Strings, each after what it claims to be its length.
pub fn texts<'a>(texts: impl IntoIterator<Item = (u32, &'a [u8])>) -> Vec<u8> {
    texts.into_iter().flat_map(|(len, text)| [&len.to_le_bytes()[..], text].concat()).collect()
}

/// A run with the same level.
pub fn levels(level: u8, count: u64) -> Vec<u8> {
    [varint(count << 1), vec![level]].concat()
}

/// Codes in a single packed run, after their width.
pub fn codes(codes: &[u64], width: usize) -> Vec<u8> {
    let mut codes = codes.to_vec();
    codes.resize(codes.len().next_multiple_of(8), 0);
    [vec![width as u8], varint((codes.len() as u64 / 8) << 1 | 1), pack(&codes, width)].concat()
}

/// A repeated code, after its width.
pub fn repeated(code: u64, count: u64, width: usize) -> Vec<u8> {
    [vec![width as u8], varint(count << 1), code.to_le_bytes()[..width.div_ceil(8).min(8)].to_vec()].concat()
}

/// Many repeated codes, each after how often it comes, after their width.
pub fn short_runs(runs: impl IntoIterator<Item = (u64, u64)>, width: usize) -> Vec<u8> {
    [vec![width as u8]].into_iter().chain(runs.into_iter().map(|(code, count)| repeated(code, count, width)[1..].to_vec())).flatten().collect()
}

/// Delta-packed numbers in blocks of 128 with a single width. The smallest difference is 0, and the others wrap around.
pub fn delta(numbers: &[i64]) -> Vec<u8> {
    let mut bytes = [varint(128), varint(1), varint(numbers.len() as u64), zigzag(numbers.first().copied().unwrap_or(0))].concat();
    for block in numbers.windows(2).collect::<Vec<_>>().chunks(128) {
        let mut differences: Vec<u64> = block.iter().map(|pair| pair[1].wrapping_sub(pair[0]) as u64).collect();
        differences.resize(128, 0);
        bytes.extend([0, 64]);
        bytes.extend(differences.iter().flat_map(|difference| difference.to_le_bytes()));
    }
    bytes
}

// ---- Snappy ----

/// Literals of up to 60 bytes.
pub fn literals(bytes: &[u8]) -> Vec<u8> {
    bytes.chunks(60).flat_map(|bytes| [&[(bytes.len() as u8 - 1) << 2], bytes].concat()).collect()
}

/// A copy of up to 64 bytes.
pub fn copy(offset: u16, len: usize) -> Vec<u8> {
    [&[(len as u8 - 1) << 2 | 2][..], &offset.to_le_bytes()].concat()
}

/// Data that claims to have this much output.
pub fn snappy(len: u64, elements: Vec<u8>) -> Vec<u8> {
    [varint(len), elements].concat()
}

// ---- zstd ----

pub const COMPRESSED: u32 = 2;

/// A frame with these blocks, which each have a kind, a size and their data.
pub fn zstd(blocks: &[(u32, usize, Vec<u8>)]) -> Vec<u8> {
    // The magic number, and then a window of 128 MB and no size.
    let mut bytes = vec![0x28, 0xb5, 0x2f, 0xfd, 0, 0x88];
    for (i, (kind, len, data)) in blocks.iter().enumerate() {
        let header = (*len as u32) << 3 | kind << 1 | (i + 1 == blocks.len()) as u32;
        bytes.extend(&header.to_le_bytes()[..3]);
        bytes.extend(data);
    }
    bytes
}

/// The blocks of a frame that the library compressed, as for [`zstd`].
pub fn blocks(data: &[u8]) -> Vec<(u32, usize, Vec<u8>)> {
    let descriptor = data[4];
    let size = if descriptor >> 6 == 0 { (descriptor >> 5 & 1) as usize } else { 1 << (descriptor >> 6) };
    let mut at = 5 + (descriptor >> 5 & 1 == 0) as usize + size;
    let mut blocks = vec![];
    loop {
        let header = u32::from_le_bytes([data[at], data[at + 1], data[at + 2], 0]);
        let (kind, len) = (header >> 1 & 3, (header >> 3) as usize);
        let stored = if kind == 1 { 1 } else { len };
        blocks.push((kind, len, data[at + 3..at + 3 + stored].to_vec()));
        at += 3 + stored;
        if header & 1 == 1 {
            return blocks;
        }
    }
}
