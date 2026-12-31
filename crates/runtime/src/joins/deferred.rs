//! Rows that look for matches which could be on disk. They wait until these are loaded, sorted by the rounds in which that happens, and then go through the rest of their stage again.
//!
//! Only what's still needed of them is kept. Conditions that they have passed don't run again.

use super::packed::{ReadAgain, RowLayout};
use crate::{
    Options, Result,
    limit::QueryMemory,
    schedule::{Cancel, Stop, in_parallel},
    sink::{BATCH, Sink},
    spill::{Spill, parts::{OfPart, PartWriter, RowsOnDisk, Split, by_part}},
    text::Texts,
};
use compiler::{Bytes, ColumnBatch, ColumnType, PipelineColumn, json_values::MISSING};
use std::sync::Mutex;

/// The number of a match that's on disk, given the round in which it's loaded. No table has that many rows.
pub fn match_in_round(round: u16) -> u32 {
    u32::MAX - round as u32
}

/// The round of a match, if it's on disk.
fn round_of(found: u32) -> Option<usize> {
    (found >= u32::MAX - u16::MAX as u32).then(|| (u32::MAX - found) as usize)
}

/// Where rows can wait.
#[derive(Clone, Copy)]
pub struct Room<'a> {
    pub spill: &'a Spill<'a>,
    pub options: &'a Options,
    pub memory: &'a QueryMemory,
}

/// What all threads share for rows that wait.
pub struct Deferring<'a> {
    rows: RowsOnDisk<'a>,
    layout: RowLayout,
    split: Split,
    /// The columns of the scan that are needed again, and for all columns, which one of these it is.
    pub columns: Vec<usize>,
    numbers: Vec<Option<usize>>,
    /// The matches that can be on disk.
    pub matches: Vec<MatchOnDisk>,
    /// What each column is, and the [errors](compiler::error_at) of texts that couldn't be converted.
    kinds: Vec<Kind>,
    errors: Mutex<Vec<Box<[u8]>>>,
}

/// A match in a table that's partly on disk.
pub struct MatchOnDisk {
    /// Where the numbers of these matches are.
    pub position: usize,
    /// How many other ones have to be known before this one, because the key comes from them.
    pub level: usize,
    /// In how many rounds the table is loaded, and how many [combinations] come before its next one.
    rounds: usize,
    step: usize,
}

impl MatchOnDisk {
    /// The round of its table in a combination, or 0 for the part in memory.
    pub fn round_in(&self, combination: usize) -> usize {
        combination / self.step % (self.rounds + 1)
    }
}

/// What the values of a column are.
#[derive(Clone, Copy, PartialEq)]
enum Kind {
    Number,
    Text,
    /// A number, and next to it one that says whether it's there.
    TwoNumbers,
    /// The same, but the second one can also be the address of an error.
    WithError,
}

/// Where rows wait if several tables are on disk, by the number of rounds of each. Round 0 stands for the part in memory, so a row in round 0 of all tables doesn't wait.
///
/// If the key of a match comes from another one that isn't there yet, it's also in round 0 for now. Once the other one is loaded, the row [waits again](Waiting::start_again) if it has to.
pub fn combinations(rounds: impl IntoIterator<Item = usize>) -> (Vec<usize>, usize) {
    let mut count = 1;
    let steps = rounds.into_iter().map(|rounds| {
        count *= rounds + 1;
        count / (rounds + 1)
    });
    (steps.collect(), count)
}

impl<'a> Deferring<'a> {
    /// `matches` says for each table on disk where the matches are, in how many rounds it's loaded, and their [level](MatchOnDisk::level).
    pub fn new(Room { spill, options, memory }: Room<'a>, scan: &[PipelineColumn], columns: Vec<usize>, matches: &[(usize, usize, usize)]) -> Self {
        let types: Vec<(ColumnType, bool)> = columns.iter().map(|column| (scan[*column].ty, scan[*column].nullable)).collect();
        let mut layout = RowLayout::new((0, &[]), &types);
        let kind = |column: &usize| match &scan[*column].function {
            Some(function) if function.has_errors() => Kind::WithError,
            Some(function) if function.has_second_number() => Kind::TwoNumbers,
            _ if scan[*column].ty == ColumnType::Text => Kind::Text,
            _ => Kind::Number,
        };
        let kinds: Vec<Kind> = columns.iter().map(kind).collect();
        kinds.iter().enumerate().filter(|(_, kind)| [Kind::TwoNumbers, Kind::WithError].contains(kind)).for_each(|(number, _)| layout.is_no_text(number));
        let rows = RowsOnDisk { spill, options, memory, size: layout.size(), texts: layout.texts.clone() };
        let (steps, count) = combinations(matches.iter().map(|(_, rounds, _)| *rounds));
        let split = rows.split(count, options.spill.from, usize::MAX);
        let numbers = (0..scan.len()).map(|column| columns.iter().position(|other| *other == column)).collect();
        let matches = matches.iter().zip(steps).map(|((position, rounds, level), step)| MatchOnDisk { position: *position, level: *level, rounds: *rounds, step }).collect();
        Deferring { rows, layout, split, columns, numbers, matches, kinds, errors: Mutex::default() }
    }

    /// Everything that threads have kept.
    pub fn waiting<'r>(&'r self, threads: Vec<Deferred<'r, 'a>>) -> Waiting<'r, 'a> {
        let mut waiting = Waiting { of: self, rounds: by_part([], self.split.chosen.parts()), texts: vec![] };
        waiting.add(threads);
        waiting
    }
}

/// A thread's end of it.
pub struct Deferred<'r, 'a> {
    to: &'r Deferring<'a>,
    parts: PartWriter<'r, 'a>,
    texts: Texts<'a>,
    /// The rows of a batch that wait, among those that are left, and for which combination of rounds.
    rows: Vec<u32>,
    rounds: Vec<usize>,
    all: Vec<u32>,
    places: Vec<*mut u64>,
    own: Vec<Bytes>,
}

// The places are only used within a call.
unsafe impl Send for Deferred<'_, '_> {}

impl<'r, 'a> Deferred<'r, 'a> {
    pub fn new(to: &'r Deferring<'a>) -> Self {
        let texts = Texts::with_chunks(Some(to.rows.collected()), to.rows.memory);
        Deferred { to, parts: PartWriter::new(&to.rows, &to.split), texts, rows: vec![], rounds: vec![], all: vec![], places: vec![], own: vec![] }
    }
}

impl Deferred<'_, '_> {
    /// Finds the rows that have to wait for one of these matches, given all columns, while a combination is loaded. Writes the numbers of the others to `kept`, and returns how many these are.
    ///
    /// # Safety
    /// The matches of that many rows have to be there.
    pub unsafe fn find(&mut self, which: &[usize], combination: usize, columns: &[ColumnBatch], count: usize, kept: &mut [u32]) -> usize {
        self.all.clear();
        self.all.resize(count, 0);
        for MatchOnDisk { position, step, .. } in which.iter().map(|number| &self.to.matches[*number]) {
            let matches = unsafe { std::slice::from_raw_parts(columns[*position].values.cast::<u32>(), count) };
            for (all, found) in self.all.iter_mut().zip(matches) {
                *all += round_of(*found).map_or(0, |round| (round * step) as u32);
            }
        }
        self.rows.clear();
        self.rounds.clear();
        let mut others = 0;
        for (row, round) in self.all.iter().enumerate() {
            kept[others] = row as u32;
            match round {
                0 => others += 1,
                round => {
                    self.rows.push(row as u32);
                    self.rounds.push(combination + *round as usize);
                }
            }
        }
        others
    }

    /// Keeps the rows that were just found, given the columns of all.
    ///
    /// # Safety
    /// The columns that are needed again have to be there.
    pub unsafe fn keep(&mut self, columns: &[ColumnBatch]) -> Result<()> {
        let Deferred { to: Deferring { rows: on_disk, layout, split, columns: needed, kinds, errors, .. }, parts, texts, rows, rounds, places, own, .. } = self;
        let mut sizes = vec![0; split.chosen.parts()];
        rounds.iter().for_each(|round| sizes[*round] += layout.size());
        let mut next = parts.places(&sizes)?;
        places.clear();
        places.extend(rounds.iter().map(|round| {
            let place = next[*round];
            next[*round] = unsafe { place.add(layout.words) };
            place
        }));
        unsafe { layout.start(places) };
        for (number, column) in needed.iter().enumerate() {
            let ColumnBatch { values, valid } = columns[*column];
            let is_there = |row: u32| valid.is_null() || unsafe { *valid.add(row as usize / 8) } >> (row % 8) & 1 == 1;
            let is_present = |i: usize| is_there(rows[i]);
            let is_present: Option<&dyn Fn(usize) -> bool> = if valid.is_null() { None } else { Some(&is_present) };
            if matches!(kinds[number], Kind::Number | Kind::TwoNumbers) {
                unsafe { layout.put(number, values, Some(rows), is_present, places) };
                continue;
            }
            own.clear();
            // What's in place of a null can have an address without a string.
            own.extend(rows.iter().map(|row| if is_there(*row) { unsafe { *values.cast::<Bytes>().add(*row as usize) } } else { Bytes { first: 0, rest: 0 } }));
            if kinds[number] == Kind::WithError {
                for value in own.iter_mut().filter(|value| !matches!(value.rest, 0 | MISSING)) {
                    let error: Box<[u8]> = unsafe { compiler::error_bytes(value.rest) }.into();
                    value.rest = error.as_ptr() as u64;
                    errors.lock().unwrap().push(error);
                }
                unsafe { layout.put(number, own.as_ptr().cast(), None, is_present, places) };
                continue;
            }
            unsafe {
                texts.keep_all(std::slice::from_raw_parts_mut(own.as_mut_ptr().cast(), 2 * own.len()), 2, 0)?;
                layout.put(number, own.as_ptr().cast(), None, is_present, places);
            }
        }
        parts.write_if_needed(texts)?;
        if !layout.texts.is_empty() && split.chosen.is_in_use() && texts.bytes() > on_disk.share() {
            parts.write_all()?;
            *texts = Texts::with_chunks(Some(on_disk.collected()), on_disk.memory);
        }
        Ok(())
    }
}

/// The same for rows that wait again. Only a single thread uses it, but it exists for longer than what that thread works with.
pub trait DefersAgain: Sync {
    /// See [`Deferred::find`].
    ///
    /// # Safety
    /// The same as there.
    unsafe fn find(&self, which: &[usize], combination: usize, columns: &[ColumnBatch], count: usize, kept: &mut [u32]) -> usize;

    /// See [`Deferred::keep`].
    ///
    /// # Safety
    /// The same as there.
    unsafe fn keep(&self, columns: &[ColumnBatch]) -> Result<()>;
}

impl DefersAgain for Mutex<Deferred<'_, '_>> {
    unsafe fn find(&self, which: &[usize], combination: usize, columns: &[ColumnBatch], count: usize, kept: &mut [u32]) -> usize {
        unsafe { self.lock().unwrap().find(which, combination, columns, count, kept) }
    }

    unsafe fn keep(&self, columns: &[ColumnBatch]) -> Result<()> {
        unsafe { self.lock().unwrap().keep(columns) }
    }
}

/// Rows that wait for each [combination](combinations) of rounds.
pub struct Waiting<'r, 'a> {
    of: &'r Deferring<'a>,
    rounds: Vec<OfPart<'a>>,
    /// Rows in memory have the addresses of these.
    texts: Vec<Texts<'a>>,
}

impl<'r, 'a> Waiting<'r, 'a> {
    /// Where they are from.
    pub fn deferring(&self) -> &'r Deferring<'a> {
        self.of
    }

    /// Where so many threads put rows whose next match has to be loaded as well. They come back with [`add_again`](Self::add_again).
    pub fn start_again(&self, threads: usize) -> Vec<Mutex<Deferred<'r, 'a>>> {
        (0..threads).map(|_| Mutex::new(Deferred::new(self.of))).collect()
    }

    pub fn add_again(&mut self, threads: Vec<Mutex<Deferred<'r, 'a>>>) {
        self.add(threads.into_iter().map(|thread| thread.into_inner().unwrap()).collect());
    }

    fn add(&mut self, threads: Vec<Deferred<'r, 'a>>) {
        let (parts, texts): (Vec<_>, Vec<_>) = threads.into_iter().map(|thread| (thread.parts, thread.texts)).unzip();
        self.texts.extend(texts);
        for (round, more) in self.rounds.iter_mut().zip(by_part(parts, self.of.split.chosen.parts())) {
            round.rows.extend(more.rows);
            round.blocks.extend(more.blocks);
        }
    }

    /// How many combinations there are.
    pub fn combinations(&self) -> usize {
        self.rounds.len()
    }

    /// Whether any rows wait for a combination, or may do so later, because the key of a match isn't known yet.
    pub fn may_have_some(&self, combination: usize) -> bool {
        let later = self.of.matches.iter().filter(|found| found.level > 0).map(|found| found.round_in(combination) * found.step).filter(|later| *later > 0);
        let before = later.fold(vec![combination], |all, later| all.iter().flat_map(|combination| [*combination, combination - later]).collect());
        before.into_iter().any(|combination| !self.is_empty(combination))
    }

    pub fn count(&self) -> usize {
        self.rounds.iter().map(|round| round.bytes().0).sum::<usize>() / self.of.layout.size()
    }

    /// Whether nothing waits for a combination.
    pub fn is_empty(&self, round: usize) -> bool {
        self.rounds[round].bytes().0 == 0
    }

    /// Passes the rows of a combination on, with a thread for each sink. Each piece of them is like a morsel, with numbers from `morsel` on. Returns the number of the next one.
    pub fn pass_on(&mut self, round: usize, morsel: usize, stop: &Stop, cancel: &Cancel, sinks: Vec<&mut (dyn Sink + Send)>) -> Result<usize> {
        let pieces: Vec<_> = std::mem::take(&mut self.rounds[round]).pieces().collect();
        let (Deferring { rows: on_disk, layout, numbers, .. }, next) = (self.of, morsel + pieces.len());
        let threads = sinks.len().min(pieces.len()).max(1);
        let sinks = Mutex::new(sinks);
        let start = || Ok((sinks.lock().unwrap().pop().expect("there's one for each thread"), vec![]));
        in_parallel(threads, pieces.into_iter().enumerate(), cancel, start, |(sink, buffers), (number, piece)| {
            if stop.is_stopped() {
                return Ok(());
            }
            let rows = on_disk.rows_of(piece)?;
            sink.start_morsel(morsel + number);
            for some in rows.words().chunks(BATCH * layout.words) {
                if stop.is_stopped() {
                    break;
                }
                let mut columns = ReadAgain::new(layout, numbers, some, buffers);
                unsafe { sink.batch(&mut columns, some.len() / layout.words)? };
            }
            sink.end_morsel();
            Ok(())
        })?;
        Ok(next)
    }
}
