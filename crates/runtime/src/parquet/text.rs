//! Reads a column with text in batches. If the pages have codes, the values are only looked up at the end, and so are
//! the results of functions, which only have to be calculated once for each entry of the dictionary.

use super::{
    column::{Codes, Encoded, Values, gather},
    content::PADDING,
    metadata::{Encoding, Page, PageKind},
    runs::{Levels, find_present},
    strings::{StringBuffers, Strings},
};
use crate::{batch::TextKernels, kernels::decode, sink::BATCH};
use compiler::{ColumnBatch, ColumnType, DECODE_SLACK, Decoder, ROWS_PER_STEP, TEXT_DECODE_SLACK, TEXT_SLACK, Text, TextFn};
use std::{iter::Peekable, ptr::null, slice::from_raw_parts, vec::IntoIter};

const _: () = assert!(TEXT_SLACK <= PADDING && DECODE_SLACK <= PADDING && TEXT_DECODE_SLACK <= PADDING);

/// Kernels work on this many values at once, so there has to be room for more than a batch.
const ROOM: usize = BATCH + ROWS_PER_STEP;

/// Buffers for reading a column, which are reused for all morsels.
#[derive(Default)]
pub struct TextBuffers {
    dictionary_page: Vec<u8>,
    dictionary: Vec<Text>,
    /// The current page, if it was compressed.
    page: Vec<u8>,
    /// Earlier pages whose strings are still in use, and strings that had to be put together.
    strings: StringBuffers,
    levels: Vec<u8>,
    /// The values of a batch that aren't null: codes, unless a page has none. Then all of them are strings.
    codes: Vec<u32>,
    texts: Vec<Text>,
    valid: Vec<u8>,
    /// If only some rows are read: where their values are, and which rows have one. And codes that aren't needed.
    positions: Vec<u32>,
    some_valid: Vec<u8>,
    all_codes: Vec<u32>,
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
    strings: &'a mut StringBuffers,
    levels: &'a mut Vec<u8>,
    codes: &'a mut Vec<u32>,
    texts: &'a mut Vec<Text>,
    valid: &'a mut Vec<u8>,
    positions: &'a mut Vec<u32>,
    some_valid: &'a mut Vec<u8>,
    all_codes: &'a mut Vec<u32>,
    /// How many rows of the current batch were read, whether that's all of them, how many of them have a value, and whether
    /// these are codes.
    rows: usize,
    has_all: bool,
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
    Strings(Strings<'a>),
}

impl<'a> TextReader<'a> {
    /// The outputs are columns of the query, by number.
    pub fn new(optional: bool, pages: Vec<Page<'a>>, buffers: &'a mut TextBuffers, kernels: &TextKernels, outputs: &[usize]) -> Self {
        let TextBuffers { dictionary_page, dictionary, page, strings, levels, codes, texts, valid, positions, some_valid, all_codes, outputs: output_buffers } = buffers;
        codes.resize(ROOM, 0);
        texts.resize(ROOM, Text::default());
        valid.resize(BATCH / 8 + 8, 0);
        all_codes.resize(ROOM, 0);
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
            strings,
            levels,
            codes,
            texts,
            valid,
            positions,
            some_valid,
            all_codes,
            rows: 0,
            has_all: true,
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
            self.strings.keep(self.page);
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
        OpenPage { rows: page.values, levels: levels.map(Levels::new), values: PageValues::Strings(Strings::new(encoding, bytes)) }
    }

    fn load_dictionary(&mut self) {
        let (Some(page), Some(buffer)) = (self.dictionary_page.take(), self.dictionary_buffer.take()) else { return };
        self.dictionary.clear();
        // Kernels also look up some codes that aren't real.
        self.dictionary.resize(page.values.max(1), Text::default());
        // Functions of text can read some more.
        self.dictionary.reserve(TEXT_SLACK / size_of::<Text>());
        Strings::new(Encoding::Plain, page.whole(buffer)).read(&mut self.dictionary[..page.values], self.strings);
    }

    /// Moves on without looking at these rows. The strings of the last batch can't be used anymore.
    pub fn skip(&mut self, mut rows: usize) {
        if rows > 0 {
            self.start_batch();
        }
        while rows > 0 {
            let Some(page) = self.open.as_mut().filter(|page| page.rows > rows) else {
                rows -= self.open.take().map_or(0, |page| page.rows);
                // Pages where nothing is needed don't even have to be decompressed.
                while let Some(page) = self.pages.next_if(|page| page.values <= rows) {
                    rows -= page.values;
                }
                if rows > 0 {
                    self.open = Some(self.next_page());
                }
                continue;
            };
            let now = rows.min(BATCH);
            let are_present = page.levels.as_mut().is_none_or(|levels| levels.skip_present(now));
            self.valid.fill(0);
            let count = if are_present { now } else { page.levels.as_mut().map_or(now, |levels| levels.read(self.valid, 0, now)) };
            match &mut page.values {
                PageValues::Codes(values) => values.skip(count, bytes(self.codes), &mut vec![]),
                PageValues::Strings(strings) => strings.pick(count, &[], &mut [], self.strings),
            }
            page.rows -= now;
            rows -= now;
        }
    }

    fn start_batch(&mut self) {
        self.strings.start_batch();
        (self.present, self.has_codes) = (0, true);
    }

    /// Reads the next rows, or just some of them, if the query won't need others later (`are_last`). The strings are valid
    /// until the next call.
    pub fn load(&mut self, rows: usize, some: Option<&[u32]>, are_last: bool) {
        let only = some.filter(|_| are_last || self.outputs.len() == 1);
        self.start_batch();
        (self.rows, self.has_all) = (rows, true);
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
            // If there are no nulls in the batch, nobody needs the bits.
            let are_present = n == rows && page.levels.as_mut().is_none_or(|levels| levels.skip_present(n));
            let count = if are_present { n } else { page.levels.as_mut().map_or(n, |levels| levels.read(self.valid, done, n)) };
            page.rows -= n;
            if n == rows && let Some(only) = only {
                let positions = if are_present {
                    only
                } else {
                    find_some(self.valid, only, self.positions, self.some_valid);
                    self.valid[..self.some_valid.len()].copy_from_slice(self.some_valid);
                    &self.positions[..]
                };
                (self.rows, self.has_all, self.present) = (only.len(), false, positions.len());
                match &mut page.values {
                    PageValues::Codes(values) => values.pick(count, positions, bytes(self.codes), bytes(self.all_codes), &mut vec![]),
                    PageValues::Strings(strings) => {
                        self.has_codes = false;
                        strings.pick(count, positions, self.texts, self.strings);
                    }
                }
                self.codes[self.present..][..ROWS_PER_STEP].fill(0);
                return;
            }
            match &mut page.values {
                PageValues::Codes(values) => {
                    let codes = &mut self.codes[self.present..];
                    values.read(count, bytes(codes), &mut vec![]);
                    codes[count..][..ROWS_PER_STEP].fill(0);
                    if !self.has_codes {
                        let to = self.texts[self.present..].as_mut_ptr().cast();
                        unsafe { gather(ColumnType::Text, self.dictionary.as_ptr().cast(), codes.as_ptr(), count, to) };
                    }
                }
                PageValues::Strings(strings) => {
                    if std::mem::take(&mut self.has_codes) {
                        pick(ColumnType::Text, self.dictionary, &self.codes[..self.present], self.texts);
                    }
                    strings.read(&mut self.texts[self.present..][..count], self.strings);
                }
            }
            done += n;
            self.present += count;
        }
    }

    /// Something that the query needs, at all rows of the batch or only at some of them. If only some were read, they have to
    /// be the same.
    pub fn output(&mut self, number: usize, rows: Option<&[u32]>) -> ColumnBatch {
        let rows = rows.filter(|_| self.has_all);
        let Output { function, ty, has_entries, calculated, buffers } = &mut self.outputs[number];
        let OutputBuffers { entries, positions, codes, texts, values, expanded, valid } = &mut **buffers;
        let has_nulls = self.present < self.rows;
        // The values that are needed, or `None` for all.
        let needed = match rows {
            None => None,
            Some(rows) if !has_nulls => Some(rows),
            Some(rows) => {
                find_some(self.valid, rows, positions, valid);
                Some(&positions[..])
            }
        };
        let count = needed.map_or(self.present, |needed| needed.len());
        values.resize(ROOM * ty.width(), 0);

        let mut out = values.as_ptr();
        if self.has_codes {
            let codes = needed.map_or(&self.codes[..count], |needed| {
                pick(ColumnType::Int32, self.codes, needed, codes);
                &codes[..count]
            });
            // If the dictionary is large and few values are needed, it's not worth calculating all of it.
            let is_entry = function.is_none() || *has_entries || {
                *calculated += count;
                *calculated >= self.dictionary.len()
            };
            match function {
                Some(function) if !is_entry => {
                    pick(ColumnType::Text, self.dictionary, codes, texts);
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
                    unsafe { gather(*ty, from, codes.as_ptr(), count, values.as_mut_ptr()) };
                }
            }
        } else {
            let texts = needed.map_or(&self.texts[..], |needed| {
                pick(ColumnType::Text, self.texts, needed, texts);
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

/// Where the values of some rows of the batch are, and which rows have one. After the positions come 7 zeros.
fn find_some(all: &[u8], rows: &[u32], positions: &mut Vec<u32>, valid: &mut Vec<u8>) {
    valid.clear();
    valid.resize(rows.len().div_ceil(64) * 8, 0);
    find_present(all, 0, rows, 0..rows.len(), positions, valid);
    let count = positions.len();
    positions.extend([0; ROWS_PER_STEP]);
    positions.truncate(count);
}

fn bytes(numbers: &mut [u32]) -> &mut [u8] {
    unsafe { std::slice::from_raw_parts_mut(numbers.as_mut_ptr().cast(), size_of_val(numbers)) }
}

/// Picks the values at some positions, after which come 7 zeros.
fn pick<T>(ty: ColumnType, from: &[T], positions: &[u32], to: &mut Vec<T>)
where
    T: Copy + Default,
{
    to.resize(ROOM, T::default());
    unsafe { gather(ty, from.as_ptr().cast(), positions.as_ptr(), positions.len(), to.as_mut_ptr().cast()) };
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
