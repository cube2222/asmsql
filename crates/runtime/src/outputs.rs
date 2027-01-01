//! What a query needs of a column with [texts](Texts): the texts themselves, or functions of them. If they are codes, functions are only calculated once for each entry of the dictionary, and
//! looked up at the end.

use crate::{Result, batch::{Results, TextKernel, TextKernels, WorkBuffers}, limit::{Buffer, ReadMemory}};
use backend::Kernel;
use compiler::{Bytes, ColumnBatch, ColumnType, ROWS_PER_STEP, TEXT_SLACK};
use extension::{Dictionary, ReadBatch, TextValues, Texts, Unread};
use ::kernels::{cached::decode, generate::decode::Decoder, pick::{ROOM, find_some, pick, pick_at, pick_bits}};
use std::{ptr::null, slice::from_raw_parts, sync::OnceLock};

// Functions of text can also read this many bytes after the last string.
const _: () = assert!(TEXT_SLACK <= ROWS_PER_STEP * size_of::<Bytes>());
// Both are picked in the same way.
const _: () = assert!(size_of::<Unread>() == size_of::<Bytes>());

/// For something that a query needs of the column: the strings themselves, or a function of them.
#[derive(Default)]
struct OutputBuffers {
    /// The results for all entries of the dictionary, and memory for new strings that are part of them.
    entries: Buffer<u8>,
    entry_work: WorkBuffers,
    /// Which of the batch's values are needed, and what they are.
    positions: Vec<u32>,
    codes: Vec<u32>,
    texts: Vec<Bytes>,
    values: Results,
    /// The same at their rows.
    expanded: Vec<u8>,
    valid: Vec<u8>,
}

/// The same for all outputs of a column, and for numbers in place of its texts.
#[derive(Default)]
pub struct OutputsBuffers(Vec<OutputBuffers>, NumberBuffers);

#[derive(Default)]
struct NumberBuffers {
    positions: Vec<u32>,
    codes: Vec<u32>,
    valid: Vec<u8>,
    numbers: Vec<u32>,
    expanded: Vec<u32>,
}

impl NumberBuffers {
    /// The codes of these rows, without gaps for nulls, how many they are, and a bit for each row that says whether it has one.
    fn codes(&mut self, Texts { values, count: present, rows: all, valid }: Texts, rows: Option<&[u32]>) -> (*const u32, usize, *const u8) {
        let TextValues::Codes(all_codes, _) = values else { unreachable!("it has a dictionary") };
        let NumberBuffers { positions, codes, valid: some_valid, .. } = self;
        // If they are only for some rows, these are the ones.
        match rows.filter(|rows| rows.len() != all) {
            None => (all_codes, present, valid),
            Some(rows) if valid.is_null() => {
                unsafe { pick(ColumnType::Int32, all_codes, rows, codes) };
                (codes.as_ptr(), rows.len(), null())
            }
            Some(rows) => {
                find_some(unsafe { from_raw_parts(valid, all.div_ceil(8)) }, rows, positions, some_valid);
                unsafe { pick(ColumnType::Int32, all_codes, positions, codes) };
                (codes.as_ptr(), positions.len(), some_valid.as_ptr())
            }
        }
    }

    /// Makes gaps for nulls, where the number is 0.
    fn expand(&mut self, numbers: *const u32, count: usize, valid: *const u8, rows: usize) -> *const u32 {
        if valid.is_null() {
            return numbers;
        }
        self.expanded.resize(ROOM, 0);
        if count > 0 {
            unsafe { decode(Decoder::Expand { ty: ColumnType::Int32 })(numbers.cast(), rows.div_ceil(8), valid.cast_mut(), self.expanded.as_mut_ptr().cast()) };
        } else {
            self.expanded.fill(0);
        }
        self.expanded.as_ptr()
    }
}

struct Output<'a> {
    function: Option<TextKernel<'a>>,
    /// If it's a function of another output, which one.
    of: Option<usize>,
    ty: ColumnType,
    /// The number of the dictionary, whether its results are there, and how many values were calculated without them.
    dictionary: u64,
    has_entries: bool,
    calculated: usize,
    buffers: &'a mut OutputBuffers,
}

/// What the query needs of a column: a function of it, or of another output with this number, and the type of the result.
pub type Wanted<'a> = (Option<TextKernel<'a>>, Option<usize>, ColumnType);

/// The outputs are columns of the query, by number.
pub fn outputs_of<'a>(kernels: &'a TextKernels<'a>, outputs: &[usize]) -> Vec<Wanted<'a>> {
    let of = |column: usize| kernels.columns[column].of.map(|of| outputs.iter().position(|column| *column == of).expect("it's about the same column"));
    outputs.iter().map(|column| (kernels.get(*column), of(*column), kernels.columns[*column].ty)).collect()
}

/// Everything that the query needs of a column.
pub struct Outputs<'a> {
    all: Vec<Output<'a>>,
    numbers: &'a mut NumberBuffers,
    memory: &'a ReadMemory<'a>,
}

impl Output<'_> {
    /// Forgets the results for another dictionary.
    fn with(&mut self, dictionary: &Dictionary) -> &mut Self {
        if self.dictionary != dictionary.number {
            (self.dictionary, self.has_entries, self.calculated) = (dictionary.number, false, 0);
        }
        self
    }
}

impl<'a> Outputs<'a> {
    pub fn new(wanted: Vec<Wanted<'a>>, buffers: &'a mut OutputsBuffers, memory: &'a ReadMemory<'a>) -> Self {
        let OutputsBuffers(buffers, numbers) = buffers;
        buffers.resize_with(wanted.len(), Default::default);
        let output = |((function, of, ty), buffers)| Output { function, of, ty, dictionary: 0, has_entries: false, calculated: 0, buffers };
        Outputs { all: wanted.into_iter().zip(buffers).map(output).collect(), numbers, memory }
    }

    /// Has to be called before other rows are loaded.
    pub fn start_batch(&mut self) {
        self.all.iter_mut().for_each(|output| output.buffers.values.start_batch());
    }

    /// Something that the query needs of texts without nulls.
    pub fn of_all(&mut self, texts: Texts, number: usize) -> Result<*const u8> {
        Ok(self.output(texts, number, None)?.values)
    }

    /// Something that the query needs of a text in each of so many rows, or only in some of them. In place of nulls, there are empty ones.
    pub fn in_place(&mut self, ColumnBatch { values, valid }: ColumnBatch, all: usize, number: usize, rows: Option<&[u32]>) -> Result<ColumnBatch> {
        self.at_rows(Given::Texts(TextValues::Texts(values.cast())), valid, all, number, rows)
    }

    /// The same for JSON that nobody has read yet. `kernels` has one for each output.
    pub fn within_json(&mut self, ColumnBatch { values, valid }: ColumnBatch, (kernels, from): (&[&OnceLock<Kernel>], &dyn ReadBatch), all: usize, number: usize, rows: Option<&[u32]>) -> Result<ColumnBatch> {
        self.at_rows(Given::Unread(values.cast(), kernels, from), valid, all, number, rows)
    }

    /// A function of something that the reader has calculated, for so many rows.
    pub fn of_answer(&mut self, ColumnBatch { values, valid }: ColumnBatch, count: usize, number: usize) -> Result<ColumnBatch> {
        self.at_rows(Given::Answer(values), valid, count, number, None)
    }

    fn at_rows(&mut self, given: Given, valid: *const u8, all: usize, number: usize, rows: Option<&[u32]>) -> Result<ColumnBatch> {
        let source = Source { given, needed: rows, count: rows.map_or(all, |rows| rows.len()), memory: self.memory };
        let values = source.calculate(&mut self.all, number)?;
        let valid = match rows {
            Some(rows) if !valid.is_null() => {
                let some = &mut self.all[number].buffers.valid;
                unsafe { pick_bits(valid, rows, some) };
                some.as_ptr()
            }
            _ => valid,
        };
        Ok(ColumnBatch { values, valid })
    }

    /// For each of these rows, the number that somebody has for the entry of its text, or 0 if it's null. These stay there until the next call.
    pub fn as_numbers(&mut self, texts: Texts, rows: Option<&[u32]>, of_entries: &[u32]) -> *const u32 {
        let (codes, count, valid) = self.numbers.codes(texts, rows);
        let NumberBuffers { numbers, .. } = &mut *self.numbers;
        numbers.resize(ROOM, 0);
        // Every code has an entry.
        unsafe { pick_at(ColumnType::Int32, of_entries.as_ptr().cast(), codes, count, numbers.as_mut_ptr().cast()) };
        let numbers = numbers.as_ptr();
        self.numbers.expand(numbers, count, valid, rows.map_or(texts.rows, |rows| rows.len()))
    }

    /// The codes of these rows. They also stay there until the next call.
    pub fn codes(&mut self, texts: Texts, rows: Option<&[u32]>) -> ColumnBatch {
        let (codes, count, valid) = self.numbers.codes(texts, rows);
        ColumnBatch { values: self.numbers.expand(codes, count, valid, rows.map_or(texts.rows, |rows| rows.len())).cast(), valid }
    }

    /// The same for texts without gaps for nulls, for all of their rows or only for some of them. If it's called again for the same batch, it can only be for fewer rows.
    pub fn output(&mut self, Texts { values, count: present, rows: all, valid }: Texts, number: usize, rows: Option<&[u32]>) -> Result<ColumnBatch> {
        let has_nulls = !valid.is_null();
        let mut positions = std::mem::take(&mut self.all[number].buffers.positions);
        let mut some_valid = std::mem::take(&mut self.all[number].buffers.valid);
        // The values that are needed, or `None` for all.
        let needed = match rows {
            None => None,
            Some(rows) if !has_nulls => Some(rows),
            Some(rows) => {
                find_some(unsafe { from_raw_parts(valid, all.div_ceil(8)) }, rows, &mut positions, &mut some_valid);
                Some(&positions[..])
            }
        };
        let count = needed.map_or(present, |needed| needed.len());
        let out = Source { given: Given::Texts(values), needed, count, memory: self.memory }.calculate(&mut self.all, number)?;

        let Output { ty, buffers, .. } = &mut self.all[number];
        (buffers.positions, buffers.valid) = (positions, some_valid);
        if !has_nulls {
            return Ok(ColumnBatch { values: out, valid: null() });
        }
        let OutputBuffers { expanded, valid: some_valid, .. } = &mut **buffers;
        let (rows, valid) = rows.map_or((all, valid), |rows| (rows.len(), some_valid.as_ptr()));
        expanded.resize(ROOM * ty.width(), 0);
        if count > 0 {
            unsafe { decode(Decoder::Expand { ty: *ty })(out, rows.div_ceil(8), valid.cast_mut(), expanded.as_mut_ptr()) };
        } else {
            // What's there can have addresses that nothing is at anymore. Expanding also writes empty strings for nulls.
            expanded.fill(0);
        }
        Ok(ColumnBatch { values: expanded.as_ptr(), valid })
    }
}

/// What everything is calculated from.
#[derive(Clone, Copy)]
enum Given<'a> {
    Texts(TextValues),
    /// What the first function returns, because the reader has calculated that.
    Answer(*const u8),
    /// With the kernels for them, and who has them.
    Unread(*const Unread, &'a [&'a OnceLock<Kernel>], &'a dyn ReadBatch),
}

/// The texts of a batch.
struct Source<'a> {
    given: Given<'a>,
    /// The ones that are needed, or `None` for all, and how many that is.
    needed: Option<&'a [u32]>,
    count: usize,
    memory: &'a ReadMemory<'a>,
}

impl Source<'_> {
    /// The values of an output, without gaps for nulls.
    fn calculate(&self, outputs: &mut [Output], number: usize) -> Result<*const u8> {
        let (count, of) = (self.count, outputs[number].of);
        if let (Given::Answer(values), None) = (self.given, of) {
            return Ok(values);
        }
        if let Some(values) = outputs[number].buffers.values.get(count, self.needed) {
            return Ok(values);
        }
        // If the dictionary is large and few values are needed, it's not worth calculating all of it.
        let coded = match self.given {
            Given::Texts(TextValues::Codes(codes, dictionary)) => Some((codes, dictionary)).filter(|_| {
                let Output { function, has_entries, calculated, .. } = outputs[number].with(&dictionary);
                function.is_none() || *has_entries || {
                    *calculated += count;
                    *calculated >= dictionary.count
                }
            }),
            _ => None,
        };
        if let Some((codes, dictionary)) = coded {
            let entries = self.entries(&dictionary, outputs, number)?;
            let Output { ty, buffers, .. } = &mut outputs[number];
            let OutputBuffers { codes: some, values, .. } = &mut **buffers;
            let codes = self.needed.map_or(codes, |needed| {
                unsafe { pick(ColumnType::Int32, codes, needed, some) };
                some.as_ptr()
            });
            let (to, _) = values.add(count, *ty, self.needed);
            unsafe { pick_at(*ty, entries, codes, count, to) };
            return Ok(to);
        }
        let texts = of.map(|of| self.calculate(outputs, of)).transpose()?.map(|texts| texts.cast::<Bytes>());
        let Output { function, ty, buffers, .. } = &mut outputs[number];
        let OutputBuffers { codes: some_codes, texts: some_texts, values, .. } = &mut **buffers;
        if let (Given::Unread(unread, kernels, from), None) = (self.given, texts) {
            let unread = self.needed.map_or(unread, |needed| {
                unsafe { pick(ColumnType::Text, unread.cast(), needed, some_texts) };
                some_texts.as_ptr().cast()
            });
            let (to, work) = values.add(count, *ty, self.needed);
            let function = function.expect("only values within it are needed");
            unsafe { function.run_unread(kernels[number], from_raw_parts(unread, count), to, work, |unread| from.text_of(unread))? };
            return Ok(to);
        }
        let texts = texts.unwrap_or_else(|| match (self.given, self.needed) {
            (Given::Unread(..) | Given::Answer(_), _) => unreachable!("that was before"),
            (Given::Texts(TextValues::Texts(texts)), None) => texts,
            (Given::Texts(TextValues::Texts(texts)), Some(needed)) => {
                unsafe { pick(ColumnType::Text, texts, needed, some_texts) };
                some_texts.as_ptr()
            }
            (Given::Texts(TextValues::Codes(codes, Dictionary { entries, .. })), needed) => {
                let codes = needed.map_or(codes, |needed| {
                    unsafe { pick(ColumnType::Int32, codes, needed, some_codes) };
                    some_codes.as_ptr()
                });
                some_texts.resize(ROOM, Bytes::default());
                unsafe { pick_at(ColumnType::Text, entries.cast(), codes, count, some_texts.as_mut_ptr().cast()) };
                some_texts.as_ptr()
            }
        });
        let Some(function) = function else { return Ok(texts.cast()) };
        let (to, work) = values.add(count, *ty, self.needed);
        unsafe { function.run(texts, count, to, work)? };
        Ok(to)
    }

    /// The results for all entries of the dictionary, which are only calculated once.
    fn entries(&self, dictionary: &Dictionary, outputs: &mut [Output], number: usize) -> Result<*const u8> {
        let texts = if let Some(of) = outputs[number].of { self.entries(dictionary, outputs, of)?.cast() } else { dictionary.entries };
        let Output { function, ty, has_entries, buffers, .. } = outputs[number].with(dictionary);
        let Some(function) = function else { return Ok(texts.cast()) };
        let buffers = &mut **buffers;
        let entries = &mut buffers.entries;
        if !std::mem::replace(has_entries, true) {
            let size = dictionary.count * ty.width() + TEXT_SLACK;
            entries.make_room(size, self.memory);
            entries.resize(size, 0);
            unsafe { function.run(texts, dictionary.count, entries.as_mut_ptr(), &mut buffers.entry_work)? };
        }
        Ok(entries.as_ptr())
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::{Error, Schema, Type, limit::{QueryMemory, unlimited}};
    use compiler::Pipelines;

    fn padded(texts: &[&str]) -> Vec<Bytes> {
        texts.iter().map(|text| Bytes::new(text.as_bytes())).chain([Bytes::default(); ROWS_PER_STEP]).collect()
    }

    /// Each batch has other texts, but dictionaries are often as large as the one before, or in the same place.
    #[test]
    fn dictionaries_after_each_other() {
        let schema = Schema::unknown([("x".to_string(), Type::Text)]);
        let query = compiler::parse("SELECT upper(x), length(upper(x)) FROM t", |_| Ok::<_, Error>(schema.clone())).unwrap();
        let pipelines = Pipelines::new(&query.plan, compiler::Hashing::default()).unwrap();
        let (columns, memory) = (&pipelines.scan.columns, QueryMemory::new(usize::MAX));
        let all: Vec<usize> = (0..columns.len()).collect();
        let upper = columns.iter().position(|column| column.ty == ColumnType::Text && column.function.is_some()).expect("something needs it");
        let (kernels, mut buffers) = (TextKernels::new(columns, &memory), OutputsBuffers::default());
        let mut outputs = Outputs::new(outputs_of(&kernels, &all), &mut buffers, unlimited());

        let codes: Vec<u32> = [1, 0, 1, 1].into_iter().chain([0; ROWS_PER_STEP]).collect();
        let [first, second, plain] = [["a", "b"], ["c", "d"], ["e", "f"]].map(|texts| padded(&texts));
        // The second and the fourth row are null.
        let some_valid = [0b0101_u64];
        let dictionary = |entries: &[Bytes], number: u64| TextValues::Codes(codes.as_ptr(), Dictionary { entries: entries.as_ptr(), count: 2, number });
        for (values, count, rows, expected) in [
            (dictionary(&first, 1), 4, 4, &["B", "A", "B", "B"][..]),
            // Its results are there already.
            (dictionary(&first, 1), 2, 2, &["B", "A"]),
            (dictionary(&second, 2), 4, 4, &["D", "C", "D", "D"]),
            (TextValues::Texts(plain.as_ptr()), 2, 2, &["E", "F"]),
            (dictionary(&second, 2), 2, 4, &["D", "", "C", ""]),
            (dictionary(&first, 3), 4, 4, &["B", "A", "B", "B"]),
        ] {
            outputs.start_batch();
            let texts = Texts { values, count, rows, valid: if count < rows { some_valid.as_ptr().cast() } else { null() } };
            let ColumnBatch { values, valid } = outputs.output(texts, upper, None).unwrap();
            let found: Vec<&[u8]> = (0..rows).map(|row| unsafe { (*values.cast::<Bytes>().add(row)).bytes() }).collect();
            assert_eq!((found, valid.is_null()), (expected.iter().map(|text| text.as_bytes()).collect(), count == rows));
            // Of these, only the first and the third one.
            let some: Vec<u32> = [0, 2].into_iter().chain([0; ROWS_PER_STEP - 1]).collect();
            if rows == 4 {
                let ColumnBatch { values, .. } = outputs.output(texts, upper, Some(&some[..2])).unwrap();
                let found = [0, 1].map(|row| unsafe { (*values.cast::<Bytes>().add(row)).bytes() });
                assert_eq!(found, [expected[0], expected[2]].map(str::as_bytes));
            }
        }
    }
}
