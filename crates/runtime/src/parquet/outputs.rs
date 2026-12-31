//! What a query needs of a column with texts: the texts themselves, or functions of them. The values can also be something else that's stored like texts, such as [lists](super::lists).
//! Whoever reads the column only says [what's there](Loaded). If that's codes, functions are only calculated once for each entry of the dictionary, and looked up at the end.

use super::{column::gather, runs::find_present};
use crate::{
    Result,
    batch::{Results, TextKernel, TextKernels, WorkBuffers},
    kernels::decode,
    limit::{Buffer, ReadMemory},
    sink::BATCH,
};
use compiler::{Bytes, ColumnBatch, ColumnType, Decoder, ROWS_PER_STEP, TEXT_SLACK};
use std::ptr::null;

/// Kernels work on this many values at once, so there has to be room for more than a batch. Functions of text can also read
/// [`TEXT_SLACK`] bytes after the last string.
pub const ROOM: usize = BATCH + ROWS_PER_STEP;
const _: () = assert!(TEXT_SLACK <= ROWS_PER_STEP * size_of::<Bytes>());

/// For the rows of a batch.
#[derive(Default)]
pub struct LoadedBuffers {
    codes: Vec<u32>,
    texts: Vec<Bytes>,
    valid: Vec<u8>,
}

/// What a reader has of a column for the rows of a batch. The values have no gaps for nulls.
pub struct Loaded<'a> {
    /// It always has at least one string, because kernels also look up some codes that aren't real.
    pub dictionary: &'a mut Buffer<Bytes>,
    /// All values are codes, unless a page has none. Then all of them are texts.
    pub has_codes: bool,
    pub codes: &'a mut Vec<u32>,
    pub texts: &'a mut Vec<Bytes>,
    /// Which rows have a value, if some don't.
    pub valid: &'a mut Vec<u8>,
    /// How many rows were read, whether that's all of them, and how many of them have a value.
    pub rows: usize,
    pub has_all: bool,
    pub present: usize,
}

impl<'a> Loaded<'a> {
    pub fn new(dictionary: &'a mut Buffer<Bytes>, LoadedBuffers { codes, texts, valid }: &'a mut LoadedBuffers) -> Self {
        codes.resize(ROOM, 0);
        texts.resize(ROOM, Bytes::default());
        valid.resize(BATCH / 8 + 8, 0);
        // Those of another row group or file may not exist anymore.
        dictionary.clear();
        dictionary.push(Bytes::default());
        Loaded { dictionary, has_codes: true, codes, texts, valid, rows: 0, has_all: true, present: 0 }
    }
}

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

/// The same for all outputs of a column.
#[derive(Default)]
pub struct OutputsBuffers(Vec<OutputBuffers>);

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
    memory: &'a ReadMemory<'a>,
}

impl<'a> Outputs<'a> {
    pub fn new(wanted: Vec<Wanted<'a>>, buffers: &'a mut OutputsBuffers, memory: &'a ReadMemory<'a>) -> Self {
        buffers.0.resize_with(wanted.len(), Default::default);
        let output = |((function, of, ty), buffers)| Output { function, of, ty, has_entries: false, calculated: 0, buffers };
        Outputs { all: wanted.into_iter().zip(&mut buffers.0).map(output).collect(), memory }
    }

    /// Has to be called before other rows are loaded.
    pub fn start_batch(&mut self) {
        self.all.iter_mut().for_each(|output| output.buffers.values.start_batch());
    }

    /// Whether nothing is calculated from the values, and there's only a single output.
    pub fn are_only_values(&self) -> bool {
        matches!(&self.all[..], [Output { function: None, .. }])
    }

    /// Whether the rest of the batch isn't needed if only some rows are asked for. `are_last` is whether no other column needs it.
    pub fn need_only_some(&self, are_last: bool) -> bool {
        are_last || self.all.len() == 1
    }

    /// The texts themselves, if they are the last output, for a batch without nulls.
    pub fn texts(&mut self, loaded: &mut Loaded) -> Result<*const u8> {
        Ok(self.output(loaded, self.all.len() - 1, None)?.values)
    }

    /// Something that the query needs, at all rows of the batch or only at some of them. If only some were read, they have to
    /// be the same. If it's called again for the same batch, it can only be for fewer rows.
    pub fn output(&mut self, loaded: &mut Loaded, number: usize, rows: Option<&[u32]>) -> Result<ColumnBatch> {
        let rows = rows.filter(|_| loaded.has_all);
        let has_nulls = loaded.present < loaded.rows;
        let mut positions = std::mem::take(&mut self.all[number].buffers.positions);
        let mut some_valid = std::mem::take(&mut self.all[number].buffers.valid);
        // The values that are needed, or `None` for all.
        let needed = match rows {
            None => None,
            Some(rows) if !has_nulls => Some(rows),
            Some(rows) => {
                find_some(loaded.valid, rows, &mut positions, &mut some_valid);
                Some(&positions[..])
            }
        };
        let count = needed.map_or(loaded.present, |needed| needed.len());
        let source = Source { dictionary: loaded.dictionary, codes: loaded.has_codes.then_some(&loaded.codes[..]), texts: loaded.texts, needed, count, memory: self.memory };
        let out = source.calculate(&mut self.all, number)?;

        let Output { ty, buffers, .. } = &mut self.all[number];
        (buffers.positions, buffers.valid) = (positions, some_valid);
        if !has_nulls {
            return Ok(ColumnBatch { values: out, valid: null() });
        }
        let OutputBuffers { expanded, valid, .. } = &mut **buffers;
        let (rows, valid) = rows.map_or((loaded.rows, &mut *loaded.valid), |rows| (rows.len(), valid));
        expanded.resize(ROOM * ty.width(), 0);
        if count > 0 {
            unsafe { decode(Decoder::Expand { ty: *ty })(out, rows.div_ceil(8), valid.as_mut_ptr(), expanded.as_mut_ptr()) };
        } else {
            // What's there can have addresses that nothing is at anymore. Expanding also writes empty strings for nulls.
            expanded.fill(0);
        }
        Ok(ColumnBatch { values: expanded.as_ptr(), valid: valid.as_ptr() })
    }
}

/// The values of a batch that aren't null.
struct Source<'a> {
    dictionary: &'a [Bytes],
    /// If there are none, the values are in `texts`.
    codes: Option<&'a [u32]>,
    texts: &'a [Bytes],
    /// The ones that are needed, or `None` for all, and how many that is.
    needed: Option<&'a [u32]>,
    count: usize,
    memory: &'a ReadMemory<'a>,
}

impl Source<'_> {
    /// The values of an output, without gaps for nulls.
    fn calculate(&self, outputs: &mut [Output], number: usize) -> Result<*const u8> {
        let (count, of) = (self.count, outputs[number].of);
        if let Some(values) = outputs[number].buffers.values.get(count) {
            return Ok(values);
        }
        // If the dictionary is large and few values are needed, it's not worth calculating all of it.
        let is_entry = self.codes.is_some() && {
            let Output { function, has_entries, calculated, .. } = &mut outputs[number];
            function.is_none() || *has_entries || {
                *calculated += count;
                *calculated >= self.dictionary.len()
            }
        };
        let entries = is_entry.then(|| self.entries(outputs, number)).transpose()?;
        let texts = of.filter(|_| !is_entry).map(|of| self.calculate(outputs, of)).transpose()?.map(|texts| texts.cast::<Bytes>());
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
            Ok(to)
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
            let Some(function) = function else { return Ok(texts.cast()) };
            let (to, work) = values.add(count, *ty);
            unsafe { function.run(texts, count, to, work)? };
            Ok(to)
        }
    }

    /// The results for all entries of the dictionary, which are only calculated once.
    fn entries(&self, outputs: &mut [Output], number: usize) -> Result<*const u8> {
        let texts = if let Some(of) = outputs[number].of { self.entries(outputs, of)?.cast() } else { self.dictionary.as_ptr() };
        let Output { function, ty, has_entries, buffers, .. } = &mut outputs[number];
        let Some(function) = function else { return Ok(texts.cast()) };
        let buffers = &mut **buffers;
        let entries = &mut buffers.entries;
        if !std::mem::replace(has_entries, true) {
            let size = self.dictionary.len() * ty.width() + TEXT_SLACK;
            entries.make_room(size, self.memory);
            entries.resize(size, 0);
            unsafe { function.run(texts, self.dictionary.len(), entries.as_mut_ptr(), &mut buffers.entry_work)? };
        }
        Ok(entries.as_ptr())
    }
}

/// Where the values of some rows of the batch are, and which rows have one. After the positions come 7 zeros.
pub fn find_some(all: &[u8], rows: &[u32], positions: &mut Vec<u32>, valid: &mut Vec<u8>) {
    valid.clear();
    valid.resize(rows.len().div_ceil(64) * 8, 0);
    find_present(all, 0, rows, 0..rows.len(), positions, valid);
    let count = positions.len();
    positions.extend([0; ROWS_PER_STEP]);
    positions.truncate(count);
}

/// Picks the values at some positions, after which come 7 zeros.
pub fn pick<T>(ty: ColumnType, from: &[T], positions: &[u32], to: &mut Vec<T>)
where
    T: Copy + Default,
{
    to.resize(ROOM, T::default());
    unsafe { gather(ty, from.as_ptr().cast(), positions.as_ptr(), positions.len(), to.as_mut_ptr().cast()) };
}
