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
//! Functions of lists often need less than the whole list, such as `a[1]`, `cardinality(a)` or `5 = ANY(a)`. Then they get shorter ones, for which they return the same,
//! see [`Needs`]. And `unnest` takes the values as they are, without any lists around them.

use super::{
    column::{ColumnReader, NestedPage},
    metadata::{ListLevels, Nesting},
    present::PresentValues,
    runs::bits_at,
    strings::{BatchMemory, MOST_IN_BATCH},
    text::{Loaded, LoadedBuffers, TextReader, outputs_of},
    thrift::Reader,
};
use crate::{
    Error, Result,
    batch::{ListValues, Picked, TextKernels},
    broken::require,
    kernels::{decode, level_rows, level_starts, levels_reached, make_lists, number_like, same_numbers, unpack_levels},
    limit::{Buffer, ReadMemory},
    sink::BATCH,
};
use compiler::{
    ColumnBatch, ConstantText, Decoder, ROWS_PER_STEP, TEXT_SLACK, Text, Type,
    levels::{LEVELS_AT_ONCE, PACKED_SLACK, POSITIONS_SLACK},
    lists::{ConstantItem, Needs, RANGES_SLACK, RangesFn, RangesKind, RangesState, entry_width, ranges_size, values_of},
};
use std::{array::from_fn, ops::Range, ptr::{null, null_mut}, slice::from_raw_parts};

/// Buffers that are used again for the next morsel.
#[derive(Default)]
pub struct ListBuffers {
    levels: [Buffer<u8>; 2],
    nests: Vec<NestBuffers>,
    rows: Entries,
    /// Lists have no dictionary, but whoever uses these looks for one.
    dictionary: Buffer<Text>,
    loaded: LoadedBuffers,
}

pub struct ListReader<'a> {
    nest: Nest<'a>,
    rows: &'a mut Entries,
    loaded: Loaded<'a>,
}

impl<'a> ListReader<'a> {
    /// `ty` is the type of the lists, and `values` reads what's in the innermost ones. The outputs are columns of the query, by number. If they only have to know
    /// whether there's a certain text, `values` returns 1 for each of these, and otherwise 0. `largest` are the largest levels of both kinds that the column can have.
    pub fn new(ty: Type, nesting: &Nesting, largest: [u8; 2], values: Values<'a>, buffers: &'a mut ListBuffers, needs: Needs, kernels: &'a TextKernels<'a>, outputs: &[usize], memory: &'a ReadMemory<'a>) -> Self {
        let ListBuffers { levels, nests, rows, dictionary, loaded } = buffers;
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
        let mut nest = *nest;
        nest.needs = match needs {
            // Values that are lists aren't looked at one by one.
            Needs::Found { .. } if nesting.lists.len() > 1 => Needs::All,
            Needs::HasNulls => Needs::All,
            needs => needs,
        };
        if let Needs::Found { wanted, .. } = &nest.needs {
            nest.buffers.answers.fill(nest.of, wanted, nest.levels);
        }
        ListReader { nest, rows, loaded: Loaded::new(dictionary, loaded, outputs_of(kernels, outputs), memory).without_codes() }
    }

    /// See [`TextReader::load`].
    pub fn load(&mut self, rows: usize, some: Option<&[u32]>, are_last: bool) -> Result<()> {
        let only = some.filter(|_| self.loaded.needs_only_some(are_last));
        self.loaded.start_batch();
        self.take(rows, only)?;
        let Entries { texts, levels: [_, definition] } = &mut *self.rows;
        std::mem::swap(self.loaded.texts, texts);
        // Functions of text can read some more.
        self.loaded.texts.resize(BATCH + 1 + TEXT_SLACK / size_of::<Text>(), Text::default());
        (self.loaded.rows, self.loaded.has_all) = (definition.len(), only.is_none());
        self.loaded.present = reached(definition, self.nest.levels.present, self.loaded.valid);
        Ok(())
    }

    pub fn output(&mut self, number: usize, rows: Option<&[u32]>) -> Result<ColumnBatch> {
        self.loaded.output(number, rows)
    }

    /// Whether the lists themselves are all that's needed.
    pub fn needs_only_lists(&self) -> bool {
        self.loaded.needs_only_values()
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
    Text(Box<TextReader<'a>>),
    /// Structs, of which it only matters that they are there.
    Present(Box<PresentValues<'a>>),
}

impl<'a> Values<'a> {
    fn next_page(&mut self, levels: &mut [Buffer<u8>; 2], only_levels: bool) -> Option<NestedPage<'a>> {
        match self {
            Values::Numbers(reader) => reader.next_nested(levels, only_levels),
            Values::Text(reader) => reader.next_nested(levels, only_levels),
            Values::Present(reader) => reader.next_page(levels),
        }
    }

    fn skip(&mut self, count: usize) {
        match self {
            Values::Numbers(reader) => reader.skip(count),
            Values::Text(reader) => reader.skip(count),
            Values::Present(_) => {}
        }
    }

    fn read(&mut self, count: usize) -> Result<*const u8> {
        Ok(match self {
            Values::Numbers(reader) => reader.read(count).values,
            Values::Text(reader) => {
                reader.load(count, None, true);
                reader.output(0, None)?.values
            }
            Values::Present(reader) => reader.read(),
        })
    }
}

/// Values or lists that come right after each other, with their repetition and definition levels. Whatever is null or in an empty list has levels as well.
#[derive(Default)]
struct Entries {
    /// If they are lists, the ones that aren't null.
    texts: Vec<Text>,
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
enum Source<'a> {
    File(FileValues<'a>),
    Lists(Box<Nest<'a>>),
}

/// The values of the innermost lists.
struct FileValues<'a> {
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
#[derive(Default)]
struct Chunk {
    count: usize,
    entries: Entries,
    /// How many of them aren't null, and a bit for each of them that says so, unless that's all.
    present: usize,
    valid: Vec<u8>,
    /// The ones that aren't null, once something needs them, and all of them at their places, with 0 or an empty text for null.
    read: Option<*const u8>,
    values: Option<*const u8>,
    /// How many of them are values of a list, also if they are null, once that's needed. The bits are only for finding that out.
    filled: Option<usize>,
    filled_bits: Vec<u8>,
    expanded: Vec<u8>,
    /// If only one value matters, a bit for each entry that says whether it's that one.
    found: Vec<u8>,
    has_searched: bool,
}

// The pointer is only used by the thread that has it.
unsafe impl Send for Chunk {}

impl Chunk {
    fn level(&self, kind: usize, entry: usize) -> u8 {
        self.entries.levels[kind][entry]
    }

    /// Finds out which entries are this value. If these are texts, that's what the source returns.
    fn find(&mut self, source: &mut Source, of: Type, wanted: &ConstantItem) -> Result<()> {
        if std::mem::replace(&mut self.has_searched, true) {
            return Ok(());
        }
        let (of, wanted) = if let ConstantItem::Number(number) = wanted { (of, *number) } else { (Type::Boolean, 1) };
        let values = source.values(of, self)?;
        // Others look at 8 bytes at once.
        self.found.resize(self.count.div_ceil(8) + 8, 0);
        unsafe { same_numbers(of)(values, self.count, wanted as u64, self.found.as_mut_ptr()) };
        if self.present < self.count {
            // In place of null, there's 0.
            self.found.iter_mut().zip(&self.valid).for_each(|(found, valid)| *found &= valid);
        }
        Ok(())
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

    fn has_found(&self, entries: Range<usize>) -> bool {
        has_any(entries, |entry| bits_at(&self.found, entry))
    }

    fn has_null(&self, entries: Range<usize>) -> bool {
        self.present < self.count && has_any(entries, |entry| !bits_at(&self.valid, entry))
    }

    /// Which entries aren't null, or null if that's all.
    fn valid(&self) -> *const u8 {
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
                if chunk.read.is_none() && chunk.present > 0 && file.left > 0 && !file.only_levels {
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
        (chunk.read, chunk.values, chunk.filled, chunk.has_searched) = (None, None, None, false);
        Ok(chunk.count > 0)
    }

    /// See [`Chunk::read`].
    fn read(&mut self, chunk: &mut Chunk) -> Result<*const u8> {
        if let Some(values) = chunk.read {
            return Ok(values);
        }
        let values = match self {
            Source::File(file) if chunk.present > 0 => file.values.read(chunk.present)?,
            Source::File(_) => null(),
            Source::Lists(_) => chunk.entries.texts.as_ptr().cast(),
        };
        Ok(*chunk.read.insert(values))
    }

    /// See [`Chunk::values`].
    fn values(&mut self, of: Type, chunk: &mut Chunk) -> Result<*const u8> {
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
struct Nest<'a> {
    of: Type,
    /// 1 for the outermost. One of these lists starts with every entry whose repetition level is smaller.
    depth: u8,
    levels: ListLevels,
    /// What functions need of these lists.
    needs: Needs,
    source: Source<'a>,
    buffers: &'a mut NestBuffers,
    memory: &'a ReadMemory<'a>,
}

#[derive(Default)]
struct NestBuffers {
    chunk: Chunk,
    /// The entries of the chunk where a list starts, and which one of these comes next.
    starts: Vec<u32>,
    next: usize,
    /// If only some lists are needed, where they start and end.
    from: Vec<u32>,
    to: Vec<u32>,
    pieces: Pieces,
    answers: Answers,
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
const MOST_VALUES: usize = i32::MAX as usize;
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

    fn next_chunk(&mut self) -> Result<bool> {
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
        let NestBuffers { chunk, from, to, strings, len, answers, kernels, .. } = &mut *self.buffers;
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
            Needs::Found { wanted, or_null } => {
                chunk.find(&mut self.source, self.of, wanted)?;
                for (from, to) in lists {
                    let level = chunk.level(1, *from as usize);
                    let answer = if level >= self.levels.filled {
                        let values = *from as usize..*to as usize;
                        Answer::new(chunk.has_found(values.clone()), *or_null && chunk.has_null(values))
                    } else if level >= self.levels.present {
                        Answer::Nothing
                    } else {
                        Answer::NoList
                    };
                    (*from, *to) = answer.place();
                }
                let size = ranges_size(self.of, from.len(), from.len(), from.len() * answers.longest);
                let memory = take(strings, len, size, self.memory)?;
                unsafe { answers.ranges(self.of, from, to).write(kernels, kind_of(self.of, answers.valid.as_ptr()), self.depth, self.levels, memory, out) };
                return Ok(());
            }
            Needs::All | Needs::HasNulls => {}
        }
        let values = self.source.values(self.of, chunk)?;
        let (mut count, mut bytes) = (0, 0);
        for (from, to) in from.iter().zip(&*to).map(|(from, to)| (*from as usize, *to as usize)) {
            count += to - from;
            if self.of.is_text() {
                let len = total_len(unsafe { from_raw_parts(values.cast::<Text>().add(from), to - from) });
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
        let (mut has_found, mut has_null) = (false, false);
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
                    Needs::Found { wanted, .. } => {
                        chunk.find(&mut self.source, self.of, wanted)?;
                        has_found |= chunk.has_found(entries.clone());
                        has_null |= chunk.has_null(entries.clone());
                        entries = 0..0;
                    }
                    Needs::All | Needs::HasNulls | Needs::Last(_) => {}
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
        let NestBuffers { pieces, strings, len, answers, kernels, .. } = &mut *self.buffers;
        if let Needs::Found { or_null, .. } = &self.needs {
            let answer = if has_values { Answer::new(has_found, *or_null && has_null) } else if levels[1][0] >= self.levels.present { Answer::Nothing } else { Answer::NoList };
            let (from, to) = answer.place();
            let memory = take(strings, len, ranges_size(self.of, 1, 1, answers.longest), self.memory)?;
            unsafe { answers.ranges(self.of, &[from], &[to]).write(kernels, kind_of(self.of, answers.valid.as_ptr()), self.depth, self.levels, memory, out) };
            return Ok(());
        }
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

/// What a list becomes if only one value matters.
#[derive(Clone, Copy)]
enum Answer {
    Found,
    HasNull,
    Nothing,
    NoList,
}

impl Answer {
    fn new(has_found: bool, has_null: bool) -> Self {
        if has_found { Answer::Found } else if has_null { Answer::HasNull } else { Answer::Nothing }
    }

    /// Where it starts and ends in the [`Answers`].
    fn place(self) -> (u32, u32) {
        let start = self as u32;
        (start, start + matches!(self, Answer::Found | Answer::HasNull) as u32)
    }
}

/// A column with the values of all possible answers: the wanted one, null, and two lists without any.
#[derive(Default)]
struct Answers {
    numbers: Vec<u8>,
    texts: Vec<Text>,
    /// The text that `texts` has.
    _text: Option<ConstantText>,
    valid: Vec<u8>,
    levels: [Vec<u8>; 2],
    longest: usize,
}

impl Answers {
    fn fill(&mut self, of: Type, wanted: &ConstantItem, ListLevels { filled, present }: ListLevels) {
        self.levels = [vec![0; 4], vec![filled, filled, present, 0]];
        self.valid = vec![1; 1 + 8];
        self.valid[1..].fill(0);
        (self.numbers, self.texts, self.longest) = (vec![0; 4 * size_of::<i64>() + RANGES_SLACK], vec![Text::default(); 4], 0);
        match wanted {
            ConstantItem::Number(number) => self.numbers[..entry_width(of)].copy_from_slice(&number.to_le_bytes()[..entry_width(of)]),
            ConstantItem::Bytes(text) => {
                (self.texts[0], self.longest) = (text.text(), text.bytes().len());
                self._text = Some(text.clone());
            }
        }
    }

    fn ranges<'b>(&'b self, of: Type, from: &'b [u32], to: &'b [u32]) -> Ranges<'b> {
        let values = if of.is_text() { self.texts.as_ptr().cast() } else { self.numbers.as_ptr() };
        Ranges { values, valid: self.valid.as_ptr(), levels: &self.levels, from, to }
    }
}

/// How to make lists. All types of numbers with the same size are copied in the same way, except for floats.
fn kind_of(of: Type, valid: *const u8) -> RangesKind {
    RangesKind::Lists { of: number_like(of), can_have_nulls: !valid.is_null() }
}

fn total_len(texts: &[Text]) -> usize {
    texts.iter().map(Text::len).sum()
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
struct Pieces {
    count: usize,
    numbers: Buffer<u8>,
    /// Their bytes are copies.
    texts: Buffer<Text>,
    strings: BatchMemory,
    bytes: usize,
    /// If any of them is null, a bit for each one that says whether it isn't.
    valid: Buffer<u8>,
}

impl Pieces {
    fn clear(&mut self) {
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
    unsafe fn add(&mut self, of: Type, values: *const u8, valid: *const u8, entries: Range<usize>, memory: &ReadMemory) -> Result<()> {
        let (first, count) = (self.count, entries.len());
        self.count += count;
        if of.is_text() {
            let texts = unsafe { from_raw_parts(values.cast::<Text>().add(entries.start), count) };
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
                    Text::new(copy)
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
        self.texts.push(Text::default());
        if !self.valid.is_empty() {
            let len = self.valid.len();
            self.valid.resize(len + 8, 0);
        }
    }

    fn values(&self, of: Type) -> *const u8 {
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
