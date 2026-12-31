//! Reads columns with lists. A file only has their values, one after the other, and two [levels](super::metadata::Nesting) for each of them:
//!
//! ```text
//! rows                 repetition   definition   values
//! [7, NULL, 8]         0 1 1        3 2 3        7 8
//! []                   0            1
//! NULL                 0            0
//! [9]                  0            3            9
//! ```
//!
//! The values are read like those of any other column, but only the ones that aren't null, up to 2,048 at once. Then a kernel makes lists from them, which look like
//! strings to the rest of the engine. If the values are lists as well, the same happens again.
//!
//! A list can go on in the next page. That one is put together from several pieces.
//!
//! Often, no lists have to be made at all. Many functions only have a [question](super::answers) about them, such as `a[1]` or `5 = ANY(a)`, and `unnest` takes the values as
//! they are. Some others at least need less than the whole list. Then they get shorter ones, for which they return the same, see [`Needs`].

use super::{
    answers::{AnswerBuffers, Item, Look, Picks, Questions},
    column::{ColumnReader, NestedPage},
    metadata::{ListLevels, Nesting},
    present::PresentValues,
    runs::bits_at,
    strings::{BatchMemory, MOST_IN_BATCH},
    outputs::{Loaded, LoadedBuffers, Outputs, OutputsBuffers, outputs_of},
    text::TextReader,
    thrift::Reader,
};
use crate::{
    Error, Result,
    batch::{ListValues, Picked, TextKernels, gather},
    broken::require,
    kernels::{decode, level_rows, level_starts, levels_reached, make_lists, number_like, unpack_levels},
    limit::{Buffer, ReadMemory},
    sink::BATCH,
};
use compiler::{
    Bytes, ColumnBatch, ColumnType, Decoder, ROWS_PER_STEP, TEXT_SLACK, Type,
    levels::{LEVELS_AT_ONCE, PACKED_SLACK, POSITIONS_SLACK},
    lists::{Needs, RANGES_SLACK, RangesFn, RangesKind, RangesState, entry_width, ranges_size, values_of},
};
use std::{array::from_fn, ops::Range, ptr::{null, null_mut}, slice::from_raw_parts};

/// Buffers that are used again for the next morsel.
#[derive(Default)]
pub struct ListBuffers {
    levels: [Buffer<u8>; 2],
    nests: Vec<NestBuffers>,
    rows: Entries,
    /// Lists have no dictionary, but whoever uses these looks for one.
    dictionary: Buffer<Bytes>,
    loaded: LoadedBuffers,
    outputs: OutputsBuffers,
    answers: AnswerBuffers,
    items: Vec<Item>,
    picks: Picks,
}

/// Those, apart from what [`Questions`] need.
pub struct ReaderBuffers<'a> {
    levels: &'a mut [Buffer<u8>; 2],
    nests: &'a mut Vec<NestBuffers>,
    rows: &'a mut Entries,
    dictionary: &'a mut Buffer<Bytes>,
    loaded: &'a mut LoadedBuffers,
    outputs: &'a mut OutputsBuffers,
    items: &'a mut Vec<Item>,
    picks: &'a mut Picks,
}

impl ListBuffers {
    pub fn both(&mut self) -> (ReaderBuffers<'_>, &mut AnswerBuffers) {
        let ListBuffers { levels, nests, rows, dictionary, loaded, outputs, answers, items, picks } = self;
        (ReaderBuffers { levels, nests, rows, dictionary, loaded, outputs, items, picks }, answers)
    }
}

pub struct ListReader<'a> {
    nest: Nest<'a>,
    rows: &'a mut Entries,
    loaded: Loaded<'a>,
    outputs: Outputs<'a>,
    /// If that's all that's needed. Then there are no lists.
    questions: Option<Questions<'a>>,
    items: &'a mut Vec<Item>,
    picks: &'a mut Picks,
    memory: &'a ReadMemory<'a>,
}

impl<'a> ListReader<'a> {
    /// `ty` is the type of the lists, and `values` reads what's in the innermost ones. The outputs are columns of the query, by number. `largest` are the largest levels of both
    /// kinds that the column can have.
    pub fn new(ty: Type, nesting: &Nesting, largest: [u8; 2], values: Values<'a>, buffers: ReaderBuffers<'a>, questions: Option<Questions<'a>>, needs: Needs, kernels: &'a TextKernels<'a>, outputs: &[usize], memory: &'a ReadMemory<'a>) -> Self {
        let ReaderBuffers { levels, nests, rows, dictionary, loaded, outputs: output_buffers, items, picks } = buffers;
        nests.resize_with(nesting.lists.len(), NestBuffers::default);
        let widths = largest.map(|largest| (u8::BITS - largest.leading_zeros()) as usize);
        let depth = nesting.lists.len() as u8;
        let only_levels = needs == Needs::Count;
        let mut source = Source::File(FileValues { values, level: nesting.value, buffers: levels, widths, levels: [&[]; 2].map(|levels| Levels::new(levels, 1)), left: 0, only_levels, depth: Some(depth).filter(|_| largest[0] > depth) });
        let types = std::iter::successors(values_of(ty), |ty| values_of(*ty));
        let nests: Vec<_> = types.zip(&nesting.lists).zip(nests).enumerate().collect();
        // From the innermost one.
        for (depth, ((of, levels), buffers)) in nests.into_iter().rev() {
            // If it only matters how many lists there are in another one, nobody looks at them either.
            let needs = if only_levels { Needs::Count } else { Needs::All };
            source = Source::Lists(Box::new(Nest::new(of, depth as u8 + 1, *levels, needs, source, buffers, memory)));
        }
        let Source::Lists(nest) = source else { unreachable!("there's at least one list") };
        let loaded = Loaded { has_codes: false, ..Loaded::new(dictionary, loaded) };
        let outputs = Outputs::new(outputs_of(kernels, outputs), output_buffers, memory);
        ListReader { nest: Nest { needs, ..*nest }, rows, loaded, outputs, questions, items, picks, memory }
    }

    /// Reads the next rows, or just some of them, if nothing needs others later.
    pub fn load(&mut self, rows: usize, some: Option<&[u32]>, are_last: bool) -> Result<()> {
        let only = some.filter(|_| self.outputs.need_only_some(are_last));
        if let Some(questions) = &mut self.questions {
            self.loaded.rows = rows;
            return questions.answer(&mut self.nest, rows, only, self.memory);
        }
        self.outputs.start_batch();
        self.take(rows, only)?;
        let Entries { texts, levels: [_, definition] } = &mut *self.rows;
        std::mem::swap(self.loaded.texts, texts);
        // Functions of text can read some more.
        self.loaded.texts.resize(BATCH + 1 + TEXT_SLACK / size_of::<Bytes>(), Bytes::default());
        (self.loaded.rows, self.loaded.has_all) = (definition.len(), only.is_none());
        self.loaded.present = reached(definition, self.nest.levels.present, self.loaded.valid);
        Ok(())
    }

    pub fn output(&mut self, number: usize, rows: Option<&[u32]>) -> Result<ColumnBatch> {
        match &mut self.questions {
            Some(questions) => questions.output(number, self.loaded.rows, rows),
            None => self.outputs.output(&mut self.loaded, number, rows),
        }
    }

    /// Whether the values at some places can be read with [`Self::values_at`].
    pub fn has_values_at_places(&self) -> bool {
        self.needs_only_lists() && matches!(self.nest.source, Source::File(_))
    }

    /// See [`Columns::items`](crate::batch::Columns::items).
    pub fn values_at(&mut self, places: &[Vec<i64>], rows: usize, only: Option<&[u32]>) -> Result<Vec<ColumnBatch>> {
        Look::at_places(self.nest.of, places, self.items, self.picks, only, self.memory).through(&mut self.nest, rows)?;
        Ok(self.items[..places.len()].iter().map(Item::column).collect())
    }

    /// Whether the lists themselves are all that's needed.
    pub fn needs_only_lists(&self) -> bool {
        self.outputs.are_only_values()
    }

    /// The next rows are read with [`Self::next_values`], up to the end of them.
    pub fn start_values(&mut self, rows: usize) {
        self.nest.buffers.unnested = Unnested { rows, ..Unnested::default() };
    }

    /// See [`Columns::list_values`](crate::batch::Columns::list_values).
    pub fn next_values(&mut self, rows: Option<&mut [u32]>) -> Result<ListValues> {
        self.nest.next_values(rows)
    }

    /// Moves on without looking at these rows.
    pub fn skip(&mut self, mut rows: usize) -> Result<()> {
        while rows > 0 {
            let now = rows.min(BATCH);
            self.take(now, Some(&[]))?;
            rows -= now;
        }
        Ok(())
    }

    fn take(&mut self, rows: usize, wanted: Option<&[u32]>) -> Result<()> {
        let taken = self.nest.take(rows, wanted, self.rows)?;
        require(taken == rows, "a column has fewer rows than its row group");
        Ok(())
    }
}

/// What the values of the innermost lists are read with. It never sees any nulls.
pub enum Values<'a> {
    Numbers(Box<ColumnReader<'a>>),
    /// With what's needed of them. The last output has the texts themselves, and the others are functions of these.
    Text(Box<TextReader<'a>>, Outputs<'a>),
    /// Structs, of which it only matters that they are there.
    Present(Box<PresentValues<'a>>),
}

impl<'a> Values<'a> {
    fn next_page(&mut self, levels: &mut [Buffer<u8>; 2], only_levels: bool) -> Option<NestedPage<'a>> {
        match self {
            Values::Numbers(reader) => reader.next_nested(levels, only_levels),
            Values::Text(reader, _) => reader.next_nested(levels, only_levels),
            Values::Present(reader) => reader.next_page(levels),
        }
    }

    fn skip(&mut self, count: usize) {
        match self {
            Values::Numbers(reader) => reader.skip(count),
            Values::Text(reader, _) => reader.skip(count),
            Values::Present(_) => {}
        }
    }

    /// Decodes those of a chunk.
    fn load(&mut self, chunk: &mut Chunk) {
        if std::mem::replace(&mut chunk.is_loaded, true) {
            return;
        }
        match self {
            Values::Numbers(reader) => chunk.numbers = reader.read(chunk.present).values,
            Values::Text(reader, outputs) => {
                outputs.start_batch();
                reader.load(chunk.present, None);
            }
            Values::Present(_) => {}
        }
    }

    /// These, once they are loaded.
    fn read(&mut self, chunk: &Chunk) -> Result<*const u8> {
        Ok(match self {
            Values::Numbers(_) => chunk.numbers,
            Values::Text(reader, outputs) => outputs.texts(reader.loaded())?,
            Values::Present(reader) => reader.read(),
        })
    }

    /// Whether long texts of the last chunk stay where they are until the end of the row group.
    fn keeps_texts(&self) -> bool {
        matches!(self, Values::Text(reader, _) if reader.has_codes())
    }
}

/// Values or lists that come right after each other, with their repetition and definition levels. Whatever is null or in an empty list has levels as well.
#[derive(Default)]
struct Entries {
    /// If they are lists, the ones that aren't null.
    texts: Vec<Bytes>,
    levels: [Vec<u8>; 2],
}

impl Entries {
    fn clear(&mut self) {
        self.texts.clear();
        self.levels.iter_mut().for_each(Vec::clear);
    }
}

/// Leaves out what comes after the first value of a list that's deeper than this many others. Returns how many entries are left.
fn without_deeper([repetition, definition]: &mut [Vec<u8>; 2], depth: u8) -> usize {
    let mut count = 0;
    for entry in 0..repetition.len() {
        (repetition[count], definition[count]) = (repetition[entry], definition[entry]);
        count += (repetition[entry] <= depth) as usize;
    }
    repetition.truncate(count);
    definition.truncate(count);
    count
}

/// Finds out which levels are at least this large, as a bit for each of them. Returns how many that is.
fn reached(levels: &mut Vec<u8>, least: u8, bits: &mut Vec<u8>) -> usize {
    let count = levels.len();
    if least == 0 || count == 0 {
        return count;
    }
    pad(levels, 0);
    // Others look at 8 bytes at once.
    bits.resize(levels.len() / 8 + 8, 0);
    unsafe { levels_reached()(levels.as_ptr(), count, least as usize, bits.as_mut_ptr().cast()) }
}

/// Kernels always look at 64 levels at once.
fn pad(levels: &mut Vec<u8>, with: u8) {
    levels.resize(levels.len().next_multiple_of(LEVELS_AT_ONCE), with);
}

/// Where the values of a list come from.
pub enum Source<'a> {
    File(FileValues<'a>),
    Lists(Box<Nest<'a>>),
}

/// The values of the innermost lists.
pub struct FileValues<'a> {
    values: Values<'a>,
    /// The definition level of a value that isn't null.
    level: u8,
    /// How many bits both kinds of levels have, those of the current page, and how many it still has. The buffers are for them as well.
    widths: [usize; 2],
    levels: [Levels<'a>; 2],
    left: usize,
    buffers: &'a mut [Buffer<u8>; 2],
    /// Whether nobody needs any values.
    only_levels: bool,
    /// How many lists the values are in, if there are others in them that don't matter here.
    depth: Option<u8>,
}

/// Up to 2,048 entries that a [`Source`] has at the moment.
pub struct Chunk {
    pub count: usize,
    entries: Entries,
    /// How many of them aren't null, and a bit for each of them that says so, unless that's all.
    pub present: usize,
    pub valid: Vec<u8>,
    /// Whether the ones that aren't null were decoded, and these, once something needs them. And all of them at their places, with 0 or an empty text for null.
    is_loaded: bool,
    numbers: *const u8,
    read: Option<*const u8>,
    values: Option<*const u8>,
    /// How many of them are values of a list, also if they are null, once that's needed. The bits are only for finding that out.
    filled: Option<usize>,
    filled_bits: Vec<u8>,
    expanded: Vec<u8>,
}

// The pointers are only used by the thread that has it.
unsafe impl Send for Chunk {}

impl Default for Chunk {
    fn default() -> Self {
        Chunk {
            count: 0,
            entries: Entries::default(),
            present: 0,
            valid: vec![],
            is_loaded: false,
            numbers: null(),
            read: None,
            values: None,
            filled: None,
            filled_bits: vec![],
            expanded: vec![],
        }
    }
}

impl Chunk {
    pub fn level(&self, kind: usize, entry: usize) -> u8 {
        self.entries.levels[kind][entry]
    }

    /// How many entries are values of a list, given the level that these have at least.
    fn filled(&mut self, level: u8) -> usize {
        *self.filled.get_or_insert_with(|| {
            if self.present == self.count {
                return self.count;
            }
            self.filled_bits.resize(self.entries.levels[1].len() / 8, 0);
            unsafe { levels_reached()(self.entries.levels[1].as_ptr(), self.count, level.into(), self.filled_bits.as_mut_ptr().cast()) }
        })
    }

    /// How many of the entries before this one aren't null.
    fn present_before(&self, entry: usize) -> usize {
        if self.present == self.count {
            return entry;
        }
        let last = (self.valid[entry / 8] & ((1 << (entry % 8)) - 1)).count_ones() as usize;
        self.valid[..entry / 8].iter().map(|byte| byte.count_ones() as usize).sum::<usize>() + last
    }

    pub fn has_null(&self, entries: Range<usize>) -> bool {
        self.present < self.count && has_any(entries, |entry| !bits_at(&self.valid, entry))
    }

    /// Which entries aren't null, or null if that's all.
    pub fn valid(&self) -> *const u8 {
        if self.present < self.count { self.valid.as_ptr() } else { null() }
    }
}

/// Whether any bit is set for these entries, given at least 56 of them from any one on.
fn has_any(entries: Range<usize>, bits: impl Fn(usize) -> u64) -> bool {
    entries.clone().step_by(56).any(|entry| bits(entry) & ((1 << (entries.end - entry).min(56)) - 1) != 0)
}

impl Source<'_> {
    /// Moves on to the next entries, and reads their levels. Returns false if there aren't any.
    fn next(&mut self, chunk: &mut Chunk) -> Result<bool> {
        let level = match self {
            Source::File(file) => {
                if !chunk.is_loaded && chunk.present > 0 && file.left > 0 && !file.only_levels {
                    file.values.skip(chunk.present);
                }
                (chunk.count, chunk.present) = (0, 0);
                while chunk.count == 0 {
                    while file.left == 0 {
                        let Some(NestedPage { values, levels }) = file.values.next_page(file.buffers, file.only_levels) else { return Ok(false) };
                        file.levels = from_fn(|kind| Levels::new(levels[kind], file.widths[kind]));
                        file.left = values;
                    }
                    chunk.count = file.left.min(BATCH);
                    file.left -= chunk.count;
                    file.levels.iter_mut().zip(&mut chunk.entries.levels).for_each(|(levels, to)| levels.read(chunk.count, to));
                    if let Some(depth) = file.depth {
                        chunk.count = without_deeper(&mut chunk.entries.levels, depth);
                    }
                }
                file.level
            }
            Source::Lists(nest) => {
                chunk.count = nest.take(BATCH, None, &mut chunk.entries)?;
                nest.levels.present
            }
        };
        chunk.present = reached(&mut chunk.entries.levels[1], level, &mut chunk.valid);
        (chunk.is_loaded, chunk.read, chunk.values, chunk.filled) = (false, None, None, None);
        Ok(chunk.count > 0)
    }

    /// See [`Chunk::read`].
    fn read(&mut self, chunk: &mut Chunk) -> Result<*const u8> {
        if let Some(values) = chunk.read {
            return Ok(values);
        }
        let values = match self {
            Source::File(file) if chunk.present > 0 => {
                file.values.load(chunk);
                file.values.read(chunk)?
            }
            Source::File(_) => null(),
            Source::Lists(_) => chunk.entries.texts.as_ptr().cast(),
        };
        Ok(*chunk.read.insert(values))
    }

    /// The results of a function of the values that aren't null, if these are texts, by the number of the output.
    pub fn output(&mut self, chunk: &mut Chunk, number: usize) -> Result<*const u8> {
        let Source::File(FileValues { values: values @ Values::Text(..), .. }) = self else { unreachable!("only these have some") };
        if chunk.present == 0 {
            return Ok(null());
        }
        values.load(chunk);
        let Values::Text(reader, outputs) = values else { unreachable!("it was one just now") };
        Ok(outputs.output(reader.loaded(), number, None)?.values)
    }

    /// Whether long texts of the last chunk stay where they are until the end of the row group.
    pub fn keeps_texts(&self) -> bool {
        matches!(self, Source::File(file) if file.values.keeps_texts())
    }

    /// Only some of the values that aren't null, by their places. Also returns whether long texts stay where they are until the end of the row group. If the chunk isn't done, other
    /// values of it can still be needed.
    pub fn pick(&mut self, chunk: &mut Chunk, places: &[u32], ty: ColumnType, picked: &mut Vec<u8>, is_done: bool) -> Result<(*const u8, bool)> {
        let Source::File(FileValues { values, .. }) = self else { unreachable!("there's only one list around them") };
        if chunk.is_loaded || !is_done {
            let all = self.read(chunk)?;
            picked.resize((BATCH + ROWS_PER_STEP) * ty.width(), 0);
            unsafe { gather(ty, all, places, picked) };
            let Source::File(FileValues { values, .. }) = self else { unreachable!("it's still the same") };
            return Ok((picked.as_ptr(), values.keeps_texts()));
        }
        chunk.is_loaded = true;
        let found = match values {
            Values::Numbers(reader) => match reader.read_some(chunk.present, places) {
                Some(some) => some.values,
                None => {
                    let all = reader.read(chunk.present).values;
                    picked.resize((BATCH + ROWS_PER_STEP) * ty.width(), 0);
                    unsafe { gather(ty, all, places, picked) };
                    picked.as_ptr()
                }
            },
            Values::Text(reader, outputs) => {
                outputs.start_batch();
                reader.load(chunk.present, Some(places));
                outputs.texts(reader.loaded())?
            }
            Values::Present(reader) => reader.read(),
        };
        Ok((found, values.keeps_texts()))
    }

    /// See [`Chunk::values`].
    pub fn values(&mut self, of: Type, chunk: &mut Chunk) -> Result<*const u8> {
        if let Some(values) = chunk.values {
            return Ok(values);
        }
        let mut values = self.read(chunk)?;
        if chunk.present < chunk.count {
            let ty = of.stored();
            chunk.expanded.resize((BATCH + ROWS_PER_STEP) * ty.width() + RANGES_SLACK, 0);
            if chunk.present > 0 {
                unsafe { decode(Decoder::Expand { ty })(values, chunk.count.div_ceil(ROWS_PER_STEP), chunk.valid.as_mut_ptr(), chunk.expanded.as_mut_ptr()) };
            } else {
                chunk.expanded.fill(0);
            }
            values = chunk.expanded.as_ptr();
        }
        Ok(*chunk.values.insert(values))
    }
}

/// The lists at one depth, which are made from their values.
pub struct Nest<'a> {
    of: Type,
    /// 1 for the outermost. One of these lists starts with every entry whose repetition level is smaller.
    depth: u8,
    pub levels: ListLevels,
    /// What functions need of these lists.
    needs: Needs,
    pub source: Source<'a>,
    pub buffers: &'a mut NestBuffers,
    memory: &'a ReadMemory<'a>,
}

#[derive(Default)]
pub struct NestBuffers {
    pub chunk: Chunk,
    /// The entries of the chunk where a list starts, and which one of these comes next.
    pub starts: Vec<u32>,
    pub next: usize,
    /// If only some lists are needed, where they start and end.
    from: Vec<u32>,
    to: Vec<u32>,
    pub pieces: Pieces,
    unnested: Unnested,
    picked: Picked,
    positions: Vec<u32>,
    unneeded_rows: Vec<u32>,
    /// The lists themselves, and how many bytes they have together.
    strings: BatchMemory,
    len: usize,
    /// The ones that were used so far.
    kernels: Vec<(RangesKind, RangesFn)>,
}

/// Some rows whose values are read without making any lists.
#[derive(Default)]
struct Unnested {
    rows: usize,
    /// How many of them have started, and the next entry of the chunk. Before the first call, that's where the next list starts.
    started: usize,
    entry: Option<usize>,
}

/// Lists can't have more than this many values, or bytes.
pub const MOST_VALUES: usize = i32::MAX as usize;
const MOST_BYTES: usize = u32::MAX as usize;

const NO_VALUES: ColumnBatch = ColumnBatch { values: null(), valid: null() };

impl<'a> Nest<'a> {
    fn new(of: Type, depth: u8, levels: ListLevels, needs: Needs, source: Source<'a>, buffers: &'a mut NestBuffers, memory: &'a ReadMemory<'a>) -> Self {
        // Nothing of an earlier morsel can be used anymore.
        (buffers.chunk.count, buffers.chunk.present, buffers.next) = (0, 0, 0);
        buffers.starts.clear();
        Nest { of, depth, levels, needs, source, buffers, memory }
    }

    /// Makes the next lists, or only some of these, by number. They are valid until the next call. Returns how many there were, which can only be fewer at the end of
    /// the column. They can have fewer values than in the file, as long as everything is the same that's needed.
    fn take(&mut self, count: usize, wanted: Option<&[u32]>, out: &mut Entries) -> Result<usize> {
        out.clear();
        self.buffers.strings.start_batch();
        self.buffers.len = 0;
        let mut wanted = wanted.map(|wanted| wanted.iter().map(|number| *number as usize).peekable());
        let mut taken = 0;
        while taken < count {
            if self.buffers.next == self.buffers.starts.len() {
                if !self.next_chunk()? {
                    break;
                }
                require(self.buffers.starts.first() == Some(&0), "a column doesn't start with a new row");
            }
            let NestBuffers { starts, next, from, to, .. } = &mut *self.buffers;
            // The last list of a chunk can go on in the next one.
            let complete = (starts.len() - *next - 1).min(count - taken);
            let end = taken + complete.max(1);
            if complete > 0 {
                let starts = &starts[*next..=*next + complete];
                *next += complete;
                (from.clear(), to.clear());
                match &mut wanted {
                    None => {
                        from.extend(&starts[..complete]);
                        to.extend(&starts[1..]);
                    }
                    Some(wanted) => while let Some(number) = wanted.next_if(|number| *number < end) {
                        from.push(starts[number - taken]);
                        to.push(starts[number - taken + 1]);
                    },
                }
                self.make(out)?;
            } else {
                let is_wanted = wanted.as_mut().is_none_or(|wanted| wanted.next_if(|number| *number < end).is_some());
                self.take_pieces(is_wanted, out)?;
            }
            taken = end;
        }
        Ok(taken)
    }

    /// See [`ListReader::next_values`].
    fn next_values(&mut self, mut rows: Option<&mut [u32]>) -> Result<ListValues> {
        loop {
            let NestBuffers { chunk, starts, next, unnested: Unnested { rows: all, started, entry }, positions, unneeded_rows, picked, .. } = &mut *self.buffers;
            let from = entry.unwrap_or_else(|| starts.get(*next).map_or(chunk.count, |start| *start as usize));
            if from == chunk.count {
                // The last list can go on in the next chunk.
                if !self.next_chunk()? {
                    let Unnested { rows, started, .. } = self.buffers.unnested;
                    require(started == rows, "a column has fewer rows than its row group");
                    return Ok(ListValues { values: NO_VALUES, count: 0 });
                }
                let NestBuffers { starts, unnested, .. } = &mut *self.buffers;
                require(unnested.started > 0 || starts.first() == Some(&0), "a column doesn't start with a new row");
                unnested.entry = Some(0);
                continue;
            }
            let left = *all - *started;
            let new = &starts[*next..];
            let to = new.get(left).map_or(chunk.count, |start| *start as usize);
            if from == to {
                return Ok(ListValues { values: NO_VALUES, count: 0 });
            }
            let before = started.wrapping_sub(1);
            let new = new.len().min(left);
            (*started, *next, *entry) = (*started + new, *next + new, Some(to));
            // Null and empty lists have entries as well.
            let filled = self.levels.filled;
            let has_filled = chunk.filled(filled);
            let mut count = to - from;
            if has_filled < chunk.count || rows.is_some() {
                let [repetition, definition] = chunk.entries.levels.each_ref().map(|levels| levels[from..to].as_ptr());
                positions.resize(BATCH + 1, 0);
                unneeded_rows.resize(BATCH + 1, 0);
                let rows = rows.as_deref_mut().unwrap_or(unneeded_rows.as_mut_slice());
                assert!(rows.len() > count);
                count = unsafe { level_rows()(repetition, definition, count, filled.into(), before, rows.as_mut_ptr(), positions.as_mut_ptr()) };
            }
            if count == 0 {
                continue;
            }
            let ty = self.of.stored();
            if chunk.present == has_filled {
                // None of the values is null, so they are right next to each other.
                let values = self.source.read(chunk)?.wrapping_add(chunk.present_before(from) * ty.width());
                return Ok(ListValues { values: ColumnBatch { values, valid: null() }, count });
            }
            let mut values = ColumnBatch { values: self.source.values(self.of, chunk)?, valid: chunk.valid() };
            if count == to - from && from.is_multiple_of(8) {
                values = ColumnBatch { values: values.values.wrapping_add(from * ty.width()), valid: values.valid.wrapping_add(from / 8) };
            } else {
                if count == to - from {
                    positions.clear();
                    positions.extend(0..count as u32);
                }
                positions[..count].iter_mut().for_each(|position| *position += from as u32);
                values = picked.pick(values, ty, &positions[..count]);
            }
            return Ok(ListValues { values, count });
        }
    }

    pub fn next_chunk(&mut self) -> Result<bool> {
        let NestBuffers { chunk, starts, next, .. } = &mut *self.buffers;
        starts.clear();
        *next = 0;
        if !self.source.next(chunk)? {
            return Ok(false);
        }
        let repetition = &mut chunk.entries.levels[0];
        pad(repetition, u8::MAX);
        starts.resize(chunk.count + POSITIONS_SLACK, 0);
        let count = unsafe { level_starts()(repetition.as_ptr(), chunk.count, self.depth as usize, starts.as_mut_ptr()) };
        starts.truncate(count);
        Ok(true)
    }

    /// Makes the lists between `from` and `to`, which are all in the chunk.
    fn make(&mut self, out: &mut Entries) -> Result<()> {
        let NestBuffers { chunk, from, to, strings, len, kernels, .. } = &mut *self.buffers;
        if from.is_empty() {
            return Ok(());
        }
        let lists = from.iter_mut().zip(&mut *to);
        match &self.needs {
            Needs::Count => {
                let source = Ranges { values: null(), valid: null(), levels: &chunk.entries.levels, from, to };
                unsafe { source.write(kernels, RangesKind::Counts, self.depth, self.levels, null_mut(), out) };
                return Ok(());
            }
            // The first value of a list says whether it's null, and so do all others.
            Needs::First(most) => lists.for_each(|(from, to)| *to = (*to).min(from.saturating_add(*most as u32))),
            Needs::Last(most) => lists.for_each(|(from, to)| *from = (*from).max(to.saturating_sub(*most as u32))),
            Needs::All => {}
        }
        let values = self.source.values(self.of, chunk)?;
        let (mut count, mut bytes) = (0, 0);
        for (from, to) in from.iter().zip(&*to).map(|(from, to)| (*from as usize, *to as usize)) {
            count += to - from;
            if self.of.is_text() {
                let len = total_len(unsafe { from_raw_parts(values.cast::<Bytes>().add(from), to - from) });
                // What else they have is far less than the other half.
                if len > MOST_BYTES / 2 {
                    return Err(Error::ListTooLong);
                }
                bytes += len;
            }
        }
        let source = Ranges { values, valid: chunk.valid(), levels: &chunk.entries.levels, from, to };
        let memory = take(strings, len, ranges_size(self.of, from.len(), count, bytes), self.memory)?;
        unsafe { source.write(kernels, kind_of(self.of, source.valid), self.depth, self.levels, memory, out) };
        Ok(())
    }

    /// The next list, which is the last one of the chunk. The rest of it can be in others.
    fn take_pieces(&mut self, is_wanted: bool, out: &mut Entries) -> Result<()> {
        let start = self.buffers.starts[self.buffers.next] as usize;
        let levels = [0, 1].map(|kind| vec![self.buffers.chunk.level(kind, start)]);
        let has_values = levels[1][0] >= self.levels.filled;
        self.buffers.pieces.clear();
        let (mut entries, mut goes_on) = (start..self.buffers.chunk.count, true);
        loop {
            if is_wanted && has_values && !entries.is_empty() {
                let NestBuffers { chunk, pieces, .. } = &mut *self.buffers;
                match &self.needs {
                    Needs::Count => {
                        pieces.count += entries.len();
                        require(pieces.count <= MOST_VALUES, "a list has too many values");
                        entries = 0..0;
                    }
                    Needs::First(most) => entries.end = entries.end.min(entries.start + (most - pieces.count)),
                    Needs::All | Needs::Last(_) => {}
                }
                if !entries.is_empty() {
                    let values = self.source.values(self.of, chunk)?;
                    unsafe { pieces.add(self.of, values, chunk.valid(), entries, self.memory)? };
                }
            }
            if !goes_on || !self.next_chunk()? {
                break;
            }
            let next = self.buffers.starts.first().map(|start| *start as usize);
            (entries, goes_on) = (0..next.unwrap_or(self.buffers.chunk.count), next.is_none());
        }
        if !is_wanted {
            return Ok(());
        }
        let NestBuffers { pieces, strings, len, kernels, .. } = &mut *self.buffers;
        pieces.finish();
        // Without any values, it's one that's null or empty.
        let source = Ranges { values: pieces.values(self.of), valid: pieces.valid(), levels: &levels, from: &[0], to: &[pieces.count as u32] };
        let (kind, memory) = if self.needs == Needs::Count {
            (RangesKind::Counts, null_mut())
        } else {
            (kind_of(self.of, source.valid), take(strings, len, ranges_size(self.of, 1, pieces.count, pieces.bytes), self.memory)?)
        };
        unsafe { source.write(kernels, kind, self.depth, self.levels, memory, out) };
        Ok(())
    }
}

/// How to make lists. All types of numbers with the same size are copied in the same way, except for floats.
fn kind_of(of: Type, valid: *const u8) -> RangesKind {
    RangesKind::Lists { of: number_like(of), can_have_nulls: !valid.is_null() }
}

fn total_len(texts: &[Bytes]) -> usize {
    texts.iter().map(Bytes::len).sum()
}

/// Memory for some more lists of a batch.
fn take(strings: &mut BatchMemory, len: &mut usize, more: usize, memory: &ReadMemory) -> Result<*mut u8> {
    *len += more;
    if *len > MOST_IN_BATCH {
        return Err(Error::ListTooLong);
    }
    Ok(strings.take(more, memory))
}

/// Lists that are next to each other in a column.
#[derive(Clone, Copy)]
struct Ranges<'b> {
    values: *const u8,
    /// Which ones aren't null, or null if that's all.
    valid: *const u8,
    levels: &'b [Vec<u8>; 2],
    from: &'b [u32],
    to: &'b [u32],
}

impl Ranges<'_> {
    /// Adds them to others.
    ///
    /// # Safety
    /// There have to be as many values as they say, and as much memory as [`ranges_size`] says.
    unsafe fn write(self, kernels: &mut Vec<(RangesKind, RangesFn)>, kind: RangesKind, depth: u8, ListLevels { present, filled }: ListLevels, strings: *mut u8, out: &mut Entries) {
        let Ranges { values, valid, levels, from, to } = self;
        let Entries { texts, levels: [repetition, definition] } = out;
        // One after the last is written as well if that's null.
        texts.reserve(from.len() + 1);
        definition.reserve(from.len());
        let mut state = RangesState {
            values,
            valid,
            levels: levels[1].as_ptr(),
            from: from.as_ptr(),
            to: to.as_ptr(),
            count: from.len(),
            present: present.into(),
            filled: filled.into(),
            lists: texts.spare_capacity_mut().as_mut_ptr().cast(),
            list_levels: definition.spare_capacity_mut().as_mut_ptr().cast(),
            strings,
        };
        unsafe {
            // Looking for it among all of the process takes longer than running it.
            let kernel = kernels.iter().find(|(known, _)| *known == kind).map(|(_, kernel)| *kernel).unwrap_or_else(|| {
                kernels.push((kind, make_lists(kind)));
                make_lists(kind)
            });
            let written = kernel(&mut state);
            texts.set_len(texts.len() + written);
            definition.set_len(definition.len() + from.len());
        }
        if depth > 1 {
            // For the lists that they are in.
            repetition.extend(from.iter().map(|start| levels[0][*start as usize]));
        }
    }
}

/// The values of a list that's in several chunks, one after the other.
#[derive(Default)]
pub struct Pieces {
    pub count: usize,
    numbers: Buffer<u8>,
    /// Their bytes are copies.
    texts: Buffer<Bytes>,
    strings: BatchMemory,
    bytes: usize,
    /// If any of them is null, a bit for each one that says whether it isn't.
    valid: Buffer<u8>,
}

impl Pieces {
    pub fn clear(&mut self) {
        (self.count, self.bytes) = (0, 0);
        self.numbers.clear();
        self.texts.clear();
        self.valid.clear();
        self.strings.start_batch();
    }

    /// Adds some values, given which entries of a chunk they are.
    ///
    /// # Safety
    /// They have to be there.
    pub unsafe fn add(&mut self, of: Type, values: *const u8, valid: *const u8, entries: Range<usize>, memory: &ReadMemory) -> Result<()> {
        let (first, count) = (self.count, entries.len());
        self.count += count;
        if of.is_text() {
            let texts = unsafe { from_raw_parts(values.cast::<Bytes>().add(entries.start), count) };
            let len = total_len(texts);
            self.bytes += len;
            if self.bytes <= MOST_BYTES {
                let mut to = self.strings.take(len, memory);
                // One more comes after them at the end.
                self.texts.make_room(self.count + 1, memory);
                self.texts.extend(texts.iter().map(|text| {
                    let bytes = unsafe { text.bytes() };
                    let copy = unsafe {
                        to.copy_from_nonoverlapping(bytes.as_ptr(), bytes.len());
                        from_raw_parts(to, bytes.len())
                    };
                    to = to.wrapping_add(bytes.len());
                    Bytes::new(copy)
                }));
            }
        } else {
            let width = entry_width(of);
            self.numbers.make_room(self.count * width + RANGES_SLACK, memory);
            self.numbers.extend_from_slice(unsafe { from_raw_parts(values.add(entries.start * width), count * width) });
        }
        if self.count > MOST_VALUES || self.count * entry_width(of) + self.count / 8 + self.bytes > MOST_BYTES - 8 {
            return Err(Error::ListTooLong);
        }
        if !valid.is_null() || !self.valid.is_empty() {
            self.valid.make_room(self.count.div_ceil(8) + 8, memory);
        }
        if !valid.is_null() && self.valid.is_empty() {
            // None was null so far.
            self.valid.resize(first.div_ceil(8), u8::MAX);
        }
        if !valid.is_null() || !self.valid.is_empty() {
            self.valid.resize(self.count.div_ceil(8), 0);
            for (number, entry) in (first..).zip(entries) {
                let is_valid = valid.is_null() || unsafe { *valid.add(entry / 8) } >> (entry % 8) & 1 == 1;
                let (byte, bit) = (&mut self.valid[number / 8], 1 << (number % 8));
                *byte = if is_valid { *byte | bit } else { *byte & !bit };
            }
        }
        Ok(())
    }

    /// Kernels can read some more.
    fn finish(&mut self) {
        let len = self.numbers.len();
        self.numbers.resize(len + RANGES_SLACK, 0);
        self.texts.push(Bytes::default());
        if !self.valid.is_empty() {
            let len = self.valid.len();
            self.valid.resize(len + 8, 0);
        }
    }

    /// Whether one of them isn't null.
    pub fn is_valid(&self, number: usize) -> bool {
        self.valid.is_empty() || self.valid[number / 8] >> (number % 8) & 1 == 1
    }

    pub fn values(&self, of: Type) -> *const u8 {
        if of.is_text() { self.texts.as_ptr().cast() } else { self.numbers.as_ptr() }
    }

    fn valid(&self) -> *const u8 {
        if self.valid.is_empty() { null() } else { self.valid.as_ptr() }
    }
}

/// The levels of a page, which are a mix of runs and packed groups.
pub struct Levels<'a> {
    reader: Reader<'a>,
    width: usize,
    run: Run,
    /// Some that were unpacked, but not asked for yet, and how many that is.
    extra: [u8; 8],
    extra_len: usize,
}

enum Run {
    Repeated { level: u8, count: usize },
    Packed { groups: usize },
}

impl<'a> Levels<'a> {
    /// There have to be [`PACKED_SLACK`] more bytes after the data.
    pub fn new(data: &'a [u8], width: usize) -> Self {
        Levels { reader: Reader::new(data), width, run: Run::Packed { groups: 0 }, extra: [0; 8], extra_len: 0 }
    }

    /// The next levels, in place of what's in `out`.
    pub fn read(&mut self, count: usize, out: &mut Vec<u8>) {
        out.clear();
        out.resize(count + 8, 0);
        let mut done = self.extra_len.min(count);
        out[..8].copy_from_slice(&self.extra);
        self.extra.copy_within(done.., 0);
        self.extra_len -= done;
        while done < count {
            match &mut self.run {
                Run::Repeated { count: 0, .. } | Run::Packed { groups: 0 } => {
                    require(!self.reader.is_empty(), "a page has fewer levels than values");
                    let header = self.reader.varint() as usize;
                    self.run = if header & 1 == 1 { Run::Packed { groups: header >> 1 } } else { Run::Repeated { level: self.reader.byte(), count: header >> 1 } };
                }
                Run::Repeated { level, count: left } => {
                    let now = (count - done).min(*left);
                    out[done..done + now].fill(*level);
                    *left -= now;
                    done += now;
                }
                Run::Packed { groups: left } => {
                    let data = &self.reader.data[self.reader.pos..];
                    let mut now = (count - done).div_ceil(8).min(*left).min(data.len() / self.width);
                    let to = out[done..done + now * 8].as_mut_ptr();
                    if now > 0 {
                        unsafe { unpack_levels(self.width)(data.as_ptr(), now, to) };
                    } else {
                        // Some writers cut the last group short.
                        require(!data.is_empty(), "a page has fewer levels than values");
                        let mut group = [0; 8 + PACKED_SLACK];
                        group[..data.len()].copy_from_slice(data);
                        now = 1;
                        unsafe { unpack_levels(self.width)(group.as_ptr(), now, out[done..done + 8].as_mut_ptr()) };
                    }
                    self.reader.pos += data.len().min(now * self.width);
                    *left -= now;
                    done += now * 8;
                }
            }
        }
        if done > count {
            self.extra_len = done - count;
            self.extra[..self.extra_len].copy_from_slice(&out[count..done]);
        }
        out.truncate(count);
    }
}
