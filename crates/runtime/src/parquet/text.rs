//! Reads a column with text in batches. If the pages have codes, the values are only looked up at the end, and so are
//! the results of functions, which only have to be calculated once for each entry of the dictionary.

use super::{
    column::{Codes, Encoded, Values, check_codes, code_width, gather},
    content::{Content, PADDING, PageBuffer},
    metadata::{Encoding, Page, PageKind, Physical},
    pages::{Ahead, Pages},
    runs::{Levels, find_present},
    strings::{StringBuffers, Strings},
};
use crate::{
    batch::{Results, TextKernel, TextKernels, WorkBuffers},
    broken::require,
    kernels::decode,
    sink::BATCH,
};
use compiler::{ColumnBatch, ColumnType, Decoder, ROWS_PER_STEP, TEXT_DECODE_SLACK, TEXT_SLACK, Text};
use std::ptr::null;

const _: () = assert!(TEXT_SLACK <= PADDING && TEXT_DECODE_SLACK <= PADDING);

/// Kernels work on this many values at once, so there has to be room for more than a batch. Functions of text can also read
/// [`TEXT_SLACK`] bytes after the last string.
const ROOM: usize = BATCH + ROWS_PER_STEP;
const _: () = assert!(TEXT_SLACK <= ROWS_PER_STEP * size_of::<Text>());

/// Buffers for reading a column, which are reused for all morsels.
#[derive(Default)]
pub struct TextBuffers {
    dictionary_page: PageBuffer,
    dictionary: Vec<Text>,
    /// The current page, if it was compressed.
    page: PageBuffer,
    ahead: Ahead,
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
    /// The results for all entries of the dictionary, and memory for new strings that are part of them.
    entries: Vec<u8>,
    entry_work: WorkBuffers,
    /// Which of the batch's values are needed, and what they are.
    positions: Vec<u32>,
    codes: Vec<u32>,
    texts: Vec<Text>,
    values: Results,
    /// The same at their rows.
    expanded: Vec<u8>,
    valid: Vec<u8>,
}

struct Output<'a> {
    function: Option<TextKernel<'a>>,
    /// If it's a function of another output, which one.
    of: Option<usize>,
    ty: ColumnType,
    /// Whether the results for the dictionary are there, and how many values were calculated without them.
    has_entries: bool,
    calculated: usize,
    buffers: &'a mut OutputBuffers,
}

pub struct TextReader<'a> {
    optional: bool,
    dictionary_page: Option<Page<'a>>,
    dictionary_buffer: Option<&'a mut PageBuffer>,
    /// The pages after `open`.
    pages: Pages<'a>,
    open: Option<OpenPage<'a>>,
    /// It always has at least one string, because kernels also look up some codes that aren't real.
    dictionary: &'a mut Vec<Text>,
    /// How many of them are in the file. Codes have to be smaller than that.
    entries: usize,
    page: &'a mut PageBuffer,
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
    pub fn new(optional: bool, pages: Vec<Page<'a>>, buffers: &'a mut TextBuffers, kernels: &'a TextKernels<'a>, outputs: &[usize]) -> Self {
        let TextBuffers { dictionary_page, dictionary, page, ahead, strings, levels, codes, texts, valid, positions, some_valid, all_codes, outputs: output_buffers } = buffers;
        codes.resize(ROOM, 0);
        texts.resize(ROOM, Text::default());
        valid.resize(BATCH / 8 + 8, 0);
        all_codes.resize(ROOM, 0);
        output_buffers.resize_with(outputs.len(), Default::default);
        // Those of another row group or file may not exist anymore.
        dictionary.clear();
        dictionary.push(Text::default());
        let mut pages = Pages::new(pages, ahead);
        let output = |(&column, buffers): (&usize, &'a mut OutputBuffers)| {
            let of = kernels.columns[column].of.map(|of| outputs.iter().position(|column| *column == of).expect("it's about the same column"));
            Output { function: kernels.get(column), of, ty: kernels.columns[column].ty, has_entries: false, calculated: 0, buffers }
        };
        TextReader {
            optional,
            dictionary_page: pages.dictionary(),
            dictionary_buffer: Some(dictionary_page),
            pages,
            open: None,
            dictionary,
            entries: 0,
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
        if !self.has_codes && self.present > 0 {
            // The buffer still has strings of this batch.
            self.strings.keep(self.page);
        }
        let page = self.pages.next(self.page);
        let (PageKind::V1(encoding) | PageKind::V2(encoding, _)) = page.kind else { unreachable!("only the first page can be a dictionary") };
        require(encoding.is_for(Physical::Bytes), "a page has an encoding that isn't for text");
        // Long literals can stay where they are. But they are at most 64 KB long, and wherever Snappy found something to
        // compress, it needs about as much of what came before. So that's only faster if this hardly ever happened.
        let is_literal = encoding == Encoding::DeltaLength && page.data.len() + page.data.len() / (32 << 10) >= page.uncompressed_len;
        let (levels, content) = if encoding == Encoding::Dictionary || is_literal {
            page.open(self.optional, self.levels, self.page)
        } else {
            page.open_whole(self.optional, self.levels, self.page)
        };
        let values = if encoding == Encoding::Dictionary {
            self.load_dictionary();
            PageValues::Codes(Box::new(codes(content)))
        } else {
            PageValues::Strings(Strings::new(encoding, content))
        };
        OpenPage { rows: page.values, levels: levels.map(Levels::new), values }
    }

    fn load_dictionary(&mut self) {
        let (Some(page), Some(buffer)) = (self.dictionary_page.take(), self.dictionary_buffer.take()) else { return };
        let (_, content) = page.open_whole(false, &mut vec![], buffer);
        // Each of them has a length.
        require(page.values <= content.len() / size_of::<u32>(), "a dictionary has fewer values than it says");
        self.entries = page.values;
        self.dictionary.resize(page.values.max(1), Text::default());
        // Functions of text can read some more.
        self.dictionary.reserve(TEXT_SLACK / size_of::<Text>());
        Strings::new(Encoding::Plain, content).read(&mut self.dictionary[..page.values], self.strings);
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
                PageValues::Strings(strings) => strings.pick(count, &[], &mut [], self.strings),
            }
            page.rows -= now;
            rows -= now;
        }
    }

    fn start_batch(&mut self) {
        self.strings.start_batch();
        (self.present, self.has_codes) = (0, true);
        self.outputs.iter_mut().for_each(|output| output.buffers.values.start_batch());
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
                // Pages without rows can come before this one, and have other encodings.
                self.has_codes = matches!(page.values, PageValues::Codes(_));
                match &mut page.values {
                    PageValues::Codes(values) => {
                        values.pick(count, positions, bytes(self.codes), bytes(self.all_codes), &mut vec![]);
                        check_codes(self.codes[..positions.len()].iter().copied(), self.entries);
                    }
                    PageValues::Strings(strings) => strings.pick(count, positions, self.texts, self.strings),
                }
                self.codes[self.present..][..ROWS_PER_STEP].fill(0);
                return;
            }
            match &mut page.values {
                PageValues::Codes(values) => {
                    let codes = &mut self.codes[self.present..];
                    values.read(count, bytes(codes), &mut vec![]);
                    check_codes(codes[..count].iter().copied(), self.entries);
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
    /// be the same. If it's called again for the same batch, it can only be for fewer rows.
    pub fn output(&mut self, number: usize, rows: Option<&[u32]>) -> ColumnBatch {
        let rows = rows.filter(|_| self.has_all);
        let has_nulls = self.present < self.rows;
        let mut positions = std::mem::take(&mut self.outputs[number].buffers.positions);
        let mut some_valid = std::mem::take(&mut self.outputs[number].buffers.valid);
        // The values that are needed, or `None` for all.
        let needed = match rows {
            None => None,
            Some(rows) if !has_nulls => Some(rows),
            Some(rows) => {
                find_some(self.valid, rows, &mut positions, &mut some_valid);
                Some(&positions[..])
            }
        };
        let count = needed.map_or(self.present, |needed| needed.len());
        let source = Source { dictionary: self.dictionary, codes: self.has_codes.then_some(&self.codes[..]), texts: self.texts, needed, count };
        let out = source.calculate(&mut self.outputs, number);

        let Output { ty, buffers, .. } = &mut self.outputs[number];
        (buffers.positions, buffers.valid) = (positions, some_valid);
        if !has_nulls {
            return ColumnBatch { values: out, valid: null() };
        }
        let OutputBuffers { expanded, valid, .. } = &mut **buffers;
        let (rows, valid) = rows.map_or((self.rows, &mut *self.valid), |rows| (rows.len(), valid));
        expanded.resize(ROOM * ty.width(), 0);
        if count > 0 {
            unsafe { decode(Decoder::Expand { ty: *ty })(out, rows.div_ceil(8), valid.as_mut_ptr(), expanded.as_mut_ptr()) };
        } else {
            // What's there can have addresses that nothing is at anymore. Expanding also writes empty strings for nulls.
            expanded.fill(0);
        }
        ColumnBatch { values: expanded.as_ptr(), valid: valid.as_ptr() }
    }
}

/// The values of a batch that aren't null.
struct Source<'a> {
    dictionary: &'a [Text],
    /// If there are none, the values are in `texts`.
    codes: Option<&'a [u32]>,
    texts: &'a [Text],
    /// The ones that are needed, or `None` for all, and how many that is.
    needed: Option<&'a [u32]>,
    count: usize,
}

impl Source<'_> {
    /// The values of an output, without gaps for nulls.
    fn calculate(&self, outputs: &mut [Output], number: usize) -> *const u8 {
        let (count, of) = (self.count, outputs[number].of);
        if let Some(values) = outputs[number].buffers.values.get(count) {
            return values;
        }
        // If the dictionary is large and few values are needed, it's not worth calculating all of it.
        let is_entry = self.codes.is_some() && {
            let Output { function, has_entries, calculated, .. } = &mut outputs[number];
            function.is_none() || *has_entries || {
                *calculated += count;
                *calculated >= self.dictionary.len()
            }
        };
        let entries = is_entry.then(|| self.entries(outputs, number));
        let texts = of.filter(|_| !is_entry).map(|of| self.calculate(outputs, of).cast::<Text>());
        let Output { function, ty, buffers, .. } = &mut outputs[number];
        let OutputBuffers { codes: some_codes, texts: some_texts, values, .. } = &mut **buffers;
        let codes = self.codes.filter(|_| texts.is_none()).map(|codes| {
            self.needed.map_or(&codes[..count], |needed| {
                pick(ColumnType::Int32, codes, needed, some_codes);
                &some_codes[..count]
            })
        });
        if let (Some(entries), Some(codes)) = (entries, codes) {
            let (to, _) = values.add(count, *ty);
            unsafe { gather(*ty, entries, codes.as_ptr(), count, to) };
            to
        } else {
            let texts = texts.unwrap_or_else(|| match (codes, self.needed) {
                (Some(codes), _) => {
                    pick(ColumnType::Text, self.dictionary, codes, some_texts);
                    some_texts.as_ptr()
                }
                (None, Some(needed)) => {
                    pick(ColumnType::Text, self.texts, needed, some_texts);
                    some_texts.as_ptr()
                }
                (None, None) => self.texts.as_ptr(),
            });
            let Some(function) = function else { return texts.cast() };
            let (to, work) = values.add(count, *ty);
            unsafe { function.run(texts, count, to, work) }.expect("there are no lists in files");
            to
        }
    }

    /// The results for all entries of the dictionary, which are only calculated once.
    fn entries(&self, outputs: &mut [Output], number: usize) -> *const u8 {
        let texts = outputs[number].of.map_or(self.dictionary.as_ptr(), |of| self.entries(outputs, of).cast());
        let Output { function, ty, has_entries, buffers, .. } = &mut outputs[number];
        let Some(function) = function else { return texts.cast() };
        let buffers = &mut **buffers;
        let entries = &mut buffers.entries;
        if !std::mem::replace(has_entries, true) {
            entries.resize(self.dictionary.len() * ty.width() + TEXT_SLACK, 0);
            unsafe { function.run(texts, self.dictionary.len(), entries.as_mut_ptr(), &mut buffers.entry_work) }.expect("there are no lists in files");
        }
        entries.as_ptr()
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

/// The codes of a page.
fn codes(mut content: Content) -> Values {
    // Pages with only nulls can be empty.
    let width = if content.peek(1).is_empty() { 0 } else { code_width(&mut content) };
    Values::new(ColumnType::Int32, Encoded::Dictionary(Codes::new(width, None)), content)
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::{Error, Schema, Type, limit::QueryMemory};
    use compiler::Pipelines;

    const TEXT: &str = "a string with an address";

    /// A page without compression, and with something after it. The second part of its kind are the levels.
    fn page<'a>(kind: PageKind<'a>, values: usize, data: &'a [u8]) -> Page<'a> {
        let data = &data[..data.len() - PADDING];
        Page { kind, values, data, before: 0, after: 0, uncompressed_len: data.len(), codec: None, is_sampled: false }
    }

    /// How many rows it has, which of them to read if it isn't all, and what's there. Nulls are `None`.
    type Batch<'a> = (usize, Option<&'a [u32]>, &'a [Option<&'a str>]);

    fn check(pages: Vec<Page>, batches: &[Batch]) {
        let schema = Schema::unknown([("x".to_string(), Type::Text)]);
        let query = compiler::parse("SELECT x FROM t", |_| Ok::<_, Error>(schema.clone())).unwrap();
        let pipelines = Pipelines::new(&query.plan, u32::MAX).unwrap();
        let memory = QueryMemory::new(usize::MAX);
        let (kernels, mut buffers) = (TextKernels::new(&pipelines.scan.columns, &memory), TextBuffers::default());
        let mut reader = TextReader::new(true, pages, &mut buffers, &kernels, &[0]);
        for (rows, some, expected) in batches {
            let padded = some.map(|some| [some, &[0; ROWS_PER_STEP]].concat());
            let some = padded.as_ref().map(|rows| &rows[..expected.len()]);
            reader.load(*rows, some, true);
            let ColumnBatch { values, valid } = reader.output(0, some);
            for (i, expected) in expected.iter().enumerate() {
                let is_valid = valid.is_null() || unsafe { *valid.add(i / 8) } >> (i % 8) & 1 == 1;
                assert_eq!(is_valid, expected.is_some());
                // Others may look at what's in place of a null.
                let text = unsafe { *values.cast::<Text>().add(i) };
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
