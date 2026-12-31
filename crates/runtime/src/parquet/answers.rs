//! Answers questions about lists without making them, such as how many values they have, where a certain one is, or which one is at a place:
//!
//! ```text
//! m['b']
//! keys        [a, b]   []   NULL   [c]   [b]        places   2, 0, NULL, 0, 1
//! values      [1, 2]   []   NULL   [3]   [4]        values   2, NULL, NULL, NULL, 4
//! ```
//!
//! The levels say where each list starts. So only values that are compared with something are decoded, or the ones at the wanted places. If there are none in a page, it
//! isn't even decompressed.

use super::{
    lists::{MOST_VALUES, Nest, NestBuffers, Pieces},
    metadata::ListLevels,
    runs::bits_at,
    strings::BatchMemory,
};
use crate::{
    Result,
    batch::{Picked, Results, TextKernel, TextKernels},
    broken::require,
    kernels::{decode, same_numbers},
    limit::ReadMemory,
    pick::find_present,
    sink::BATCH,
};
use compiler::{Bytes, ColumnBatch, ColumnType, Comparison, Decoder, ROWS_PER_STEP, TEXT_SLACK, TextFunction, Type, lists::{ConstantItem, ListKind}};
use std::{ops::Range, ptr::null, slice::from_raw_parts_mut};

/// Something about a list. All of these are null without one.
#[derive(Clone, Copy, Debug, PartialEq)]
enum Question {
    Length,
    HasNulls,
    /// Whether one of its values is the wanted one with this number, or the first place where that is.
    Any(usize),
    Place(usize),
    /// The value with this number among those that are read, or whether there's one that isn't null.
    Value(usize),
    HasValue(usize),
}

/// What a query needs of the lists in a column.
pub struct Questions<'a> {
    of: Type,
    /// What values are compared with, each with a column that asks for it.
    pub wanted: Vec<(usize, ConstantItem)>,
    /// Where the values are that something needs, counted from 1, or from the end if that's negative.
    places: Vec<i64>,
    outputs: Vec<Output<'a>>,
    answers: &'a mut AnswerBuffers,
}

struct Output<'a> {
    /// Or a function of another one, with its number.
    question: std::result::Result<Question, (TextKernel<'a>, usize)>,
    ty: ColumnType,
}

/// By the rows of a batch.
#[derive(Default)]
pub struct AnswerBuffers {
    found: Vec<Found>,
    items: Vec<Item>,
    lists: Lists,
    outputs: Vec<OutputBuffers>,
    picks: Picks,
}

#[derive(Default)]
struct Lists {
    /// Which rows have one, whether that's all of them, and how many values it has.
    present: Vec<u8>,
    are_all: bool,
    /// Whether something needs the lengths.
    needs_lens: bool,
    lens: Vec<i64>,
    has_nulls: Vec<bool>,
}

#[derive(Default)]
struct OutputBuffers {
    values: Vec<u64>,
    results: Results,
    picked: Picked,
}

/// For one of the wanted values.
#[derive(Default)]
struct Found {
    /// The first place in each list, or 0.
    places: Vec<i64>,
    /// A bit for each entry of the current chunk that says whether it's this one, once that's known, and what that's made from.
    bits: Vec<u8>,
    is_known: bool,
    expanded: Vec<u8>,
}

/// The values at some places.
#[derive(Default)]
pub struct Item {
    /// 0 or an empty text if there's none.
    values: Vec<u64>,
    valid: Vec<u8>,
}

impl Item {
    fn start(&mut self, ty: ColumnType) {
        self.values.clear();
        self.values.resize(((BATCH + ROWS_PER_STEP) * ty.width() + TEXT_SLACK) / size_of::<u64>(), 0);
        self.valid.clear();
        self.valid.resize(BATCH / 8, 0);
    }

    /// # Safety
    /// It has to be one with this type.
    unsafe fn set(&mut self, ty: ColumnType, row: usize, value: *const u8) {
        self.valid[row / 8] |= 1 << (row % 8);
        let to = self.values.as_mut_ptr().cast::<u8>().wrapping_add(row * ty.width());
        assert!(row < BATCH);
        unsafe {
            match ty {
                ColumnType::Int32 => to.cast::<u32>().write(value.cast::<u32>().read()),
                ColumnType::Int64 => to.cast::<u64>().write(value.cast::<u64>().read()),
                ColumnType::Text => to.cast::<Bytes>().write(value.cast::<Bytes>().read()),
            }
        }
    }

    fn has(&self, row: usize) -> bool {
        self.valid[row / 8] >> (row % 8) & 1 == 1
    }

    pub fn column(&self) -> ColumnBatch {
        ColumnBatch { values: self.values.as_ptr().cast(), valid: self.valid.as_ptr() }
    }
}

/// Which entries of the current chunk are wanted.
#[derive(Default)]
pub struct Picks {
    all: Vec<Pick>,
    entries: Vec<u32>,
    positions: Vec<u32>,
    valid: Vec<u8>,
    picked: Vec<u8>,
    /// Long texts that would be gone with their page.
    texts: BatchMemory,
}

#[derive(Clone, Copy)]
struct Pick {
    entry: u32,
    row: u32,
    item: u32,
}

/// Which place each item has in a row. There's nothing at 0.
#[derive(Clone, Copy)]
pub enum Places<'b> {
    /// The same in all rows.
    Constant(&'b [i64]),
    ByRow(&'b [Vec<i64>]),
}

impl Places<'_> {
    fn count(self) -> usize {
        match self {
            Places::Constant(places) => places.len(),
            Places::ByRow(places) => places.len(),
        }
    }

    fn at(self, item: usize, row: usize) -> i64 {
        match self {
            Places::Constant(places) => places[item],
            Places::ByRow(places) => places[item][row],
        }
    }
}

impl<'a> Questions<'a> {
    /// `None` if some of these columns need the lists themselves.
    pub fn new(of: Type, kernels: &'a TextKernels<'a>, columns: &[usize], answers: &'a mut AnswerBuffers) -> Option<Questions<'a>> {
        fn number_of<T: PartialEq>(all: &mut Vec<T>, one: T, is_same: impl Fn(&T, &T) -> bool) -> usize {
            all.iter().position(|other| is_same(other, &one)).unwrap_or_else(|| {
                all.push(one);
                all.len() - 1
            })
        }
        let (mut wanted, mut places) = (vec![], vec![]);
        let mut question = |column: usize| {
            let own = &kernels.columns[column];
            if let Some(source) = own.of {
                let source = columns.iter().position(|output| *output == source).expect("it's about the same column");
                return Some(Output { question: Err((kernels.get(column)?, source)), ty: own.ty });
            }
            let Some(TextFunction::List(function)) = &own.function else { return None };
            let mut wanted = |item: &ConstantItem| number_of(&mut wanted, (column, item.clone()), |a, b| a.1 == b.1);
            let mut place = |place: i64| number_of(&mut places, place, |a, b| a == b);
            let question = match &function.kind {
                ListKind::Length => Question::Length,
                ListKind::HasNulls => Question::HasNulls,
                ListKind::Any(Comparison::Eq, item) if function.can_find(item) => Question::Any(wanted(item)),
                ListKind::Position(item) if function.can_find(item) => Question::Place(wanted(item)),
                ListKind::Get(at) => Question::Value(place(*at)),
                ListKind::Has(at) => Question::HasValue(place(*at)),
                _ => return None,
            };
            Some(Output { question: Ok(question), ty: own.ty })
        };
        let outputs = columns.iter().map(|column| question(*column)).collect::<Option<Vec<_>>>()?;
        // A kernel counts them faster.
        if outputs.iter().all(|output| matches!(output.question, Ok(Question::Length))) {
            return None;
        }
        answers.found.resize_with(wanted.len(), Found::default);
        answers.items.resize_with(places.len(), Item::default);
        answers.outputs.resize_with(outputs.len(), OutputBuffers::default);
        Some(Questions { of, wanted, places, outputs, answers })
    }

    /// Answers all of them for the next rows, or only for some of these.
    pub fn answer(&mut self, nest: &mut Nest, rows: usize, only: Option<&[u32]>, memory: &ReadMemory) -> Result<()> {
        let AnswerBuffers { found, items, lists, outputs, picks } = &mut *self.answers;
        outputs.iter_mut().for_each(|output| output.results.start_batch());
        let asks = |about: Question| self.outputs.iter().any(|output| output.question.as_ref().is_ok_and(|question| *question == about));
        let has_nulls = asks(Question::HasNulls);
        lists.start(rows, asks(Question::Length), has_nulls);
        found.iter_mut().for_each(|found| found.start(rows));
        let look = Look { of: self.of, wanted: &self.wanted, found, lists: Some(lists), has_nulls, places: Places::Constant(&self.places), items, only, picks, memory };
        look.through(nest, rows)
    }

    /// How many results the query needs.
    pub fn count(&self) -> usize {
        self.outputs.len()
    }

    /// One of them, for all rows or for some of these.
    pub fn output(&mut self, number: usize, all: usize, rows: Option<&[u32]>) -> Result<ColumnBatch> {
        let column = self.all_rows(number, all)?;
        Ok(match rows {
            None => column,
            Some(rows) => self.answers.outputs[number].picked.pick(column, self.outputs[number].ty, rows),
        })
    }

    fn all_rows(&mut self, number: usize, rows: usize) -> Result<ColumnBatch> {
        let question = match &self.outputs[number].question {
            Err((function, of)) => {
                let (function, of, ty) = (*function, *of, self.outputs[number].ty);
                let source = self.all_rows(of, rows)?;
                let results = &mut self.answers.outputs[number].results;
                let values = match results.get(rows) {
                    Some(values) => values,
                    None => {
                        let (values, work) = results.add(rows, ty);
                        unsafe { function.run(source.values.cast(), rows, values, work)? };
                        values
                    }
                };
                return Ok(ColumnBatch { values, ..source });
            }
            Ok(question) => *question,
        };
        let AnswerBuffers { found, items, lists, outputs, .. } = &mut *self.answers;
        if let Question::Value(item) = question {
            return Ok(items[item].column());
        }
        let values = &mut outputs[number].values;
        values.clear();
        values.resize(BATCH + ROWS_PER_STEP, 0);
        // All of these also fit in 32 bits.
        let ty = self.outputs[number].ty;
        let mut fill = |number: &dyn Fn(usize) -> i64| match ty {
            ColumnType::Int32 => {
                let values = unsafe { from_raw_parts_mut(values.as_mut_ptr().cast::<i32>(), rows) };
                values.iter_mut().enumerate().for_each(|(row, value)| *value = number(row) as i32);
            }
            _ => values[..rows].iter_mut().enumerate().for_each(|(row, value)| *value = number(row) as u64),
        };
        match question {
            Question::Length => fill(&|row| lists.lens[row]),
            Question::Place(wanted) => fill(&|row| found[wanted].places[row]),
            Question::Any(wanted) => fill(&|row| (found[wanted].places[row] > 0) as i64),
            Question::HasNulls => fill(&|row| lists.has_nulls[row] as i64),
            Question::HasValue(item) => fill(&|row| items[item].has(row) as i64),
            Question::Value(_) => unreachable!("that was before"),
        }
        Ok(ColumnBatch { values: values.as_ptr().cast(), valid: if lists.are_all { null() } else { lists.present.as_ptr() } })
    }
}

impl Lists {
    fn start(&mut self, rows: usize, needs_lens: bool, has_nulls: bool) {
        self.present.clear();
        self.present.resize(BATCH / 8, 0);
        (self.are_all, self.needs_lens) = (true, needs_lens);
        self.lens.clear();
        self.lens.resize(rows, 0);
        self.has_nulls.clear();
        self.has_nulls.resize(if has_nulls { rows } else { 0 }, false);
    }

    /// Tells that all of these rows have one with some values, given where they start in a chunk, and the end of the last one.
    fn set_all(&mut self, rows: Range<usize>, starts: &[u32]) {
        for bits in rows.start / 8..rows.end.div_ceil(8) {
            let from = rows.start.saturating_sub(bits * 8);
            let after = (bits * 8 + 8).saturating_sub(rows.end);
            self.present[bits] |= u8::MAX << from & u8::MAX >> after;
        }
        if self.needs_lens {
            self.lens[rows].iter_mut().zip(starts.windows(2)).for_each(|(len, ends)| *len = (ends[1] - ends[0]) as i64);
        }
    }

    /// Tells that there's one in this row, or none.
    fn set(&mut self, row: usize, is_present: bool, len: usize) {
        self.present[row / 8] |= (is_present as u8) << (row % 8);
        self.are_all &= is_present;
        self.lens[row] = len as i64;
    }
}

impl Found {
    fn start(&mut self, rows: usize) {
        self.places.clear();
        self.places.resize(rows, 0);
    }

    /// Finds out which entries of the chunk are this value. For texts, `output` is what says that.
    fn look(&mut self, nest: &mut Nest, of: Type, wanted: &ConstantItem, output: usize) -> Result<()> {
        if std::mem::replace(&mut self.is_known, true) {
            return Ok(());
        }
        let chunk = &mut nest.buffers.chunk;
        let (of, number, values) = match wanted {
            ConstantItem::Number(number) => (of, *number, nest.source.values(of, chunk)?),
            ConstantItem::Bytes(_) => {
                let mut values = nest.source.output(chunk, output)?;
                if chunk.present < chunk.count {
                    self.expanded.resize((BATCH + ROWS_PER_STEP) * size_of::<i32>(), 0);
                    if chunk.present > 0 {
                        unsafe { decode(Decoder::Expand { ty: ColumnType::Int32 })(values, chunk.count.div_ceil(ROWS_PER_STEP), chunk.valid.as_mut_ptr(), self.expanded.as_mut_ptr()) };
                    } else {
                        self.expanded.fill(0);
                    }
                    values = self.expanded.as_ptr();
                }
                (Type::Boolean, 1, values)
            }
        };
        // Others look at 8 bytes at once.
        self.bits.resize(chunk.count.div_ceil(8) + 8, 0);
        unsafe { same_numbers(of)(values, chunk.count, number as u64, self.bits.as_mut_ptr()) };
        if chunk.present < chunk.count {
            // In place of null, there's 0.
            self.bits.iter_mut().zip(&chunk.valid).for_each(|(found, valid)| *found &= valid);
        }
        Ok(())
    }

    /// The first one of these entries that's the value.
    fn first(&self, entries: Range<usize>) -> Option<usize> {
        let mut start = entries.start;
        while start < entries.end {
            let bits = bits_at(&self.bits, start);
            if bits != 0 {
                return Some(start + bits.trailing_zeros() as usize).filter(|entry| *entry < entries.end);
            }
            start += 56;
        }
        None
    }
}

/// If at least one in this many entries of a chunk is wanted, all of its values are decoded.
const MANY: usize = 8;

/// Lists that are all in a chunk, and its values.
struct Copying<'b> {
    values: *const u8,
    valid: Option<&'b [u8]>,
    /// Where they start, and the end of the last one.
    starts: &'b [u32],
    /// The row of the first one.
    first: usize,
}

impl Copying<'_> {
    /// Copies the value at a place of each list, or 0 or an empty text if there's none.
    ///
    /// # Safety
    /// All values have to be there, with this type, and the item needs room for all rows.
    unsafe fn copy(&self, ty: ColumnType, place: impl Fn(usize) -> i64, item: &mut Item) {
        unsafe {
            match ty {
                ColumnType::Int32 => self.copy_all::<1, u32>(place, item),
                ColumnType::Int64 => self.copy_all::<1, u64>(place, item),
                ColumnType::Text => self.copy_all::<2, u64>(place, item),
            }
        }
    }

    /// The same for values that are some words of a type.
    unsafe fn copy_all<const WORDS: usize, T: Copy + Default>(&self, place: impl Fn(usize) -> i64, item: &mut Item) {
        let from = self.values.cast::<[T; WORDS]>();
        let to = item.values.as_mut_ptr().cast::<[T; WORDS]>();
        for (number, ends) in self.starts.windows(2).enumerate() {
            let row = self.first + number;
            let (start, count) = (ends[0] as usize, (ends[1] - ends[0]) as i64);
            let place = place(row);
            // From 0 on. If the place is 0, that's the first one after the list.
            let number = if place > 0 { place - 1 } else { place.wrapping_add(count) };
            let is_inside = (number as u64) < count as u64;
            let entry = start + if is_inside { number as usize } else { 0 };
            // Null and empty lists have an entry as well, which isn't valid.
            let has_value = is_inside & self.valid.is_none_or(|valid| valid[entry / 8] >> (entry % 8) & 1 == 1);
            unsafe {
                let value = from.add(entry).read();
                to.add(row).write(if has_value { value } else { [T::default(); WORDS] });
            }
            item.valid[row / 8] |= (has_value as u8) << (row % 8);
        }
    }
}

/// What to find out about the lists of some rows.
pub struct Look<'b> {
    of: Type,
    wanted: &'b [(usize, ConstantItem)],
    found: &'b mut [Found],
    lists: Option<&'b mut Lists>,
    has_nulls: bool,
    places: Places<'b>,
    items: &'b mut [Item],
    only: Option<&'b [u32]>,
    picks: &'b mut Picks,
    memory: &'b ReadMemory<'b>,
}

impl<'b> Look<'b> {
    /// Only the values at some places.
    pub fn at_places(of: Type, places: &'b [Vec<i64>], items: &'b mut Vec<Item>, picks: &'b mut Picks, only: Option<&'b [u32]>, memory: &'b ReadMemory<'b>) -> Self {
        items.resize_with(places.len(), Item::default);
        Look { of, wanted: &[], found: &mut [], lists: None, has_nulls: false, places: Places::ByRow(places), items, only, picks, memory }
    }

    /// Goes through the lists of the next rows.
    pub fn through(mut self, nest: &mut Nest, rows: usize) -> Result<()> {
        self.picks.texts.start_batch();
        self.picks.all.clear();
        self.items.iter_mut().for_each(|item| item.start(self.of.stored()));
        self.found.iter_mut().for_each(|found| found.is_known = false);
        let mut done = 0;
        while done < rows {
            if nest.buffers.next == nest.buffers.starts.len() {
                require(self.next_chunk(nest)?, "a column has fewer rows than its row group");
                require(nest.buffers.starts.first() == Some(&0), "a column doesn't start with a new row");
            }
            // The last list of a chunk can go on in the next one.
            let first = nest.buffers.next;
            let complete = (nest.buffers.starts.len() - first - 1).min(rows - done);
            nest.buffers.next += complete;
            self.complete(nest, first, done..done + complete)?;
            done += complete;
            if done < rows {
                self.last_of_chunk(nest, done)?;
                done += 1;
            }
        }
        let is_done = nest.buffers.next == nest.buffers.starts.len();
        self.pick(nest, is_done)
    }

    fn next_chunk(&mut self, nest: &mut Nest) -> Result<bool> {
        self.pick(nest, true)?;
        self.found.iter_mut().for_each(|found| found.is_known = false);
        nest.next_chunk()
    }

    /// Lists that are all in the current chunk, given the number of the first one there.
    fn complete(&mut self, nest: &mut Nest, first: usize, rows: Range<usize>) -> Result<()> {
        if rows.is_empty() {
            return Ok(());
        }
        for number in 0..self.found.len() {
            let (output, wanted) = (number, &self.wanted[number].1);
            self.found[number].look(nest, self.of, wanted, output)?;
        }
        let ListLevels { filled, present } = nest.levels;
        let NestBuffers { chunk, starts, .. } = &*nest.buffers;
        let starts = &starts[first..=first + rows.len()];
        let entries = |row: usize| starts[row - rows.start] as usize..starts[row - rows.start + 1] as usize;
        let level = |row: usize| chunk.level(1, starts[row - rows.start] as usize);
        if let Some(lists) = &mut self.lists {
            // Null and empty lists have an entry that isn't there either.
            let are_filled = chunk.present == chunk.count;
            if are_filled {
                lists.set_all(rows.clone(), starts);
            }
            for row in if are_filled { 0..0 } else { rows.clone() } {
                let (level, entries) = (level(row), entries(row));
                lists.set(row, level >= present, if level >= filled { entries.len() } else { 0 });
                if self.has_nulls {
                    lists.has_nulls[row] = level >= filled && chunk.has_null(entries);
                }
            }
        }
        for found in &mut *self.found {
            for row in rows.clone() {
                let entries = entries(row);
                // Null and empty lists have an entry without a value.
                found.places[row] = found.first(entries.clone()).map_or(0, |entry| (entry - entries.start + 1) as i64);
            }
        }
        let picked = self.only.filter(|_| matches!(self.places, Places::Constant(_))).map_or(rows.len(), |only| {
            let before = |row: usize| only.partition_point(|other| (*other as usize) < row);
            before(rows.end) - before(rows.start)
        });
        if picked * self.places.count() * MANY >= chunk.count {
            return self.copy(nest, first, rows);
        }
        for item in 0..self.places.count() {
            let mut look = |row: usize| {
                let place = self.places.at(item, row);
                if place == 0 || level(row) < filled {
                    return;
                }
                let entries = entries(row);
                let entry = if place > 0 { place.checked_add(entries.start as i64 - 1) } else { place.checked_add(entries.end as i64) };
                if let Some(entry) = entry.filter(|entry| (entries.start as i64..entries.end as i64).contains(entry)) {
                    self.picks.all.push(Pick { entry: entry as u32, row: row as u32, item: item as u32 });
                }
            };
            match (self.only, self.places) {
                // The others have no places.
                (Some(only), Places::Constant(_)) => {
                    let start = only.partition_point(|row| (*row as usize) < rows.start);
                    only[start..].iter().map(|row| *row as usize).take_while(|row| *row < rows.end).for_each(look);
                }
                _ => rows.clone().for_each(&mut look),
            }
        }
        Ok(())
    }

    /// The same as picking single values, but all of the chunk are decoded first. That's faster if a good part of them is wanted.
    fn copy(&mut self, nest: &mut Nest, first: usize, rows: Range<usize>) -> Result<()> {
        let NestBuffers { chunk, starts, .. } = &mut *nest.buffers;
        let values = nest.source.values(self.of, chunk)?;
        let from = Copying { values, valid: (chunk.present < chunk.count).then_some(&chunk.valid[..]), starts: &starts[first..=first + rows.len()], first: rows.start };
        assert!(rows.end <= BATCH);
        for (number, item) in self.items.iter_mut().enumerate().take(self.places.count()) {
            match self.places {
                Places::Constant(places) => unsafe { from.copy(self.of.stored(), |_| places[number], item) },
                Places::ByRow(places) => unsafe { from.copy(self.of.stored(), |row| places[number][row], item) },
            }
            if self.of.is_text() && !nest.source.keeps_texts() {
                let texts = unsafe { from_raw_parts_mut(item.values.as_mut_ptr().cast::<Bytes>(), rows.end) };
                texts[rows.start..].iter_mut().filter(|text| text.has_address()).for_each(|text| *text = unsafe { self.picks.texts.copy(text, self.memory) });
            }
        }
        Ok(())
    }

    /// The last list of the chunk. The rest of it can be in others.
    fn last_of_chunk(&mut self, nest: &mut Nest, row: usize) -> Result<()> {
        let start = nest.buffers.starts[nest.buffers.next] as usize;
        nest.buffers.next += 1;
        let level = nest.buffers.chunk.level(1, start);
        let (is_present, has_values) = (level >= nest.levels.present, level >= nest.levels.filled);
        let is_wanted = self.only.is_none_or(|only| only.binary_search(&(row as u32)).is_ok());
        // Nobody knows yet where they are, counted from the start.
        let from_end = is_wanted && has_values && (0..self.places.count()).any(|item| self.places.at(item, row) < 0);
        nest.buffers.pieces.clear();
        let (mut entries, mut before, mut goes_on) = (start..nest.buffers.chunk.count, 0, true);
        loop {
            if has_values && !entries.is_empty() {
                for number in 0..self.found.len() {
                    if self.found[number].places[row] == 0 {
                        let (output, wanted) = (number, &self.wanted[number].1);
                        self.found[number].look(nest, self.of, wanted, output)?;
                        let entry = self.found[number].first(entries.clone());
                        self.found[number].places[row] = entry.map_or(0, |entry| (before + entry - entries.start + 1) as i64);
                    }
                }
                if self.has_nulls && let Some(lists) = &mut self.lists {
                    lists.has_nulls[row] |= nest.buffers.chunk.has_null(entries.clone());
                }
                for item in 0..if is_wanted { self.places.count() } else { 0 } {
                    let place = self.places.at(item, row);
                    if place > before as i64 && place <= (before + entries.len()) as i64 {
                        self.picks.all.push(Pick { entry: (entries.start + (place as usize - before - 1)) as u32, row: row as u32, item: item as u32 });
                    }
                }
                if from_end {
                    let NestBuffers { chunk, pieces, .. } = &mut *nest.buffers;
                    let values = nest.source.values(self.of, chunk)?;
                    unsafe { pieces.add(self.of, values, chunk.valid(), entries.clone(), self.memory)? };
                }
                before += entries.len();
                require(before <= MOST_VALUES, "a list has too many values");
            }
            if !goes_on || !self.next_chunk(nest)? {
                break;
            }
            let next = nest.buffers.starts.first().map(|start| *start as usize);
            (entries, goes_on) = (0..next.unwrap_or(nest.buffers.chunk.count), next.is_none());
        }
        if let Some(lists) = &mut self.lists {
            lists.set(row, is_present, before);
        }
        if from_end {
            self.pick_from_end(&nest.buffers.pieces, row);
        }
        Ok(())
    }

    /// The same for places that are counted from the end of a list, whose values are all here.
    fn pick_from_end(&mut self, pieces: &Pieces, row: usize) {
        let ty = self.of.stored();
        for item in 0..self.places.count() {
            let place = self.places.at(item, row);
            let Some(number) = usize::try_from(place.saturating_add(pieces.count as i64)).ok().filter(|_| place < 0) else { continue };
            if !pieces.is_valid(number) {
                continue;
            }
            let value = pieces.values(self.of).wrapping_add(number * ty.width());
            unsafe {
                if ty == ColumnType::Text {
                    // Its memory is used again for the next list.
                    let text = self.picks.texts.copy(&*value.cast::<Bytes>(), self.memory);
                    self.items[item].set(ty, row, (&raw const text).cast());
                } else {
                    self.items[item].set(ty, row, value);
                }
            }
        }
    }

    /// Gets the values that are wanted of the current chunk. `is_done` says whether nothing else will need any of them.
    fn pick(&mut self, nest: &mut Nest, is_done: bool) -> Result<()> {
        let Picks { all, entries, positions, valid, picked, texts } = &mut *self.picks;
        if all.is_empty() {
            return Ok(());
        }
        if !all.is_sorted_by_key(|pick| pick.entry) {
            all.sort_unstable_by_key(|pick| pick.entry);
        }
        // Several items can be the same one.
        entries.clear();
        for pick in &mut *all {
            if entries.last() != Some(&pick.entry) {
                entries.push(pick.entry);
            }
            pick.entry = entries.len() as u32 - 1;
        }
        let chunk = &mut nest.buffers.chunk;
        let count = entries.len();
        let has_nulls = chunk.present < chunk.count;
        if has_nulls {
            valid.clear();
            valid.resize(count.div_ceil(8), 0);
            find_present(&chunk.valid, 0, entries, 0..count, positions, valid);
        } else {
            std::mem::swap(entries, positions);
        }
        // Kernels need something there.
        let present = positions.len();
        positions.extend([0; ROWS_PER_STEP]);
        positions.truncate(present);
        if present > 0 {
            let (values, are_kept) = nest.source.pick(chunk, positions, self.of.stored(), picked, is_done)?;
            let ty = self.of.stored();
            // Which value of these each entry is.
            let mut place = 0;
            let mut last = 0;
            for Pick { entry, row, item } in &*all {
                let entry = *entry as usize;
                let is_valid = |entry: usize| !has_nulls || valid[entry / 8] >> (entry % 8) & 1 == 1;
                while last < entry {
                    place += is_valid(last) as usize;
                    last += 1;
                }
                if !is_valid(entry) {
                    continue;
                }
                let value = values.wrapping_add(place * ty.width());
                let item = &mut self.items[*item as usize];
                unsafe {
                    if ty == ColumnType::Text && !are_kept {
                        let text = texts.copy(&*value.cast::<Bytes>(), self.memory);
                        item.set(ty, *row as usize, (&raw const text).cast());
                    } else {
                        item.set(ty, *row as usize, value);
                    }
                }
            }
        }
        all.clear();
        Ok(())
    }
}
