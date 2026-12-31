//! Collects the rows of a table that are left after its filters and lookups. Each thread has some of them.

use super::{Stored, copies::{OwnPairs, PairCount}, find, joined::Matches, lookup::KeyKernel, on_disk::{Collecting, PartitionWriter}, position, table::{Carrying, StoredTable}};
use crate::{
    Result, Type,
    batch::{Batch, Columns, Picked},
    limit::{QueryMemory, Reservation},
    sink::{BATCH, NO_STATE, Sink},
    text::Texts,
};
use compiler::{Bytes, ColumnBatch, ColumnType, JoinTable, ROWS_PER_STEP, StoredStage};
use std::slice::{from_raw_parts, from_raw_parts_mut};

/// What all threads share.
pub struct Shared<'a> {
    pub key: KeyKernel<'a>,
    /// What the rows with the same key can be sorted by, whose numbers come after each key: which one is the first, and whether it's text, which has two of them.
    orders: Vec<(usize, bool)>,
    width_of_orders: usize,
    /// How many more come after that.
    equal: usize,
    /// What to store, and its position in the scan.
    pub columns: Vec<(usize, Kept)>,
    /// If it needs the rows of tables that aren't in memory for long, where the matches in there are, and what's needed of them.
    pub carried: Vec<(usize, Carrying)>,
}

/// What's stored of each row. After the last one, each table has one more row that stands for no match. Whoever finds nothing there gets that one, so it needs the right value for everything here.
/// Most of these values are from [`Run::with_no_match`](super::Run::with_no_match), and those that are added later are from whoever does that: [`StoredTable::split_carried`], marks, and the best
/// matches of [another table](super::slots::matches).
///
/// **A row can be there several times:** once for each row that it carries from the same table on disk. That's right for everything that's about pairs, because each of these is one row of the join. How
/// many matches a key has, and so also how many rows there can be, is only counted after that. The one exception are subqueries that are used as a value, where a second row is an error. They never
/// carry rows of a table with several for a key, see `Progress::is_only_at_the_end`.
#[derive(Clone, Copy, Debug, PartialEq)]
pub enum Kept {
    /// A column by its number in the table, and its type. Without a match, it's null.
    Column(usize, Type),
    /// The number of the matching key in another table, given the number of that table. Without a match, it's the one that stands for no match in there as well. 0 would be its first key.
    Match(usize),
    /// Whether a link has a match, given its number. Without a match, it's 0.
    Mark(usize),
    /// One of these from the matching row in another table, given the number of that table.
    Carried(usize, Carried),
}

/// See [`Kept`]. Without a match, it's the same as there, whether the row itself has none, or the one that it's from.
#[derive(Clone, Copy, Debug, PartialEq)]
pub enum Carried {
    Column(usize, Type),
    Match(usize),
    Mark(usize),
    /// 1 if there's a matching row, and 0 without a match.
    HasRow,
    /// The same for the match of that row in a table whose rows have the same numbers.
    HasMatch(usize),
}

impl Kept {
    pub fn stored(self) -> ColumnType {
        if let Kept::Column(_, ty) | Kept::Carried(_, Carried::Column(_, ty)) = self { ty.stored() } else { ColumnType::Int32 }
    }
}

impl<'a> Shared<'a> {
    /// Everything that's stored of a row.
    pub fn kept(&self) -> impl Iterator<Item = Kept> {
        let carried = self.carried.iter().flat_map(|(_, carrying)| &carrying.kept);
        self.columns.iter().map(|(_, kept)| *kept).chain(carried.copied())
    }

    /// `on_disk` says what's needed of the matches that can be on disk.
    pub fn new(plan: &'a StoredStage, table: &JoinTable, stored: &Stored, on_disk: Vec<Carrying>) -> Self {
        let columns = plan.columns.iter().map(|(number, position)| (*position, Kept::Column(*number, table.facts.columns[*number].ty)));
        // For the others, it's enough that there was a match.
        let is_on_disk = |table: usize| on_disk.iter().any(|carrying| carrying.table() == table);
        let matches = plan.matches.iter().filter(|(table, _)| find(stored, *table).is_needed && !is_on_disk(*table)).map(|(table, source)| (position(&plan.scan, *source), Kept::Match(*table)));
        let marks = plan.marks.iter().map(|(link, source)| (position(&plan.scan, *source), Kept::Mark(*link)));
        let width_of_orders = plan.width_of_orders();
        let first = plan.key.width - width_of_orders - plan.equal;
        let orders = plan.orders.iter().scan(first, |next, order| {
            let (at, is_text) = (*next, order.by.ty.is_text());
            *next += 1 + is_text as usize;
            Some((at, is_text))
        });
        let columns = columns.chain(matches).chain(marks).collect();
        let match_of = |table: usize| plan.matches.iter().find(|(other, _)| *other == table).map(|(_, source)| position(&plan.scan, *source));
        let needed = |carrying: &Carrying| match_of(carrying.table()).filter(|_| find(stored, carrying.table()).is_needed);
        let carried = on_disk.iter().filter_map(|carrying| Some((needed(carrying)?, carrying.clone()))).collect();
        Shared { key: KeyKernel::new(&plan.key), orders: orders.collect(), width_of_orders, equal: plan.equal, columns, carried }
    }

    /// What is needed after all filters, by its position in the scan.
    pub fn reads(&self) -> Vec<usize> {
        let carried = self.carried.iter().map(|(position, _)| *position);
        self.key.reads().iter().copied().chain(self.columns.iter().map(|(position, _)| *position)).chain(carried).collect()
    }
}

/// A thread puts its rows into chunks, which never move. The first one has room for a few batches, and each one is twice as large as
/// the one before, up to this many rows. They are also what threads share the work by when all rows are there.
const LARGEST_CHUNK: usize = 1 << 16;
const FIRST_CHUNK: usize = 2 * BATCH;

/// Some rows of a thread. If they are sorted later, they are all from one morsel, so that there's an order for the chunks of all threads.
pub struct Chunk<'a> {
    pub rows: usize,
    /// The number of the morsel, in the order of the table.
    pub morsel: usize,
    room: usize,
    /// The numbers of each key, one row after the other.
    pub keys: Vec<i64>,
    /// The smallest and largest value of each of these numbers.
    pub ranges: Vec<(i64, i64)>,
    /// The numbers that the rows with the same key can be sorted by, each with a value for every row. See [`StoredStage::orders`].
    pub numbers: Vec<Vec<i64>>,
    /// The same for those that are text. They only have numbers once [all rows are there](super::texts).
    pub texts: Vec<Vec<Bytes>>,
    /// The one that they are sorted by, if they are, and their [ends](super::ends). These are only there once it's known [which ones](super::ends::choose) that are.
    pub order: Vec<i64>,
    pub end: Vec<i64>,
    /// How rows are sorted that have the same there, with the same number of these for each row. See [`StoredStage::equal`].
    pub of_equal: Vec<i64>,
    pub columns: Vec<Values>,
    _reservation: Reservation<'a>,
}

/// The values of something that is stored.
pub struct Values {
    pub kept: Kept,
    pub values: Vec<u8>,
    /// A byte for each row, which is 0 if it's null. Empty if there's no null in the chunk.
    pub present: Vec<u8>,
}

/// The rows of a thread.
pub struct Rows<'a> {
    pub chunks: Vec<Chunk<'a>>,
    /// Those with null as a part of their key. They are only there if rows without a match are needed as well.
    pub without_key: Vec<Chunk<'a>>,
    /// All strings of the keys and the values that don't fit into 16 bytes.
    pub texts: Texts<'a>,
}

impl<'a> Chunk<'a> {
    fn new(room: usize, shared: &Shared, memory: &'a QueryMemory) -> Result<Self> {
        // This may include the numbers to sort by.
        let width = shared.key.rows.width - shared.width_of_orders - shared.equal;
        let size = |kept: &Kept| kept.stored().width() + 1;
        let reservation = memory.reserve(room * (shared.key.rows.width * 8 + shared.kept().map(|kept| size(&kept)).sum::<usize>()))?;
        let columns = shared.kept().map(|kept| Values { kept, values: Vec::with_capacity(room * kept.stored().width()), present: vec![] });
        let numbers = shared.orders.iter().map(|(_, is_text)| Vec::with_capacity(if *is_text { 0 } else { room }));
        let texts = shared.orders.iter().map(|(_, is_text)| Vec::with_capacity(if *is_text { room } else { 0 }));
        Ok(Chunk { rows: 0, morsel: 0, room, keys: Vec::with_capacity(room * width), ranges: vec![(i64::MAX, i64::MIN); width], numbers: numbers.collect(), texts: texts.collect(), order: vec![], end: vec![], of_equal: Vec::with_capacity(room * shared.equal), columns: columns.collect(), _reservation: reservation })
    }

    /// Gives back the room that nothing needs anymore, if that's most of it. Otherwise, very many small morsels would take far more memory than their rows.
    fn finish(&mut self) {
        if self.rows * 4 > self.room {
            return;
        }
        self.keys.shrink_to_fit();
        self.numbers.iter_mut().for_each(Vec::shrink_to_fit);
        self.texts.iter_mut().for_each(Vec::shrink_to_fit);
        self.of_equal.shrink_to_fit();
        let mut bytes = self.numbers.iter().chain([&self.keys, &self.of_equal]).map(|numbers| size_of_val(&numbers[..])).sum::<usize>();
        bytes += self.texts.iter().map(|texts| size_of_val(&texts[..])).sum::<usize>();
        for Values { values, present, .. } in &mut self.columns {
            values.shrink_to_fit();
            present.shrink_to_fit();
            bytes += values.len() + present.len();
        }
        self.room = self.rows;
        self._reservation.shrink_to(bytes);
    }
}

impl<'a> Chunk<'a> {
    /// Rows that only have a key, given its numbers.
    pub fn with_keys(keys: Vec<i64>, width: usize, memory: &'a QueryMemory) -> Result<Self> {
        let range = |at: usize| keys.iter().skip(at).step_by(width).fold((i64::MAX, i64::MIN), |(min, max), key| (min.min(*key), max.max(*key)));
        let (rows, ranges) = (keys.len() / width, (0..width).map(range).collect());
        let _reservation = memory.reserve(size_of_val(&keys[..]))?;
        Ok(Chunk { rows, morsel: 0, room: rows, keys, ranges, numbers: vec![], texts: vec![], order: vec![], end: vec![], of_equal: vec![], columns: vec![], _reservation })
    }

    /// Rows with these keys and columns.
    pub fn with_columns(keys: Vec<i64>, width: usize, columns: Vec<Values>, morsel: usize, memory: &'a QueryMemory) -> Result<Self> {
        let mut chunk = Chunk::with_keys(keys, width, memory)?;
        let bytes = size_of_val(&chunk.keys[..]) + columns.iter().map(|column| column.values.len() + column.present.len()).sum::<usize>();
        chunk._reservation.grow_to(bytes)?;
        Ok(Chunk { columns, morsel, ..chunk })
    }
}

/// Strings of a batch that were copied already, each one with its copy. Many columns only have a few different ones, which come from
/// a dictionary, and then have the same address. In the next batch, something else can be there.
struct Copied {
    texts: [(Bytes, Bytes); 1 << COPIED_BITS],
    /// How many batches of the column to go without this, because most strings weren't in there.
    pause: usize,
}

const COPIED_BITS: usize = 8;
const PAUSE: usize = 32;
const NO_TEXT: Bytes = Bytes { first: 0, rest: 0 };

impl Copied {
    fn new() -> Copied {
        Copied { texts: [(NO_TEXT, NO_TEXT); 1 << COPIED_BITS], pause: 0 }
    }

    /// Replaces strings by copies that stay.
    ///
    /// # Safety
    /// There have to be strings at their addresses.
    unsafe fn keep_all(&mut self, all: &mut [Bytes], texts: &mut Texts) -> Result<()> {
        self.texts.fill((NO_TEXT, NO_TEXT));
        let mut new = 0;
        for text in all.iter_mut().filter(|text| text.has_address()) {
            let place = text.rest.wrapping_mul(0x9e37_79b9_7f4a_7c15) >> (64 - COPIED_BITS);
            let (known, copy) = &mut self.texts[place as usize];
            if *known != *text {
                (*known, *copy) = (*text, unsafe { texts.keep(*text)? });
                new += 1;
            }
            *text = *copy;
        }
        self.pause = if new * 2 > all.len() { PAUSE } else { 0 };
        Ok(())
    }
}

impl Values {
    /// Adds the values of some rows. There are already `before` in the chunk, which has room for `room`.
    fn add(&mut self, column: ColumnBatch, count: usize, before: usize, room: usize, texts: &mut Texts, copied: Option<&mut Copied>) -> Result<()> {
        let is_present = |row: usize| column.valid.is_null() || unsafe { *column.valid.add(row / 8) } >> (row % 8) & 1 == 1;
        if !column.valid.is_null() || !self.present.is_empty() {
            if self.present.is_empty() {
                self.present.reserve_exact(room);
                self.present.resize(before, 1);
            }
            self.present.extend((0..count).map(|row| is_present(row) as u8));
        }
        let ty = self.kept.stored();
        let Some(copied) = copied else {
            self.values.extend_from_slice(unsafe { from_raw_parts(column.values, count * ty.width()) });
            return Ok(());
        };
        // What's in place of a null can have an address without a string.
        let mut own = [NO_TEXT; BATCH];
        let own = &mut own[..count];
        unsafe { own.as_mut_ptr().copy_from_nonoverlapping(column.values.cast(), count) };
        if !column.valid.is_null() {
            own.iter_mut().enumerate().filter(|(row, _)| !is_present(*row)).for_each(|(_, text)| *text = NO_TEXT);
        }
        if copied.pause == 0 {
            unsafe { copied.keep_all(own, texts)? };
        } else {
            copied.pause -= 1;
            unsafe { texts.keep_all(numbers_of(own), 2, 0)? };
        }
        self.values.extend_from_slice(unsafe { from_raw_parts(own.as_ptr().cast(), size_of_val(own)) });
        Ok(())
    }
}

fn numbers_of(texts: &mut [Bytes]) -> &mut [i64] {
    unsafe { from_raw_parts_mut(texts.as_mut_ptr().cast(), 2 * texts.len()) }
}

/// The end of a scan whose rows are stored. They stay for longer than the scan.
pub struct Worker<'a, 'c, 'm> {
    shared: &'a Shared<'a>,
    pub batch: Batch<'a>,
    memory: &'m QueryMemory,
    /// The tables with the rows that are [carried](Shared::carried), as far as they are in memory now, and their values.
    carried: Vec<(&'a StoredTable<'a>, Vec<ColumnBatch>)>,
    /// Some of these values.
    _made: Vec<Vec<u32>>,
    pub done: Collected<'c, 'm>,
    /// For each column with text.
    copied: Vec<Option<Box<Copied>>>,
    keys: Vec<i64>,
    numbers: Vec<u32>,
    /// For rows that are split, because some have no key, or several matches.
    picked: Vec<Picked>,
    /// For each table with rows that are carried.
    pairs: Vec<Pairs>,
    /// If it stops once it's clear that there will be far too many of these.
    counting: Option<&'a PairCount>,
    counted: OwnPairs,
    morsel: usize,
}

/// Finds the matches of some rows in a table.
#[derive(Default)]
struct Pairs {
    matches: Matches,
    found: Vec<u32>,
}

/// What a thread has collected.
pub struct Collected<'a, 'm> {
    pub rows: Rows<'m>,
    /// Those without a key, with texts of their own. They stay in memory if the others go to disk.
    pub without_key: Rows<'m>,
    /// If rows can go to disk.
    pub writer: Option<PartitionWriter<'a, 'm>>,
    most_rows: usize,
}

impl<'a, 'm> Collected<'a, 'm> {
    pub fn new(collecting: Option<&'a Collecting<'m>>, memory: &'m QueryMemory) -> Self {
        let [rows, without_key] = [(); 2].map(|()| Rows { chunks: vec![], without_key: vec![], texts: Texts::new(memory) });
        let most_rows = collecting.map_or(LARGEST_CHUNK, |collecting| collecting.most_rows().min(LARGEST_CHUNK));
        Collected { rows, without_key, writer: collecting.map(PartitionWriter::new), most_rows }
    }
}

impl<'a, 'c, 'm> Worker<'a, 'c, 'm> {
    pub fn new(shared: &'a Shared<'a>, batch: Batch<'a>, stored: &'a Stored<'a>, done: Collected<'c, 'm>, counting: Option<&'a PairCount>, memory: &'m QueryMemory) -> Self {
        let copied = shared.kept().map(|kept| (kept.stored() == ColumnType::Text).then(|| Box::new(Copied::new()))).collect();
        let picked = shared.kept().map(|_| Picked::default()).collect();
        let mut all_made = vec![];
        let mut values = |carrying: &Carrying| {
            let (values, made) = carrying.values(stored);
            all_made.extend(made);
            values
        };
        let carried = shared.carried.iter().map(|(_, carrying)| (find(stored, carrying.table()), values(carrying))).collect();
        Worker { shared, batch, memory, carried, _made: all_made, done, copied, keys: vec![], numbers: vec![0; BATCH + ROWS_PER_STEP], picked, pairs: shared.carried.iter().map(|_| Pairs::default()).collect(), counting, counted: OwnPairs::default(), morsel: 0 }
    }

    fn add(&mut self, source: &mut dyn Columns, count: usize) -> Result<()> {
        let Worker { shared, batch, keys, numbers, .. } = self;
        let columns = shared.columns.iter().map(|(position, _)| batch.column(source, *position)).collect::<Result<Vec<ColumnBatch>>>()?;
        batch.with_columns(source, shared.key.reads(), |columns| unsafe { shared.key.run(columns, count, numbers, keys) })?;
        let with_key = keys.len() / shared.key.rows.width;
        if !shared.carried.is_empty() {
            let found = shared.carried.iter().map(|(position, _)| Ok(batch.column(source, *position)?.values.cast::<u32>())).collect::<Result<Vec<_>>>()?;
            let row = |i: usize| if with_key < count { numbers[i] } else { i as u32 };
            let rows: Vec<u32> = (0..with_key).map(row).collect();
            let mut next = rows.iter().copied().peekable();
            let others: Vec<u32> = (0..count as u32).filter(|row| next.next_if_eq(row).is_none()).collect();
            let (all_keys, mut pairs) = (std::mem::take(keys), std::mem::take(&mut self.pairs));
            for (rows, keys) in [(&rows, Some(&all_keys[..])), (&others, None)] {
                self.add_pairs(&columns, &found, (rows, keys), (0..rows.len() as u32).collect(), vec![], &mut pairs)?;
            }
            (self.keys, self.pairs) = (all_keys, pairs);
            return Ok(());
        }
        if with_key == count {
            return self.push(&columns, count, true);
        }
        let mut others = vec![];
        let mut next = numbers[..with_key].iter().copied().peekable();
        others.extend((0..count as u32).filter(|row| next.next_if_eq(row).is_none()));
        let some = numbers[..with_key].to_vec();
        for (some, has_key) in [(some, true), (others, false)] {
            if !some.is_empty() {
                let of = columns.iter().zip(&self.shared.columns).zip(&mut self.picked);
                let some_columns: Vec<ColumnBatch> = of.map(|((column, (_, kept)), picked)| picked.pick(*column, kept.stored(), &some)).collect();
                self.push(&some_columns, some.len(), has_key)?;
            }
        }
        Ok(())
    }

    /// Adds each row with each of its matches in the tables whose rows are carried. `found` has these matches, for all rows of the batch. `rows_with_keys` are some of these rows, and their keys
    /// if they have one. `own` are the numbers of some of them, together with their rows in the first tables. The matches in all others are still missing.
    fn add_pairs(&mut self, columns: &[ColumnBatch], found: &[*const u32], rows_with_keys: (&[u32], Option<&[i64]>), own: Vec<u32>, of_tables: Vec<Vec<u32>>, pairs: &mut [Pairs]) -> Result<()> {
        if own.is_empty() {
            return Ok(());
        }
        let ((rows, keys), width) = (rows_with_keys, self.shared.key.rows.width);
        let Some((next, pairs)) = pairs.split_first_mut() else {
            let positions: Vec<u32> = own.iter().map(|own| rows[*own as usize]).collect();
            if let Some(counting) = self.counting {
                self.counted.add(positions.len(), positions.last().copied(), counting)?;
            }
            self.keys.clear();
            self.keys.reserve(own.len() * width + ROWS_PER_STEP);
            if let Some(keys) = keys {
                own.iter().for_each(|own| self.keys.extend_from_slice(&keys[*own as usize * width..][..width]));
            }
            let (of_own, of_others) = self.picked.split_at_mut(columns.len());
            let of_own = columns.iter().zip(&self.shared.columns).zip(of_own).map(|((column, (_, kept)), picked)| picked.pick(*column, kept.stored(), &positions));
            let values = self.carried.iter().zip(&of_tables).flat_map(|((_, values), rows)| values.iter().map(move |values| (values, rows)));
            let others = self.shared.kept().skip(columns.len()).zip(values).zip(of_others).map(|((kept, (values, rows)), picked)| picked.pick(*values, kept.stored(), rows));
            let all: Vec<ColumnBatch> = of_own.chain(others).collect();
            return self.push(&all, positions.len(), keys.is_some());
        };
        let number = of_tables.len();
        let starts = self.carried[number].0.starts();
        let Pairs { matches, found: of_rows, .. } = next;
        of_rows.clear();
        of_rows.extend(own.iter().map(|own| unsafe { *found[number].add(rows[*own as usize] as usize) }));
        let has_several = |starts: &[u32]| of_rows.iter().any(|key| starts[*key as usize + 1] - starts[*key as usize] > 1);
        if self.shared.carried[number].1.is_single && starts.is_some_and(has_several) {
            return Err(compiler::Error::SeveralRows.into());
        }
        match starts {
            None => matches.of_rows(of_rows),
            Some(starts) => matches.start(of_rows, starts),
        }
        while starts.is_none_or(|starts| matches.next(of_rows, starts)) {
            let pick = |list: &[u32]| matches.copies.iter().map(|copy| list[*copy as usize]).collect::<Vec<u32>>();
            let mut after: Vec<Vec<u32>> = of_tables.iter().map(|rows| pick(rows)).collect();
            after.push(matches.rows.clone());
            self.add_pairs(columns, found, rows_with_keys, pick(&own), after, pairs)?;
            if starts.is_none() {
                break;
            }
        }
        Ok(())
    }

    /// Adds rows to the last chunk. If they have one, their keys are in `keys`, where texts still have the addresses that they have in the batch.
    fn push(&mut self, columns: &[ColumnBatch], count: usize, has_key: bool) -> Result<()> {
        let Worker { shared, memory, done: Collected { rows, without_key, writer, most_rows }, copied, keys, morsel, .. } = self;
        let Rows { chunks, without_key, texts } = if has_key { rows } else { without_key };
        let is_full = |chunks: &[Chunk]| {
            let last = chunks.last().filter(|chunk| shared.orders.is_empty() || chunk.morsel == *morsel);
            last.is_none_or(|chunk| chunk.room - chunk.rows < count)
        };
        let to = if has_key { &mut *chunks } else { without_key };
        if let Some(writer) = writer.as_mut().filter(|writer| has_key && writer.has_many(texts)) {
            writer.take(to, texts, false)?;
        }
        if is_full(to) {
            let last = to.last_mut().filter(|chunk| shared.orders.is_empty() || chunk.morsel == *morsel);
            let room = last.map_or(FIRST_CHUNK, |chunk| (2 * chunk.room).min(*most_rows)).max(count);
            if let Some(before) = to.last_mut().filter(|before| before.morsel != *morsel) {
                before.finish();
            }
            if let Some(writer) = writer.as_mut().filter(|_| has_key) {
                writer.take(to, texts, false)?;
            }
            to.push(Chunk { morsel: *morsel, ..Chunk::new(room, shared, memory)? });
        }
        let Chunk { rows, room, columns: values, keys: stored, ranges, numbers: of_rows, texts: texts_of_rows, of_equal, .. } = to.last_mut().expect("there's room");
        for ((column, values), copied) in columns.iter().zip(values).zip(copied.iter_mut()) {
            values.add(*column, count, *rows, *room, texts, copied.as_deref_mut())?;
        }
        *rows += count;
        if !has_key {
            return Ok(());
        }
        let mut width = shared.key.rows.width;
        shared.key.rows.texts.iter().try_for_each(|at| unsafe { texts.keep_all(keys, width, *at) })?;
        if !shared.orders.is_empty() {
            let all = width;
            width -= shared.width_of_orders + shared.equal;
            for (((at, is_text), numbers), texts) in shared.orders.iter().zip(of_rows).zip(texts_of_rows) {
                if *is_text {
                    texts.extend(keys.chunks_exact(all).map(|key| Bytes { first: key[*at] as u64, rest: key[at + 1] as u64 }));
                } else {
                    numbers.extend(keys.iter().skip(*at).step_by(all));
                }
            }
            if shared.equal > 0 {
                keys.chunks_exact(all).for_each(|numbers| of_equal.extend_from_slice(&numbers[all - shared.equal..]));
            }
            // Each key moves to an earlier place, or stays where it is.
            let count = keys.len() / all;
            (1..count).for_each(|row| keys.copy_within(row * all..row * all + width, row * width));
            keys.truncate(count * width);
        }
        for (at, range) in ranges.iter_mut().enumerate() {
            let widen = |(min, max): (i64, i64), number: &i64| (min.min(*number), max.max(*number));
            *range = if width == 1 { keys.iter().fold(*range, widen) } else { keys.iter().skip(at).step_by(width).fold(*range, widen) };
        }
        stored.extend_from_slice(keys);
        Ok(())
    }
}

// The pointers are to tables that nobody changes.
unsafe impl Send for Worker<'_, '_, '_> {}

impl Sink for Worker<'_, '_, '_> {
    fn start_morsel(&mut self, number: usize) {
        self.morsel = number;
    }

    unsafe fn batch(&mut self, columns: &mut dyn Columns, rows: usize) -> Result<()> {
        let left = unsafe { self.batch.start(columns, rows, &NO_STATE)? };
        self.counted.start(rows, left);
        if left > 0 {
            self.add(columns, left)?;
        }
        self.counted.end();
        self.batch.end(left);
        Ok(())
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    /// What's in place of a null can have any address, so nothing may read a text from there.
    #[test]
    fn nulls_with_an_address() {
        let (memory, bytes) = (QueryMemory::new(1 << 30), b"a text that doesn't fit into 16 bytes");
        let text = Bytes::new(bytes);
        let (values, valid) = ([text, Bytes { first: text.first, rest: 8 }], [0b01]);
        let column = ColumnBatch { values: values.as_ptr().cast(), valid: valid.as_ptr() };
        // Once looking for copies that are there already, and once without that.
        for pause in [0, 1] {
            let (mut own, mut texts) = (Values { kept: Kept::Column(0, Type::Text), values: vec![], present: vec![] }, Texts::new(&memory));
            own.add(column, 2, 0, 2, &mut texts, Some(&mut Copied { pause, ..Copied::new() })).unwrap();
            let stored: &[Bytes] = unsafe { from_raw_parts(own.values.as_ptr().cast(), 2) };
            assert_eq!((unsafe { stored[0].bytes() }, stored[1] == NO_TEXT, &own.present[..]), (&bytes[..], true, &[1, 0][..]));
        }
    }
}
