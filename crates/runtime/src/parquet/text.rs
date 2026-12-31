//! Reads a column with text in batches, or with something else that's stored like it. If the pages have codes, they are only checked, and [whoever needs them](crate::outputs)
//! looks up the values.

use super::{
    column::{Codes, Encoded, NestedPage, Opening, Values, check_codes, code_width, opening},
    content::{Content, PADDING, PageBuffer},
    metadata::{Encoding, Page, Physical},
    pages::{Ahead, Pages},
    runs::{Definition, Levels},
    strings::{StringBuffers, Strings},
    wide::{WideBuffers, WideKind, WideNumbers},
};
use crate::{
    broken::require,
    limit::{Buffer, ReadMemory},
    pick::{ROOM, find_some, pick, pick_at},
    sink::BATCH,
};
use compiler::{Bytes, ColumnType, ROWS_PER_STEP, TEXT_DECODE_SLACK, TEXT_SLACK};
use extension::{Dictionary, TextValues, Texts};
use std::ptr::null;

const _: () = assert!(TEXT_SLACK <= PADDING && TEXT_DECODE_SLACK <= PADDING);

/// Buffers for reading a column, which are reused for all morsels.
#[derive(Default)]
pub struct TextBuffers {
    dictionary_page: PageBuffer,
    dictionary: Buffer<Bytes>,
    /// The number of the last one, so that each of them has another.
    dictionaries: u64,
    wide: WideBuffers,
    /// The current page, if it was compressed.
    page: PageBuffer,
    ahead: Ahead,
    /// Earlier pages whose strings are still in use, and strings that had to be put together.
    strings: StringBuffers,
    levels: Buffer<u8>,
    /// If only some rows are read: where their values are, and which rows have one. And codes that aren't needed.
    positions: Vec<u32>,
    some_valid: Vec<u8>,
    all_codes: Vec<u32>,
    codes: Vec<u32>,
    texts: Vec<Bytes>,
    valid: Vec<u8>,
}

pub struct TextReader<'a> {
    /// Without them, there are no nulls.
    levels_mean: Option<Definition>,
    /// If its values are [numbers in the file](WideNumbers), which ones.
    wide: Option<WideKind>,
    wide_buffers: &'a mut WideBuffers,
    dictionary_page: Option<Page<'a>>,
    dictionary_buffer: Option<&'a mut PageBuffer>,
    /// The pages after `open`.
    pages: Pages<'a>,
    open: Option<OpenPage<'a>>,
    /// How many strings the dictionary has in the file. Codes have to be smaller than that.
    entries: usize,
    page: &'a mut PageBuffer,
    strings: &'a mut StringBuffers,
    memory: &'a ReadMemory<'a>,
    levels: &'a mut Buffer<u8>,
    positions: &'a mut Vec<u32>,
    some_valid: &'a mut Vec<u8>,
    all_codes: &'a mut Vec<u32>,
    /// It always has at least one string, because kernels also look up some codes that aren't real.
    dictionary: &'a mut Buffer<Bytes>,
    dictionaries: &'a mut u64,
    /// The values of the last batch, without gaps for nulls. All of them are codes, unless a page has none. Then all of them are texts.
    has_codes: bool,
    codes: &'a mut Vec<u32>,
    texts: &'a mut Vec<Bytes>,
    /// Which rows have a value, if some don't. How many rows there are, and how many of them have one.
    valid: &'a mut Vec<u8>,
    rows: usize,
    present: usize,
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
    Wide(WideNumbers<'a>),
}

impl<'a> TextReader<'a> {
    pub fn new(levels_mean: Option<Definition>, wide: Option<WideKind>, pages: Vec<Page<'a>>, buffers: &'a mut TextBuffers, memory: &'a ReadMemory<'a>) -> Self {
        let TextBuffers { dictionary_page, dictionary, dictionaries, wide: wide_buffers, page, ahead, strings, levels, positions, some_valid, all_codes, codes, texts, valid } = buffers;
        all_codes.resize(ROOM, 0);
        codes.resize(ROOM, 0);
        texts.resize(ROOM, Bytes::default());
        valid.resize(BATCH / 8 + 8, 0);
        // Those of another row group or file may not exist anymore.
        dictionary.clear();
        dictionary.push(Bytes::default());
        *dictionaries += 1;
        wide_buffers.dictionary.start_batch();
        let mut pages = Pages::new(pages, ahead, memory);
        TextReader {
            levels_mean,
            wide,
            wide_buffers,
            dictionary_page: pages.dictionary(),
            dictionary_buffer: Some(dictionary_page),
            pages,
            open: None,
            entries: 0,
            page,
            strings,
            memory,
            levels,
            positions,
            some_valid,
            all_codes,
            dictionary,
            dictionaries,
            has_codes: true,
            codes,
            texts,
            valid,
            rows: 0,
            present: 0,
        }
    }

    fn next_page(&mut self) -> OpenPage<'a> {
        self.keep_strings();
        let page = self.pages.next(self.page);
        let (levels, content) = page.open(self.levels_mean.is_some(), self.levels, self.how(&page), self.page, self.memory);
        let values = self.values_of(&page, content);
        OpenPage { rows: page.values, levels: levels.zip(self.levels_mean).map(|(levels, mean)| Levels::new(levels, mean)), values }
    }

    /// Opens the next page of a column with lists, and returns its levels. After that, this only reads values that aren't null. With `only_levels`, there are no
    /// values to read.
    pub fn next_nested(&mut self, levels: &mut [Buffer<u8>; 2], only_levels: bool) -> Option<NestedPage<'a>> {
        self.keep_strings();
        let page = self.pages.next_if_any(self.page)?;
        let how = if only_levels { Opening::InSteps } else { self.how(&page) };
        let (levels, content) = page.open_nested(levels, how, self.page, self.memory);
        self.open = (!only_levels).then(|| OpenPage { rows: page.values, levels: None, values: self.values_of(&page, content) });
        Some(NestedPage { values: page.values, levels })
    }

    fn how(&self, page: &Page) -> Opening {
        self.wide.map_or_else(|| how(page), |kind| opening(kind.physical(), page))
    }

    fn keep_strings(&mut self) {
        if !self.has_codes && self.present > 0 {
            // The buffer still has strings of this batch.
            self.strings.keep(self.page);
        }
    }

    fn values_of(&mut self, page: &Page<'a>, content: Content<'a>) -> PageValues<'a> {
        if page.encoding() == Encoding::Dictionary {
            self.load_dictionary();
            PageValues::Codes(Box::new(codes(content)))
        } else if let Some(kind) = self.wide {
            PageValues::Wide(WideNumbers::new(kind, page, content, self.wide_buffers, self.memory))
        } else {
            PageValues::Strings(Strings::new(page.encoding(), content, self.strings, self.memory))
        }
    }

    fn load_dictionary(&mut self) {
        let (Some(page), Some(buffer)) = (self.dictionary_page.take(), self.dictionary_buffer.take()) else { return };
        let (_, content) = page.open(false, &mut Buffer::default(), Opening::Whole, buffer, self.memory);
        // Each of them has a length, or that of all is known.
        let least = if let Some(Physical::FixedBytes(size)) = self.wide.map(WideKind::physical) { size } else { size_of::<u32>() };
        require(page.values <= content.len() / least, "a dictionary has fewer values than it says");
        self.entries = page.values;
        *self.dictionaries += 1;
        let count = page.values.max(1);
        // Functions of text can read some more, and numbers are written in whole steps.
        self.dictionary.make_room(count + ROOM - BATCH, self.memory);
        if let Some(kind) = self.wide {
            self.dictionary.resize(count.next_multiple_of(ROWS_PER_STEP), Bytes::default());
            WideNumbers::plain(kind, content).read(page.values, self.dictionary, &mut self.wide_buffers.dictionary, self.memory);
            return self.dictionary.truncate(count);
        }
        self.dictionary.resize(count, Bytes::default());
        Strings::new(Encoding::Plain, content, self.strings, self.memory).read(&mut self.dictionary[..page.values], self.strings, self.memory);
    }

    /// What was loaded last.
    pub fn texts(&self) -> Texts {
        let dictionary = || Dictionary { entries: self.dictionary.as_ptr(), count: self.dictionary.len(), number: *self.dictionaries };
        Texts {
            values: if self.has_codes { TextValues::Codes(self.codes.as_ptr(), dictionary()) } else { TextValues::Texts(self.texts.as_ptr()) },
            count: self.present,
            rows: self.rows,
            valid: if self.present < self.rows { self.valid.as_ptr() } else { null() },
        }
    }

    /// Whether the last values were all from the dictionary, so that their strings stay where they are.
    pub fn has_codes(&self) -> bool {
        self.has_codes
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
                rows = self.pages.skip(rows);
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
                PageValues::Strings(strings) => strings.pick(count, &[], &mut [], self.strings, self.memory),
                PageValues::Wide(numbers) => numbers.skip(count),
            }
            page.rows -= now;
            rows -= now;
        }
    }

    fn start_batch(&mut self) {
        self.strings.start_batch();
        (self.present, self.has_codes) = (0, true);
    }

    /// Reads the next rows, or only some of them, because nothing needs the others. The strings are valid until the next call.
    pub fn load(&mut self, rows: usize, only: Option<&[u32]>) {
        self.start_batch();
        self.rows = rows;
        if self.levels_mean.is_some() {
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
                (self.rows, self.present) = (only.len(), positions.len());
                // Pages without rows can come before this one, and have other encodings.
                self.has_codes = matches!(page.values, PageValues::Codes(_));
                match &mut page.values {
                    PageValues::Codes(values) => {
                        values.pick(count, positions, bytes(self.codes), bytes(self.all_codes), &mut vec![]);
                        check_codes(self.codes[..positions.len()].iter().copied(), self.entries);
                    }
                    PageValues::Strings(strings) => strings.pick(count, positions, self.texts, self.strings, self.memory),
                    PageValues::Wide(numbers) => {
                        let StringBuffers { memory, texts, .. } = &mut *self.strings;
                        texts.resize(ROOM, Bytes::default());
                        numbers.read(count, texts, memory, self.memory);
                        unsafe { pick(ColumnType::Text, texts.as_ptr(), positions, self.texts) };
                    }
                }
                self.codes[self.present..][..ROWS_PER_STEP].fill(0);
                return;
            }
            if self.has_codes && !matches!(page.values, PageValues::Codes(_)) {
                self.has_codes = false;
                unsafe { pick(ColumnType::Text, self.dictionary.as_ptr(), &self.codes[..self.present], self.texts) };
            }
            match &mut page.values {
                PageValues::Codes(values) => {
                    let codes = &mut self.codes[self.present..];
                    values.read(count, bytes(codes), &mut vec![]);
                    check_codes(codes[..count].iter().copied(), self.entries);
                    codes[count..][..ROWS_PER_STEP].fill(0);
                    if !self.has_codes {
                        let to = self.texts[self.present..].as_mut_ptr().cast();
                        unsafe { pick_at(ColumnType::Text, self.dictionary.as_ptr().cast(), codes.as_ptr(), count, to) };
                    }
                }
                PageValues::Strings(strings) => strings.read(&mut self.texts[self.present..][..count], self.strings, self.memory),
                PageValues::Wide(numbers) => numbers.read(count, &mut self.texts[self.present..], &mut self.strings.memory, self.memory),
            }
            done += n;
            self.present += count;
        }
    }
}

/// How to open a page.
fn how(page: &Page) -> Opening {
    let encoding = page.encoding();
    require(encoding.is_for(Physical::Bytes), "a page has an encoding that isn't for text");
    // Long literals can stay where they are. But they are at most 64 KB long, and wherever Snappy found something to
    // compress, it needs about as much of what came before. So that's only faster if this hardly ever happened.
    let is_literal = encoding == Encoding::DeltaLength && page.data.len() + page.data.len() / (32 << 10) >= page.uncompressed_len;
    if encoding == Encoding::Dictionary || is_literal { Opening::InSteps } else { Opening::Whole }
}

fn bytes(numbers: &mut [u32]) -> &mut [u8] {
    unsafe { std::slice::from_raw_parts_mut(numbers.as_mut_ptr().cast(), size_of_val(numbers)) }
}

/// The codes of a page.
fn codes(mut content: Content) -> Values {
    // Pages with only nulls can be empty.
    let width = if content.peek(1).is_empty() { 0 } else { code_width(&mut content) };
    Values::new(ColumnType::Int32, Encoded::Dictionary(Codes::new(width, None)), content)
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::{
        Error, Schema, Type,
        batch::TextKernels,
        limit::{QueryMemory, unlimited},
        outputs::{Outputs, OutputsBuffers, outputs_of},
        parquet::metadata::PageKind,
    };
    use compiler::{ColumnBatch, Pipelines};

    const TEXT: &str = "a string with an address";

    /// A page without compression, and with something after it. The second part of its kind are the levels.
    fn page<'a>(kind: PageKind<'a>, values: usize, data: &'a [u8]) -> Page<'a> {
        let data = &data[..data.len() - PADDING];
        Page { kind, repetition: &[], values, data, before: 0, after: 0, uncompressed_len: data.len(), codec: None, is_sampled: false }
    }

    /// How many rows it has, which of them to read if it isn't all, and what's there. Nulls are `None`.
    type Batch<'a> = (usize, Option<&'a [u32]>, &'a [Option<&'a str>]);

    fn check(pages: Vec<Page>, batches: &[Batch]) {
        let schema = Schema::unknown([("x".to_string(), Type::Text)]);
        let query = compiler::parse("SELECT x FROM t", |_| Ok::<_, Error>(schema.clone())).unwrap();
        let pipelines = Pipelines::new(&query.plan, compiler::Hashing::default()).unwrap();
        let memory = QueryMemory::new(usize::MAX);
        let (kernels, mut buffers) = (TextKernels::new(&pipelines.scan.columns, &memory), TextBuffers::default());
        let mut reader = TextReader::new(Some(Definition { present: 1, most: 1 }), None, pages, &mut buffers, unlimited());
        let mut of_outputs = OutputsBuffers::default();
        let mut outputs = Outputs::new(outputs_of(&kernels, &[0]), &mut of_outputs, unlimited());
        for (rows, some, expected) in batches {
            let padded = some.map(|some| [some, &[0; ROWS_PER_STEP]].concat());
            let some = padded.as_ref().map(|rows| &rows[..expected.len()]);
            outputs.start_batch();
            reader.load(*rows, some);
            let texts = reader.texts();
            let ColumnBatch { values, valid } = outputs.output(texts, 0, some.filter(|_| texts.rows == *rows)).unwrap();
            for (i, expected) in expected.iter().enumerate() {
                let is_valid = valid.is_null() || unsafe { *valid.add(i / 8) } >> (i % 8) & 1 == 1;
                assert_eq!(is_valid, expected.is_some());
                // Others may look at what's in place of a null.
                let text = unsafe { *values.cast::<Bytes>().add(i) };
                assert_eq!(unsafe { text.bytes() }, expected.unwrap_or("").as_bytes());
            }
        }
    }

    fn plain(strings: &[&str]) -> Vec<u8> {
        let strings = strings.iter().flat_map(|text| [&(text.len() as u32).to_le_bytes(), text.as_bytes()].concat());
        strings.chain([0; PADDING]).collect()
    }

    /// The strings from an earlier batch may not exist anymore.
    #[test]
    fn nulls_are_empty_strings() {
        // Two rows of which the second one is null, and then only nulls.
        let (text, nothing) = (plain(&[TEXT]), plain(&[]));
        let pages = vec![page(PageKind::V2(Encoding::Plain, &[2, 1, 2, 0]), 2, &text), page(PageKind::V2(Encoding::Plain, &[10, 0]), 5, &nothing)];
        check(pages, &[(2, None, &[Some(TEXT), None]), (3, None, &[None; 3]), (2, Some(&[1]), &[None])]);
    }

    /// A page without rows can have another encoding than the one after it.
    #[test]
    fn empty_pages() {
        let (entries, nothing) = (plain(&["b", TEXT, "c"]), plain(&[]));
        // A width of 2 bits, and 8 packed codes: 2, 1, 0, 1, 2, 1, 0, 1.
        let codes = [&[2, 3, 0b0100_0110, 0b0100_0110][..], &[0; PADDING]].concat();
        for some in [None, Some(&[1, 2][..])] {
            let empty = || page(PageKind::V2(Encoding::Plain, &[]), 0, &nothing);
            let codes = page(PageKind::V2(Encoding::Dictionary, &[16, 1]), 8, &codes);
            let pages = vec![page(PageKind::Dictionary, 3, &entries), empty(), codes, empty()];
            let all = [Some("c"), Some(TEXT), Some("b"), Some(TEXT), Some("c"), Some(TEXT), Some("b"), Some(TEXT)];
            check(pages, &[(8, some, if some.is_some() { &all[1..3] } else { &all })]);
        }
    }
}
