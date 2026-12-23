//! Reads a column in batches: decompresses its pages, and runs the generated kernels on them.

use super::{
    content::{Content, MOST, PADDING},
    metadata::{Encoding, Page, PageKind, Physical, big_endian},
    runs::{Levels, bits_at},
    thrift::Reader,
};
use crate::{ColumnType, kernels::decode, sink::BATCH};
use compiler::{ColumnBatch, DECODE_SLACK, Decoder, DeltaState, MAX_DECIMAL_BYTES, ROWS_PER_STEP};
use std::{array::from_fn, iter::Peekable, ptr::null_mut, slice::from_raw_parts, vec::IntoIter};

const _: () = {
    let step = ROWS_PER_STEP * 8;
    assert!(step <= PADDING && DECODE_SLACK <= PADDING);
};

/// Buffers for reading one column, which are reused for all morsels.
#[derive(Default)]
pub struct Buffers {
    /// The dictionary as it's stored, and its values.
    dictionary_page: Vec<u8>,
    dictionary: Vec<u8>,
    levels: Vec<u8>,
    page: Vec<u8>,
    /// Stored values that weren't all in one piece.
    stored: Vec<u8>,
    /// The values of a batch, without gaps for nulls.
    values: Vec<u8>,
    /// The values of a batch at their rows.
    expanded: Vec<u8>,
    valid: Vec<u8>,
}

pub struct ColumnReader<'a> {
    ty: ColumnType,
    physical: Physical,
    optional: bool,
    /// The pages after `open`.
    pages: Peekable<IntoIter<Page<'a>>>,
    open: Option<OpenPage<'a>>,
    dictionary: &'a [u8],
    levels: &'a mut Vec<u8>,
    page: &'a mut Vec<u8>,
    stored: &'a mut Vec<u8>,
    values: &'a mut Vec<u8>,
    expanded: &'a mut Vec<u8>,
    valid: &'a mut Vec<u8>,
}

/// A page that is being read.
struct OpenPage<'a> {
    /// Rows that haven't been read yet.
    rows: usize,
    levels: Option<Levels<'a>>,
    values: Values<'a>,
}

impl<'a> ColumnReader<'a> {
    pub fn new(ty: ColumnType, physical: Physical, optional: bool, pages: Vec<Page<'a>>, buffers: &'a mut Buffers) -> Self {
        let Buffers { dictionary_page, dictionary, levels, page, stored, values, expanded, valid } = buffers;
        values.resize((BATCH + 8) * 8 + PADDING, 0);
        expanded.resize(BATCH * 8 + PADDING, 0);
        valid.resize(BATCH / 8 + 8, 0);

        let mut pages = pages.into_iter().peekable();
        let mut entries: &[u8] = &[];
        if let Some(page) = pages.next_if(|page| matches!(page.kind, PageKind::Dictionary)) {
            let len = page.values * ty.width();
            let mut values = Values::new(ty, Encoded::plain(ty, physical), page.content(dictionary_page));
            entries = if let Some(start) = values.in_place(page.values) {
                unsafe { from_raw_parts(start, len) }
            } else {
                dictionary.resize(len + 7 * ty.width(), 0);
                values.read(page.values, dictionary, stored);
                &dictionary[..len]
            };
        }
        ColumnReader { ty, physical, optional, pages, open: None, dictionary: entries, levels, page, stored, values, expanded, valid }
    }

    /// Opens the next page. The one before must be done, as its buffers are reused.
    fn next_page(&mut self) -> OpenPage<'a> {
        let page = self.pages.next().expect("the pages have as many rows as the row group");
        let mut content = page.content(self.page);
        let (encoding, levels) = match page.kind {
            PageKind::V1(encoding) if self.optional => {
                let mut len = [0; 4];
                content.copy_to(&mut len);
                self.levels.resize(u32::from_le_bytes(len) as usize, 0);
                content.copy_to(self.levels);
                (encoding, Some(unsafe { from_raw_parts(self.levels.as_ptr(), self.levels.len()) }))
            }
            PageKind::V1(encoding) => (encoding, None),
            PageKind::V2(encoding, levels) => (encoding, self.optional.then_some(levels)),
            PageKind::Dictionary => unreachable!("only the first page can be a dictionary"),
        };
        let encoded = match encoding {
            Encoding::Plain => Encoded::plain(self.ty, self.physical),
            // Pages with only nulls can be empty.
            _ if content.peek(1).is_empty() => Encoded::Plain,
            Encoding::Dictionary => {
                let width = content.read(|r| r.byte()) as usize;
                Encoded::Dictionary(Codes { width, dictionary: self.dictionary, run: Run::Packed { count: 0 } })
            }
            Encoding::Delta => Encoded::Delta(Delta::new(&mut content)),
        };
        OpenPage { rows: page.values, levels: levels.map(Levels::new), values: Values::new(self.ty, encoded, content) }
    }

    /// The next `rows` rows. The result is valid until the next call.
    pub fn read(&mut self, rows: usize) -> ColumnBatch {
        let width = self.ty.width();
        let (mut done, mut present) = (0, 0);
        // Where the values are. That's usually in the buffer, but plain ones can stay in the page.
        let mut start = self.values.as_ptr();
        if self.optional {
            self.valid.fill(0);
        }
        while done < rows {
            let page = match &mut self.open {
                Some(page) if page.rows > 0 => page,
                _ => {
                    let page = self.next_page();
                    self.open.insert(page)
                }
            };
            let n = page.rows.min(rows - done);
            let count = page.levels.as_mut().map_or(n, |levels| levels.read(self.valid, done, n));
            if n == rows && let Some(values) = page.values.in_place(count) {
                start = values;
            } else {
                page.values.read(count, &mut self.values[present * width..], self.stored);
            }
            page.rows -= n;
            done += n;
            present += count;
        }
        if present == rows {
            return ColumnBatch { values: start, valid: std::ptr::null() };
        }
        if present > 0 {
            let groups = rows.div_ceil(8);
            let expand = Decoder::Expand { ty: self.ty };
            unsafe { decode(expand)(start, groups, self.valid.as_mut_ptr(), self.expanded.as_mut_ptr()) };
        }
        ColumnBatch { values: self.expanded.as_ptr(), valid: self.valid.as_ptr() }
    }
}

/// The values of a page that haven't been read yet.
struct Values<'a> {
    ty: ColumnType,
    content: Content<'a>,
    encoded: Encoded<'a>,
    /// Values that were decoded, but not asked for yet, because kernels always decode 8 at once.
    /// The positions are in bytes.
    extra: [u8; 64],
    extra_start: usize,
    extra_end: usize,
}

enum Encoded<'a> {
    /// Just like in memory.
    Plain,
    /// Plain as well, but not stored in the way that the type needs.
    Converted(Physical),
    Dictionary(Codes<'a>),
    Delta(Delta),
}

/// Dictionary codes, which are a mix of runs and bit-packed groups.
struct Codes<'a> {
    /// Can be larger than necessary.
    width: usize,
    dictionary: &'a [u8],
    run: Run,
}

/// The rest of a run.
#[derive(Clone, Copy)]
enum Run {
    Repeated { value: usize, count: usize },
    /// The number of codes is a multiple of 8, so the last ones may not be real.
    Packed { count: usize },
}

impl Codes<'_> {
    /// Writes up to `count` values, as many as there are in this piece, and returns how many it was. `out`
    /// needs room for 7 more.
    fn read<T: Copy + Default>(&mut self, ty: ColumnType, reader: &mut Reader, count: usize, out: *mut T) -> usize {
        let kernel = decode(Decoder::Dictionary { ty, width: self.width });
        // Many columns have very short runs, so everything that changes stays in local variables.
        let mut codes = Reader { data: reader.data, pos: reader.pos };
        let last = codes.data.len().saturating_sub(MOST);
        let (mut run, mut done) = (self.run, 0);
        while done < count {
            let to = unsafe { out.add(done) };
            match &mut run {
                Run::Repeated { count: 0, .. } | Run::Packed { count: 0 } => {
                    let header = codes.varint() as usize;
                    run = if header & 1 == 1 {
                        Run::Packed { count: header >> 1 << 3 }
                    } else {
                        let value = codes.bytes(self.width.div_ceil(8)).iter().rev().fold(0, |v, b| v << 8 | *b as usize);
                        Run::Repeated { value, count: header >> 1 }
                    };
                }
                Run::Repeated { value, count: left } => {
                    let n = (count - done).min(*left);
                    unsafe {
                        let entry = self.dictionary.as_ptr().cast::<T>().add(*value).read_unaligned();
                        // Whole steps, because the CPU can't predict how many single ones are left.
                        for i in 0..n.div_ceil(8) {
                            to.cast::<[T; 8]>().add(i).write_unaligned([entry; 8]);
                        }
                    }
                    *left -= n;
                    done += n;
                }
                Run::Packed { count: left } => {
                    let data = &codes.data[codes.pos..];
                    // The group at the end of the data may have codes that aren't real, which can be larger than
                    // the dictionary.
                    let before_last = data.len().saturating_sub(1).checked_div(self.width).unwrap_or(usize::MAX);
                    let mut groups = (count - done).div_ceil(8).min(*left / 8).min(before_last);
                    if groups > 0 {
                        unsafe { kernel(data.as_ptr(), groups, self.dictionary.as_ptr().cast_mut(), to.cast()) };
                    } else {
                        groups = 1;
                        unsafe { to.cast::<[T; 8]>().write_unaligned(self.last_group(data)) };
                    }
                    codes.pos += data.len().min(groups * self.width);
                    *left -= groups * 8;
                    done += groups * 8;
                }
            }
            if codes.pos > last {
                break;
            }
        }
        self.run = run;
        reader.pos = codes.pos;
        done
    }

    /// The values for 8 codes. Those that aren't in the dictionary become 0.
    fn last_group<T: Copy + Default>(&self, data: &[u8]) -> [T; 8] {
        from_fn(|i| {
            let code = (bits_at(data, i * self.width) & ((1 << self.width) - 1)) as usize;
            let entry = self.dictionary.get(code * size_of::<T>()..(code + 1) * size_of::<T>());
            entry.map_or(T::default(), |entry| unsafe { entry.as_ptr().cast::<T>().read_unaligned() })
        })
    }
}

impl<'a> Page<'a> {
    /// The buffer is used if it's compressed.
    fn content(&self, buffer: &mut Vec<u8>) -> Content<'a> {
        if self.snappy { unsafe { Content::snappy(self.data, self.uncompressed_len, buffer) } } else { Content::uncompressed(self.data) }
    }
}

impl Encoded<'_> {
    fn plain(ty: ColumnType, physical: Physical) -> Self {
        match (ty, physical) {
            (ColumnType::Int32, Physical::Int32) | (ColumnType::Int64, Physical::Int64) => Encoded::Plain,
            _ => Encoded::Converted(physical),
        }
    }
}

impl<'a> Values<'a> {
    fn new(ty: ColumnType, encoded: Encoded<'a>, content: Content<'a>) -> Self {
        Values { ty, content, encoded, extra: [0; 64], extra_start: 0, extra_end: 0 }
    }

    /// Where the next `count` values are, if they don't have to be decoded or put together.
    fn in_place(&mut self, count: usize) -> Option<*const u8> {
        let len = count * self.ty.width();
        let bytes = self.content.peek(1);
        if !matches!(self.encoded, Encoded::Plain) || bytes.len() < len {
            return None;
        }
        let start = bytes.as_ptr();
        self.content.skip(len);
        Some(start)
    }

    /// Writes the next `count` values. `out` needs room for 7 more. `stored` is only a buffer.
    fn read(&mut self, count: usize, out: &mut [u8], stored: &mut Vec<u8>) {
        let width = self.ty.width();
        assert!(out.len() >= (count + 7) * width);
        let end = count * width;
        // All positions are in bytes.
        let mut at = end.min(self.extra_end - self.extra_start);
        out[..at].copy_from_slice(&self.extra[self.extra_start..self.extra_start + at]);
        self.extra_start += at;
        if at == end {
            // There may be more left for the next call.
            return;
        }

        while at < end {
            match &mut self.encoded {
                Encoded::Plain => {
                    self.content.copy_to(&mut out[at..end]);
                    return;
                }
                Encoded::Converted(physical) => return convert(*physical, &mut self.content, self.ty, count, out, stored),
                Encoded::Dictionary(codes) => {
                    let count = (end - at) / width;
                    let to = out[at..].as_mut_ptr();
                    at += width
                        * self.content.read(|reader| match self.ty {
                            ColumnType::Int32 => codes.read::<u32>(self.ty, reader, count, to.cast()),
                            ColumnType::Int64 => codes.read::<u64>(self.ty, reader, count, to.cast()),
                        });
                }
                Encoded::Delta(delta) => at += delta.read(&mut self.content, self.ty, (end - at).div_ceil(8 * width), out[at..].as_mut_ptr()) * width,
            }
        }
        let extra = &out[end..at];
        self.extra[..extra.len()].copy_from_slice(extra);
        (self.extra_start, self.extra_end) = (0, extra.len());
    }
}

/// Writes the next `count` values, which are stored differently than in memory. `out` needs room for 7 more.
fn convert(physical: Physical, content: &mut Content, ty: ColumnType, count: usize, out: &mut [u8], stored: &mut Vec<u8>) {
    let (kernel, size) = match physical {
        Physical::Int32 => unreachable!("there's no type that needs more"),
        Physical::Int64 => (Decoder::Narrow, 8),
        Physical::FixedBytes(size) => (Decoder::BigEndian { ty, bytes: size.min(MAX_DECIMAL_BYTES) }, size),
        Physical::Bytes => {
            for value in out.chunks_exact_mut(ty.width()).take(count) {
                let number = content.read(|r| {
                    let len = u32::from_le_bytes(r.bytes(4).try_into().unwrap());
                    big_endian(r.bytes(len as usize))
                });
                value.copy_from_slice(&number.to_le_bytes()[..ty.width()]);
            }
            return;
        }
    };
    let len = count * size;
    let mut start = content.peek(1).as_ptr();
    if content.peek(1).len() >= len && size <= MAX_DECIMAL_BYTES {
        content.skip(len);
    } else {
        stored.resize(len + PADDING, 0);
        content.copy_to(&mut stored[..len]);
        if size > MAX_DECIMAL_BYTES {
            // The first bytes are only copies of the sign.
            for i in 0..count {
                stored.copy_within((i + 1) * size - MAX_DECIMAL_BYTES..(i + 1) * size, i * MAX_DECIMAL_BYTES);
            }
        }
        start = stored.as_ptr();
    }
    unsafe { decode(kernel)(start, count.div_ceil(8), null_mut(), out.as_mut_ptr()) };
}

/// Runs a kernel on up to `groups` groups of 8 packed values, as many as there are in this piece. Returns
/// how many it was.
fn unpack(reader: &mut Reader, width: usize, groups: usize, kernel: impl FnOnce(*const u8, usize) -> u64) -> usize {
    let data = &reader.data[reader.pos..];
    // Some writers cut the last group short.
    let whole = data.len().checked_div(width).unwrap_or(groups).max(1);
    let groups = groups.min(whole);
    kernel(data.as_ptr(), groups);
    reader.pos += data.len().min(groups * width);
    groups
}

/// Delta-packed values: a header, then blocks of differences, whose miniblocks each have their own
/// bit width.
struct Delta {
    state: DeltaState,
    miniblock_len: usize,
    /// Differences in miniblocks that haven't started yet.
    differences: usize,
    /// The widths of the block's miniblocks, and how many of them have started.
    widths: Vec<u8>,
    started: usize,
    /// How many differences are left in the current miniblock.
    left: usize,
}

impl Delta {
    fn new(content: &mut Content) -> Self {
        let [block_len, miniblocks, values] = [(); 3].map(|()| content.read(|r| r.varint()) as usize);
        let state = DeltaState { next: content.read(|r| r.zigzag()), min_delta: 0 };
        Delta {
            state,
            miniblock_len: block_len / miniblocks,
            differences: values.saturating_sub(1),
            widths: vec![0; miniblocks],
            started: miniblocks,
            left: 0,
        }
    }

    /// Writes up to `groups` groups of 8 values, and returns how many values it was.
    fn read(&mut self, content: &mut Content, ty: ColumnType, groups: usize, out: *mut u8) -> usize {
        if self.left == 0 {
            if self.differences == 0 {
                // Nothing comes after the last value, so it isn't followed by a difference.
                unsafe { out.copy_from_nonoverlapping(self.state.next.to_le_bytes().as_ptr(), ty.width()) };
                return 1;
            }
            if self.started == self.widths.len() {
                self.state.min_delta = content.read(|r| r.zigzag());
                content.copy_to(&mut self.widths);
                self.started = 0;
            }
            self.started += 1;
            self.left = self.miniblock_len;
            self.differences = self.differences.saturating_sub(self.miniblock_len);
        }
        let width = self.widths[self.started - 1] as usize;
        let kernel = decode(Decoder::Delta { ty, width });
        let state = (&raw mut self.state).cast();
        let groups = groups.min(self.left / 8);
        let groups = content.read(|r| unpack(r, width, groups, |data, groups| unsafe { kernel(data, groups, state, out) }));
        self.left -= groups * 8;
        groups * 8
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    /// Packs numbers into as few bytes as possible, without completing the last group of 8.
    fn pack(values: &[u32], width: usize) -> Vec<u8> {
        let mut bytes = vec![0; (values.len() * width).div_ceil(8)];
        for bit in 0..values.len() * width {
            bytes[bit / 8] |= ((values[bit / width] >> (bit % width) & 1) << (bit % 8)) as u8;
        }
        bytes
    }

    /// A page with garbage after it.
    fn page(kind: PageKind<'static>, values: usize, data: &[u8]) -> (PageKind<'static>, usize, Vec<u8>) {
        (kind, values, [data, &[0xff; PADDING]].concat())
    }

    fn check(pages: &[(PageKind, usize, Vec<u8>)], expected: &[Option<i32>]) {
        for batch in [1, 3, 8, 28] {
            let pages = pages.iter().map(|(kind, values, data)| {
                let data = &data[..data.len() - PADDING];
                Page { kind: *kind, values: *values, data, uncompressed_len: data.len(), snappy: false }
            });
            let mut buffers = Buffers::default();
            let mut reader = ColumnReader::new(ColumnType::Int32, Physical::Int32, true, pages.collect(), &mut buffers);
            let mut read = vec![];
            while read.len() < expected.len() {
                let rows = batch.min(expected.len() - read.len());
                let ColumnBatch { values, valid } = reader.read(rows);
                for i in 0..rows {
                    let is_valid = valid.is_null() || unsafe { *valid.add(i / 8) } >> (i % 8) & 1 == 1;
                    read.push(is_valid.then(|| unsafe { values.cast::<i32>().add(i).read_unaligned() }));
                }
            }
            assert_eq!(read, expected, "in batches of {batch}");
        }
    }

    /// Neither DuckDB nor PyArrow write pages like these.
    #[test]
    fn pages_that_are_cut_short() {
        let entries: Vec<u8> = (0..8).flat_map(|i: i32| (i * 100).to_le_bytes()).collect();
        let codes = [1, 7, 0, 3, 3, 6, 2, 5, 4, 0, 7, 7, 1];
        let differences = [3, 0, 31, 1, 1, 9, 17, 2, 30];
        // A width of 3 bits, and a run of two packed groups.
        let packed = [&[3, 2 << 1 | 1][..], &pack(&codes, 3)].concat();
        // Blocks of 128 values in 4 miniblocks, 10 values, the first one is 50, and the smallest difference
        // is -1.
        let delta = [&[0x80, 1, 4, 10, 100, 1, 5, 0, 0, 0][..], &pack(&differences, 5)].concat();
        let pages = [
            page(PageKind::Dictionary, 8, &entries),
            page(PageKind::V2(Encoding::Dictionary, &[13 << 1, 1]), 13, &packed),
            page(PageKind::V2(Encoding::Dictionary, &[5 << 1, 0]), 5, &[]),
            page(PageKind::V2(Encoding::Delta, &[10 << 1, 1]), 10, &delta),
        ];
        let mut expected: Vec<Option<i32>> = codes.iter().map(|c| Some(*c as i32 * 100)).collect();
        expected.extend([None; 5]);
        expected.push(Some(50));
        for difference in differences {
            expected.push(Some(expected.last().unwrap().unwrap() + difference as i32 - 1));
        }
        check(&pages, &expected);
    }

    /// Codes can take up to 32 bits, however small the dictionary is. The ones that fill up the last group
    /// can be anything.
    #[test]
    fn codes_that_are_wider_than_necessary() {
        let entries: Vec<u8> = [5, 6, 7].iter().flat_map(|i: &i32| i.to_le_bytes()).collect();
        let mut codes = [2, 0, 1, 1, 2, 0, 0, 1, 2, 2, 1].to_vec();
        let expected: Vec<Option<i32>> = codes.iter().map(|c| Some(*c as i32 + 5)).collect();
        codes.resize(16, u32::MAX);
        for width in 2..=32 {
            let packed = [&[width as u8, 2 << 1 | 1][..], &pack(&codes, width)].concat();
            let pages = [page(PageKind::Dictionary, 3, &entries), page(PageKind::V2(Encoding::Dictionary, &[11 << 1, 1]), 11, &packed)];
            check(&pages, &expected);
        }
    }
}
