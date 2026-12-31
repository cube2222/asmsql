//! Makes a stored result as a table while the part of the statement that it's from still runs.
//!
//! Each thread turns its rows into columns as soon as they are there, when they're still in its cache. So they are never in memory twice, once as rows and once as columns. Each thread has chunks of its own, and
//! notes where the rows of each morsel are. That's their order in the table.

use crate::{
    Result, Type,
    copy::{RowWriter, Target},
    limit::{QueryMemory, Reservation},
    memory::{Bounded, Chunk, MORSEL, MemoryTable, Stretch, wider},
    schedule::{Cancel, Stop},
    text::Texts,
};
use compiler::{Bytes, OutputColumn};
use std::{any::Any, ops::Range, slice::from_raw_parts_mut, sync::{Arc, Mutex, atomic::{AtomicUsize, Ordering::Relaxed}}};

/// How stored results are made. Anything but the default is only for tests, so that small tables also have several chunks.
#[derive(Clone, Copy, Debug)]
pub struct ResultOptions {
    /// How many rows a chunk has at most.
    pub chunk: usize,
    /// Up to so many rows are copied into a single chunk at the end.
    pub gathered: usize,
}

impl Default for ResultOptions {
    fn default() -> Self {
        ResultOptions { chunk: MORSEL, gathered: MORSEL }
    }
}

/// A table that all threads make together.
pub struct Making<'a> {
    /// Which columns it has, and the types of these and all others.
    columns: Vec<usize>,
    types: Vec<Type>,
    memory: &'a QueryMemory,
    options: &'a ResultOptions,
    rows: AtomicUsize,
    made: Mutex<Vec<Made<'a>>>,
    /// The strings that rows have the addresses of, and that others have made.
    kept: Mutex<Vec<Vec<u8>>>,
}

/// What a thread has made.
struct Made<'a> {
    /// By column. All of them have as many.
    chunks: Vec<Vec<Chunk>>,
    bounds: Vec<Bounded>,
    /// With the number of the morsel, or of whatever else says which rows come first.
    stretches: Vec<(usize, Stretch)>,
    texts: Texts<'a>,
    reservation: Reservation<'a>,
}

impl<'a> Making<'a> {
    pub fn new(columns: Vec<usize>, types: Vec<Type>, memory: &'a QueryMemory, options: &'a ResultOptions) -> Self {
        Making { columns, types, memory, options, rows: AtomicUsize::new(0), made: Mutex::default(), kept: Mutex::default() }
    }

    /// How many rows there are, once all threads are done.
    pub fn len(&self) -> usize {
        self.rows.load(Relaxed)
    }

    /// The table, with the memory that it takes.
    pub fn table(self) -> Result<(MemoryTable, Reservation<'a>)> {
        let (mut columns, mut stretches, mut texts): (Vec<(Vec<Chunk>, Bounded)>, _, _) = (self.columns.iter().map(|_| (vec![], None)).collect(), vec![], vec![]);
        // They count as long as the chunks are there.
        let mut reservations = vec![];
        for made in self.made.into_inner().unwrap() {
            let before = columns.first().map_or(0, |(chunks, _)| chunks.len());
            stretches.extend(made.stretches.into_iter().map(|(number, stretch)| (number, Stretch { chunk: before + stretch.chunk, ..stretch })));
            for ((all, bounds), (chunks, own)) in columns.iter_mut().zip(made.chunks.into_iter().zip(made.bounds)) {
                all.extend(chunks);
                *bounds = wider(*bounds, own);
            }
            texts.push(made.texts);
            reservations.push(made.reservation);
        }
        let mut table = MemoryTable::of_threads(&self.columns, &self.types, columns, stretches, self.options.gathered);
        let mut reservation = self.memory.nothing();
        reservations.into_iter().for_each(|other| reservation.join(other));
        reservation.shrink_to(table.bytes());
        // Their own reservations are gone then.
        let mut kept = self.kept.into_inner().unwrap();
        kept.extend(texts.into_iter().flat_map(Texts::into_chunks));
        let size = kept.iter().map(Vec::capacity).sum();
        let kept: Arc<dyn Any + Send + Sync> = Arc::new(kept);
        table.keep(kept, size);
        reservation.grow_to(table.bytes())?;
        Ok((table, reservation))
    }
}

impl Target for Making<'_> {
    fn start_again(&self) -> Result<()> {
        self.made.lock().unwrap().clear();
        self.rows.store(0, Relaxed);
        Ok(())
    }

    fn can_leave_out(&self) -> bool {
        false
    }

    fn only(&self, needed: Range<usize>) {
        assert_eq!(needed, 0..usize::MAX, "it can't leave out any");
    }

    fn writer(&self, _: Stop, _: bool) -> Box<dyn RowWriter + Send + '_> {
        let empty = Made { chunks: self.columns.iter().map(|_| vec![]).collect(), bounds: vec![None; self.columns.len()], stretches: vec![], texts: Texts::new(self.memory), reservation: self.memory.nothing() };
        Box::new(Writer { of: self, made: Some(empty), part: 0, used: 0, is_full: true, bytes: 0 })
    }

    fn keep_texts(&self, groups: usize, texts: Vec<Vec<u8>>) -> Result<()> {
        // If most groups are there, it's better to take over the memory.
        if self.len() * 2 >= groups {
            self.kept.lock().unwrap().extend(texts);
            return Ok(());
        }
        for Made { chunks, stretches, texts: own, .. } in self.made.lock().unwrap().iter_mut() {
            for (_, chunks) in self.columns.iter().zip(chunks).filter(|(column, _)| self.types[**column].is_text()) {
                stretches.iter().try_for_each(|(_, Stretch { chunk, start, rows, .. })| unsafe { own.keep_all(texts_of(&mut chunks[*chunk], *start..start + rows), 2, 0) })?;
            }
        }
        Ok(())
    }

    fn finish(self: Box<Self>, _: &Cancel) -> Result<usize> {
        unreachable!("it becomes a table")
    }
}

/// The numbers of some strings.
fn texts_of(chunk: &mut Chunk, rows: Range<usize>) -> &mut [i64] {
    let texts = &mut chunk.values[rows.start * size_of::<Bytes>()..rows.end * size_of::<Bytes>()];
    unsafe { from_raw_parts_mut(texts.as_mut_ptr().cast(), texts.len() / 8) }
}

/// A thread's end of it.
struct Writer<'t, 'a> {
    of: &'t Making<'a>,
    made: Option<Made<'a>>,
    part: usize,
    /// How many rows of the last chunks are in use, and whether the next ones need new chunks.
    used: usize,
    is_full: bool,
    bytes: usize,
}

impl RowWriter for Writer<'_, '_> {
    fn start_part(&mut self, number: usize) {
        self.part = number;
        // Stretches start at a whole word of bits.
        self.used = self.used.next_multiple_of(64);
        self.is_full |= self.used >= self.of.options.chunk;
    }

    unsafe fn add(&mut self, mut rows: &[i64], width: usize, places: &[OutputColumn], strings_stay: bool) -> Result<()> {
        let made = self.made.as_mut().expect("it's only taken at the end");
        while !rows.is_empty() {
            if self.is_full {
                for (column, chunks) in self.of.columns.iter().zip(&mut made.chunks) {
                    chunks.push(if chunks.is_empty() { Chunk::default() } else { Chunk::with_room(self.of.options.chunk, self.of.types[*column]) });
                    self.bytes += chunks[chunks.len() - 1].bytes();
                }
                (self.used, self.is_full) = (0, false);
            }
            let at = self.used;
            let count = (rows.len() / width).min(self.of.options.chunk - at);
            let now = &rows[..count * width];
            for ((chunks, bounds), place) in made.chunks.iter_mut().zip(&mut made.bounds).zip(places) {
                let chunk = chunks.last_mut().expect("there's one");
                let before = chunk.bytes();
                *bounds = wider(*bounds, chunk.add(at, now, width, *place));
                self.bytes += chunk.bytes() - before;
                if place.ty.is_text() && !strings_stay {
                    unsafe { made.texts.keep_all(texts_of(chunk, at..at + count), 2, 0)? };
                }
            }
            let number = made.chunks.first().map_or(0, Vec::len).saturating_sub(1);
            match made.stretches.last_mut() {
                Some((part, stretch)) if *part == self.part && stretch.chunk == number && stretch.start + stretch.rows == at => stretch.rows += count,
                _ => made.stretches.push((self.part, Stretch { first: 0, chunk: number, start: at, rows: count })),
            }
            self.used += count;
            self.is_full = self.used == self.of.options.chunk;
            rows = &rows[count * width..];
        }
        made.reservation.grow_to(self.bytes)
    }

    fn end_part(&mut self) -> Result<()> {
        Ok(())
    }

    fn pass_on_rest(&mut self) -> Result<()> {
        Ok(())
    }
}

impl Drop for Writer<'_, '_> {
    fn drop(&mut self) {
        let made = self.made.take().filter(|made| !made.stretches.is_empty());
        self.of.rows.fetch_add(made.iter().flat_map(|made| &made.stretches).map(|(_, stretch)| stretch.rows).sum(), Relaxed);
        self.of.made.lock().unwrap().extend(made);
    }
}
