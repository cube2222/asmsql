//! Reads a column with text in batches. If the pages have codes, the values are only looked up at the end, and so are
//! the results of functions, which only have to be calculated once for each entry of the dictionary.

use super::{
    column::{Codes, Delta, Encoded, Values},
    content::{Content, PADDING},
    metadata::{Encoding, Page, PageKind},
    runs::Levels,
};
use crate::{batch::TextKernels, kernels::decode, sink::BATCH};
use compiler::{ColumnBatch, ColumnType, DECODE_SLACK, Decoder, ROWS_PER_STEP, SHORT_TEXT, TEXT_SLACK, Text, TextFn};
use std::{iter::Peekable, ptr::null, slice::from_raw_parts, vec::IntoIter};

const _: () = assert!(TEXT_SLACK <= PADDING && DECODE_SLACK <= PADDING);

/// Kernels work on this many values at once, so there has to be room for more than a batch.
const ROOM: usize = BATCH + ROWS_PER_STEP;

/// Buffers for reading a column, which are reused for all morsels.
#[derive(Default)]
pub struct TextBuffers {
    dictionary_page: Vec<u8>,
    dictionary: Vec<Text>,
    /// The current page, if it was compressed.
    page: Vec<u8>,
    /// Earlier pages whose strings are still in use, and buffers that nothing uses.
    earlier: Vec<Vec<u8>>,
    unused: Vec<Vec<u8>>,
    levels: Vec<u8>,
    /// The values of a batch that aren't null: codes, unless a page has none. Then all of them are strings.
    codes: Vec<u32>,
    texts: Vec<Text>,
    valid: Vec<u8>,
    outputs: Vec<OutputBuffers>,
}

/// For something that a query needs of the column: the strings themselves, or a function of them.
#[derive(Default)]
struct OutputBuffers {
    /// The results for all entries of the dictionary.
    entries: Vec<u8>,
    /// Which of the batch's values are needed, and what they are.
    positions: Vec<u32>,
    codes: Vec<u32>,
    texts: Vec<Text>,
    values: Vec<u8>,
    /// The same at their rows.
    expanded: Vec<u8>,
    valid: Vec<u8>,
}

struct Output<'a> {
    function: Option<TextFn>,
    ty: ColumnType,
    /// Whether the results for the dictionary are there, and how many values were calculated without them.
    has_entries: bool,
    calculated: usize,
    buffers: &'a mut OutputBuffers,
}

pub struct TextReader<'a> {
    optional: bool,
    dictionary_page: Option<Page<'a>>,
    dictionary_buffer: Option<&'a mut Vec<u8>>,
    /// The pages after `open`.
    pages: Peekable<IntoIter<Page<'a>>>,
    open: Option<OpenPage<'a>>,
    dictionary: &'a mut Vec<Text>,
    page: &'a mut Vec<u8>,
    earlier: &'a mut Vec<Vec<u8>>,
    unused: &'a mut Vec<Vec<u8>>,
    levels: &'a mut Vec<u8>,
    codes: &'a mut Vec<u32>,
    texts: &'a mut Vec<Text>,
    valid: &'a mut Vec<u8>,
    /// How many rows the current batch has, and how many values, and whether these have codes.
    rows: usize,
    present: usize,
    has_codes: bool,
    outputs: Vec<Output<'a>>,
}

struct OpenPage<'a> {
    /// Rows that haven't been read yet.
    rows: usize,
    levels: Option<Levels<'a>>,
    values: PageValues<'a>,
}

enum PageValues<'a> {
    Codes(Box<Values<'a>>),
    /// Each string comes after its length. This is the next one.
    Plain(*const u8),
    /// The strings come one after the other. The lengths of those that are left are at the end.
    Lengths(*const u8, IntoIter<u32>),
}

impl<'a> TextReader<'a> {
    /// The outputs are columns of the query, by number.
    pub fn new(optional: bool, pages: Vec<Page<'a>>, buffers: &'a mut TextBuffers, kernels: &TextKernels, outputs: &[usize]) -> Self {
        let TextBuffers { dictionary_page, dictionary, page, earlier, unused, levels, codes, texts, valid, outputs: output_buffers } = buffers;
        codes.resize(ROOM, 0);
        texts.resize(ROOM, Text::default());
        valid.resize(BATCH / 8 + 8, 0);
        output_buffers.resize_with(outputs.len(), Default::default);
        let mut pages = pages.into_iter().peekable();
        let output = |(&column, buffers): (&usize, &'a mut OutputBuffers)| {
            Output { function: kernels.get(column), ty: kernels.columns[column].ty, has_entries: false, calculated: 0, buffers }
        };
        TextReader {
            optional,
            dictionary_page: pages.next_if(|page| matches!(page.kind, PageKind::Dictionary)),
            dictionary_buffer: Some(dictionary_page),
            pages,
            open: None,
            dictionary,
            page,
            earlier,
            unused,
            levels,
            codes,
            texts,
            valid,
            rows: 0,
            present: 0,
            has_codes: true,
            outputs: outputs.iter().zip(output_buffers).map(output).collect(),
        }
    }

    fn next_page(&mut self) -> OpenPage<'a> {
        let page = self.pages.next().expect("the pages have as many rows as the row group");
        let (encoding, levels) = match page.kind {
            PageKind::V1(encoding) => (encoding, None),
            PageKind::V2(encoding, levels) => (encoding, self.optional.then_some(levels)),
            PageKind::Dictionary => unreachable!("only the first page can be a dictionary"),
        };
        if !self.has_codes && self.present > 0 {
            // The buffer still has strings of this batch.
            self.earlier.push(std::mem::replace(self.page, self.unused.pop().unwrap_or_default()));
        }
        if encoding == Encoding::Dictionary {
            self.load_dictionary();
            let (levels, values) = page.codes(self.optional, self.levels, self.page);
            return OpenPage { rows: page.values, levels: levels.map(Levels::new), values: PageValues::Codes(Box::new(values)) };
        }
        let mut bytes = page.whole(self.page);
        let levels = if matches!(page.kind, PageKind::V1(_)) && self.optional {
            let (len, rest) = bytes.split_at(4);
            let (levels, rest) = rest.split_at(u32::from_le_bytes(len.try_into().unwrap()) as usize);
            bytes = rest;
            Some(levels)
        } else {
            levels
        };
        let values = match encoding {
            Encoding::Plain => PageValues::Plain(bytes.as_ptr()),
            Encoding::DeltaLength => {
                let lengths = lengths(bytes);
                let start = bytes.len() - lengths.iter().map(|len| *len as usize).sum::<usize>();
                PageValues::Lengths(bytes[start..].as_ptr(), lengths.into_iter())
            }
            _ => unreachable!("text isn't encoded like numbers"),
        };
        OpenPage { rows: page.values, levels: levels.map(Levels::new), values }
    }

    fn load_dictionary(&mut self) {
        let (Some(page), Some(buffer)) = (self.dictionary_page.take(), self.dictionary_buffer.take()) else { return };
        self.dictionary.clear();
        // Kernels also look up some codes that aren't real.
        self.dictionary.resize(page.values.max(1), Text::default());
        // Functions of text can read some more.
        self.dictionary.reserve(TEXT_SLACK / size_of::<Text>());
        let mut at = page.whole(buffer).as_ptr();
        unsafe { read_plain(&mut at, &mut self.dictionary[..page.values]) };
    }

    /// Moves on without looking at these rows.
    pub fn skip(&mut self, mut rows: usize) {
        while rows > 0 {
            let left = self.open.as_ref().map_or(0, |page| page.rows);
            if left <= rows {
                self.open = None;
                rows -= left;
                // Pages where nothing is needed don't even have to be decompressed.
                while let Some(page) = self.pages.next_if(|page| page.values <= rows) {
                    rows -= page.values;
                }
                if rows > 0 {
                    self.start_batch();
                    self.open = Some(self.next_page());
                }
                continue;
            }
            // The strings of the last batch aren't needed anymore.
            let now = rows.min(BATCH);
            self.load(now);
            rows -= now;
        }
    }

    fn start_batch(&mut self) {
        self.unused.append(self.earlier);
        (self.present, self.has_codes) = (0, true);
    }

    /// Reads the next rows. The strings are valid until the next call.
    pub fn load(&mut self, rows: usize) {
        self.start_batch();
        self.rows = rows;
        if self.optional {
            self.valid.fill(0);
        }
        let mut done = 0;
        while done < rows {
            if self.open.as_ref().is_none_or(|page| page.rows == 0) {
                self.open = Some(self.next_page());
            }
            let page = self.open.as_mut().unwrap();
            let n = page.rows.min(rows - done);
            let count = page.levels.as_mut().map_or(n, |levels| levels.read(self.valid, done, n));
            match &mut page.values {
                PageValues::Codes(values) => {
                    let codes = &mut self.codes[self.present..];
                    let bytes = unsafe { std::slice::from_raw_parts_mut(codes.as_mut_ptr().cast(), size_of_val(codes)) };
                    values.read(count, bytes, &mut vec![]);
                    if !self.has_codes {
                        look_up(self.dictionary, &codes[..count], &mut self.texts[self.present..]);
                    }
                }
                strings => {
                    if std::mem::take(&mut self.has_codes) {
                        look_up(self.dictionary, &self.codes[..self.present], self.texts);
                    }
                    let to = &mut self.texts[self.present..][..count];
                    match strings {
                        PageValues::Plain(at) => unsafe { read_plain(at, to) },
                        PageValues::Lengths(at, lengths) => to.iter_mut().zip(lengths).for_each(|(text, len)| unsafe {
                            *text = Text::new(from_raw_parts(*at, len as usize));
                            *at = at.add(len as usize);
                        }),
                        PageValues::Codes(_) => unreachable!("that's handled above"),
                    }
                }
            }
            page.rows -= n;
            done += n;
            self.present += count;
        }
        self.codes[self.present..][..ROWS_PER_STEP].fill(0);
    }

    /// Something that the query needs, at all rows of the batch or only at some of them.
    pub fn output(&mut self, number: usize, rows: Option<&[u32]>) -> ColumnBatch {
        let Output { function, ty, has_entries, calculated, buffers } = &mut self.outputs[number];
        let OutputBuffers { entries, positions, codes, texts, values, expanded, valid } = &mut **buffers;
        let has_nulls = self.present < self.rows;
        // The values that are needed, or `None` for all.
        let needed = match rows {
            None => None,
            Some(rows) if !has_nulls => Some(rows),
            Some(rows) => {
                find_present(self.valid, rows, positions, valid);
                Some(&positions[..])
            }
        };
        let count = needed.map_or(self.present, |needed| needed.len());
        values.resize(ROOM * ty.width(), 0);

        let mut out = values.as_ptr();
        if self.has_codes {
            let codes = needed.map_or(&self.codes[..count], |needed| {
                pick(&self.codes[..], needed, codes);
                &codes[..count]
            });
            // If the dictionary is large and few values are needed, it's not worth calculating all of it.
            let is_entry = function.is_none() || *has_entries || {
                *calculated += count;
                *calculated >= self.dictionary.len()
            };
            match function {
                Some(function) if !is_entry => {
                    texts.resize(ROOM, Text::default());
                    look_up(self.dictionary, codes, texts);
                    unsafe { function(texts.as_ptr(), count, values.as_mut_ptr()) };
                }
                _ => {
                    if let Some(function) = function
                        && !std::mem::replace(has_entries, true)
                    {
                        entries.resize(self.dictionary.len() * ty.width(), 0);
                        unsafe { function(self.dictionary.as_ptr(), self.dictionary.len(), entries.as_mut_ptr()) };
                    }
                    let from = if function.is_some() { entries.as_ptr() } else { self.dictionary.as_ptr().cast() };
                    if count > 0 {
                        unsafe { decode(Decoder::Gather { ty: *ty })(from, count.div_ceil(ROWS_PER_STEP), codes.as_ptr().cast_mut().cast(), values.as_mut_ptr()) };
                    }
                }
            }
        } else {
            let texts = needed.map_or(&self.texts[..], |needed| {
                pick(self.texts, needed, texts);
                &texts[..]
            });
            match function {
                Some(function) => _ = unsafe { function(texts.as_ptr(), count, values.as_mut_ptr()) },
                None => out = texts.as_ptr().cast(),
            }
        }

        if !has_nulls {
            return ColumnBatch { values: out, valid: null() };
        }
        let (rows, valid) = rows.map_or((self.rows, &mut *self.valid), |rows| (rows.len(), valid));
        expanded.resize(ROOM * ty.width(), 0);
        if count > 0 {
            unsafe { decode(Decoder::Expand { ty: *ty })(out, rows.div_ceil(8), valid.as_mut_ptr(), expanded.as_mut_ptr()) };
        }
        ColumnBatch { values: expanded.as_ptr(), valid: valid.as_ptr() }
    }
}

/// Finds out which values belong to some rows, and which of these rows have one. After the numbers of the rows and the
/// positions come 7 zeros.
fn find_present(valid: &[u8], rows: &[u32], positions: &mut Vec<u32>, bits: &mut Vec<u8>) {
    positions.clear();
    bits.clear();
    bits.resize(rows.len().div_ceil(64) * 8, 0);
    // Rows are in order, so the values before each one only have to be counted once.
    let (mut byte, mut before) = (0, 0);
    for (i, row) in rows.iter().enumerate() {
        let at = *row as usize / 8;
        while byte < at {
            before += valid[byte].count_ones();
            byte += 1;
        }
        let bit = valid[at] >> (row % 8) & 1;
        if bit == 1 {
            positions.push(before + (valid[at] & ((1 << (row % 8)) - 1)).count_ones());
        }
        bits[i / 8] |= bit << (i % 8);
    }
    let count = positions.len();
    positions.extend([0; ROWS_PER_STEP]);
    positions.truncate(count);
}

/// Picks the values at some positions, followed by some that don't matter.
fn pick<T: Copy + Default>(from: &[T], positions: &[u32], to: &mut Vec<T>) {
    to.clear();
    to.extend(positions.iter().map(|at| from[*at as usize]));
    to.resize(ROOM, T::default());
}

fn look_up(dictionary: &[Text], codes: &[u32], to: &mut [Text]) {
    for (code, to) in codes.iter().zip(to) {
        *to = dictionary[*code as usize];
    }
}

/// The delta-packed lengths at the start of a page.
fn lengths(bytes: &[u8]) -> Vec<u32> {
    let mut content = Content::uncompressed(bytes);
    if bytes.is_empty() {
        return vec![];
    }
    let delta = Delta::new(&mut content);
    let count = delta.count;
    let mut lengths = vec![0; (count + 7) * 4];
    Values::new(ColumnType::Int32, Encoded::Delta(delta), content).read(count, &mut lengths, &mut vec![]);
    lengths.as_chunks().0[..count].iter().map(|len| u32::from_le_bytes(*len)).collect()
}

/// Reads strings, each of which comes after its length, and moves on.
///
/// # Safety
/// There must be as many as `to` has room for, and 16 readable bytes after them.
unsafe fn read_plain(at: &mut *const u8, to: &mut [Text]) {
    for text in to {
        unsafe {
            // The length and the next 12 bytes are already in the right place.
            let [first, rest] = at.cast::<[u64; 2]>().read_unaligned();
            let len = first as u32 as usize;
            let unused = SHORT_TEXT.saturating_sub(len);
            *text = if len > SHORT_TEXT {
                Text { first, rest: at.add(4) as u64 }
            } else {
                let all = (u128::from(rest) << 64 | u128::from(first)) << (8 * unused) >> (8 * unused);
                Text { first: all as u64, rest: (all >> 64) as u64 }
            };
            *at = at.add(4 + len);
        }
    }
}

impl<'a> Page<'a> {
    /// All of its content in one piece. The buffer is used if it's compressed.
    fn whole(&self, buffer: &mut Vec<u8>) -> &'a [u8] {
        if !self.snappy {
            return self.data;
        }
        let len = self.uncompressed_len + PADDING.max(crate::snappy::SLACK);
        if buffer.len() < len {
            buffer.resize(len, 0);
        }
        unsafe {
            crate::snappy::decompress(self.data, buffer.as_mut_ptr());
            from_raw_parts(buffer.as_ptr(), self.uncompressed_len)
        }
    }

    /// The levels and the codes of a page that has some.
    fn codes(&self, optional: bool, levels: &mut Vec<u8>, buffer: &mut Vec<u8>) -> (Option<&'a [u8]>, Values<'a>) {
        let (levels, mut content) = self.open(optional, levels, buffer);
        // Pages with only nulls can be empty.
        let width = if content.peek(1).is_empty() { 0 } else { content.read(|r| r.byte()) as usize };
        (levels, Values::new(ColumnType::Int32, Encoded::Dictionary(Codes::new(width, None)), content))
    }
}
