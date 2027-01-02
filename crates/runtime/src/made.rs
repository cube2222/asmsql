//! Makes a stored result as a table while the part of the statement that it's from still runs.
//!
//! Each thread turns its rows into columns as soon as they are there, when they're still in its cache. So they are never in memory twice, once as rows and once as columns. Each thread has chunks of its own, and
//! notes where the rows of each morsel are. That's their order in the table.
//!
//! If there's too little memory, a thread writes its full chunks to disk, the oldest ones first. Whoever reads the table then only reads the columns that it needs of these.

use crate::{
    Result, Rows, Type,
    copy::{RowWriter, Target},
    limit::{QueryMemory, Reservation},
    memory::{Bounded, Chunk, MORSEL, MemoryTable, Stretch, wider},
    schedule::{Cancel, Stop},
    spill::Spill,
    text::{Texts, free},
};
use compiler::{Bytes, ConstantText, OutputColumn};
use std::{any::Any, ops::Range, slice::from_raw_parts_mut, sync::{Arc, Mutex, atomic::{AtomicBool, AtomicUsize, Ordering::Relaxed}}};

/// How stored results are made. Anything but the default is only for tests, so that small tables also have several chunks.
#[derive(Clone, Copy, Debug)]
pub struct ResultOptions {
    /// How many rows a chunk has at most.
    pub chunk: usize,
    /// Up to so many rows are copied into a single chunk at the end.
    pub gathered: usize,
    /// How many percent of the memory limit all stored results together may take, if they can go to disk. That's less than for [joined tables](crate::JoinOptions::most_stored), because these come
    /// after them: with half of the limit for results, nothing was left for the tables, and far more queries had too little memory.
    pub most_stored: usize,
}

impl Default for ResultOptions {
    fn default() -> Self {
        ResultOptions { chunk: MORSEL, gathered: MORSEL, most_stored: 33 }
    }
}

/// A table that all threads make together.
pub struct Making<'a> {
    /// Which columns it has, and the types of these and all others.
    columns: Vec<usize>,
    types: Vec<Type>,
    /// The types if its rows are from a [large plan](compiler::Part::large), and whether they are.
    large_types: Option<Vec<Type>>,
    is_large: AtomicBool,
    memory: &'a QueryMemory,
    options: ResultOptions,
    on_disk: Option<OnDisk<'a>>,
    /// How many bytes the full chunks have that are in memory.
    in_memory: AtomicUsize,
    has_written: AtomicBool,
    rows: AtomicUsize,
    made: Mutex<Vec<Made<'a>>>,
    /// The strings that rows have the addresses of, and that others have made, or that are a part of the code.
    kept: Mutex<Vec<Vec<u8>>>,
    constants: Mutex<Vec<ConstantText>>,
}

/// When chunks go to disk.
pub struct OnDisk<'a> {
    pub spill: Spill<'a>,
    /// Once so many percent of the memory limit are in use. With 0, everything goes there.
    pub from: usize,
    /// Also once the full chunks in memory have more bytes than this.
    pub most: usize,
    /// How many bytes a chunk has at most, with its strings. Each thread has one that it's filling. Whoever reads the table in order can need one for each of these threads at the same time.
    pub largest: usize,
}

/// How many percent of the limit have to be free again before a thread stops writing.
const ENOUGH: usize = 12;

/// The fewest rows that fill a chunk without long strings. Otherwise, blocks could be tiny.
const FEWEST_ROWS: usize = 1024;

/// How much memory the strings of a chunk get at once, at least and at most.
const LEAST_TEXTS: usize = 16 << 10;
const MOST_TEXTS: usize = 1 << 20;

/// What a thread has made.
struct Made<'a> {
    /// By column. All of them have as many.
    chunks: Vec<Vec<Chunk>>,
    bounds: Vec<Bounded>,
    /// With the number of the morsel, or of whatever else says which rows come first.
    stretches: Vec<(usize, Stretch)>,
    /// The strings of each chunk, so that they are gone together with it. If chunks never go to disk, all are in the first one.
    texts: Vec<Texts<'a>>,
    /// For everything but the strings.
    reservation: Reservation<'a>,
}

impl<'a> Making<'a> {
    pub fn new(columns: Vec<usize>, (types, large_types): (Vec<Type>, Option<Vec<Type>>), memory: &'a QueryMemory, options: ResultOptions, on_disk: Option<OnDisk<'a>>) -> Self {
        Making { columns, types, large_types, is_large: AtomicBool::new(false), memory, options, on_disk, in_memory: AtomicUsize::new(0), has_written: AtomicBool::new(false), rows: AtomicUsize::new(0), made: Mutex::default(), kept: Mutex::default(), constants: Mutex::default() }
    }

    fn types(&self) -> &[Type] {
        self.large_types.as_ref().filter(|_| self.is_large.load(Relaxed)).unwrap_or(&self.types)
    }

    /// How many rows there are, once all threads are done.
    pub fn len(&self) -> usize {
        self.rows.load(Relaxed)
    }

    /// How many rows a chunk has at most.
    fn most_rows(&self) -> usize {
        let width: usize = self.columns.iter().map(|column| self.types()[*column].stored().width()).sum();
        self.on_disk.as_ref().map_or(MORSEL, |on_disk| (on_disk.largest / width.max(1) / 64 * 64).clamp(FEWEST_ROWS, MORSEL)).min(self.options.chunk)
    }

    /// Writes a chunk of each column, unless that's done already. Returns how many bytes it had, without its strings.
    fn write(&self, chunks: &mut [Vec<Chunk>], number: usize, spill: &Spill) -> Result<usize> {
        let mut bytes = 0;
        for (column, chunks) in self.columns.iter().zip(chunks).filter(|(_, chunks)| !chunks[number].is_on_disk()) {
            let before = chunks[number].bytes();
            unsafe { chunks[number].write(self.types()[*column], spill)? };
            bytes += before - chunks[number].bytes();
        }
        Ok(bytes)
    }

    /// The rows of a whole statement. Somebody can read them once the engine is gone, and with it the threads that write to the disk. So all of them have to be there by then.
    pub fn rows(self, cancel: &Cancel) -> Result<Rows> {
        let spill = self.on_disk.as_ref().map(|on_disk| Spill::of(on_disk.spill.store(), self.memory, cancel));
        let (table, _) = self.table(cancel)?;
        spill.map_or(Ok(()), |spill| spill.wait_until_written())?;
        Ok(Rows::of_table(table))
    }

    /// The table, with the memory that it takes.
    pub fn table(self, cancel: &Cancel) -> Result<(MemoryTable, Reservation<'a>)> {
        // A single row can be a constant, so it stays.
        let writes_all = self.on_disk.as_ref().filter(|on_disk| on_disk.from == 0 && self.len() > 1);
        let (mut columns, mut stretches, mut texts): (Vec<(Vec<Chunk>, Bounded)>, _, _) = (self.columns.iter().map(|_| (vec![], None)).collect(), vec![], vec![]);
        // They count as long as the chunks are there.
        let mut reservations = vec![];
        for mut made in std::mem::take(&mut *self.made.lock().unwrap()) {
            let count = made.chunks.first().map_or(0, Vec::len);
            if let Some(OnDisk { spill, .. }) = writes_all {
                (0..count).try_for_each(|number| self.write(&mut made.chunks, number, spill).map(drop))?;
                made.texts.clear();
            }
            let before = columns.first().map_or(0, |(chunks, _)| chunks.len());
            stretches.extend(made.stretches.into_iter().map(|(number, stretch)| (number, Stretch { chunk: before + stretch.chunk, ..stretch })));
            for ((all, bounds), (chunks, own)) in columns.iter_mut().zip(made.chunks.into_iter().zip(made.bounds)) {
                all.extend(chunks);
                *bounds = wider(*bounds, own);
            }
            texts.extend(made.texts);
            reservations.push(made.reservation);
        }
        let chunks = columns.first().map_or(&[][..], |(chunks, _)| chunks);
        let (written, count) = (chunks.iter().filter(|chunk| chunk.is_on_disk()).count(), chunks.len());
        let store = self.on_disk.as_ref().filter(|_| written > 0).map(|on_disk| on_disk.spill.store().clone());
        if let Some(store) = &store {
            let [bytes, before] = store.written().map(|bytes| bytes.div_ceil(1 << 20));
            cancel.note(|| format!("  {written} of {count} chunks of this result went to disk. All results have written {before} MB there so far, which are {bytes} after compressing them"));
        }
        let mut table = MemoryTable::of_threads(&self.columns, self.types(), columns, stretches, self.options.gathered, store);
        let mut reservation = self.memory.nothing();
        reservations.into_iter().for_each(|other| reservation.join(other));
        reservation.shrink_to(table.bytes());
        // Their own reservations are gone then.
        let mut kept = std::mem::take(&mut *self.kept.lock().unwrap());
        kept.extend(texts.into_iter().flat_map(Texts::into_chunks));
        let size = kept.iter().map(Vec::capacity).sum();
        let kept: Arc<dyn Any + Send + Sync> = Arc::new((kept, self.constants.into_inner().unwrap()));
        table.keep(kept, size);
        reservation.grow_to(table.bytes())?;
        Ok((table, reservation))
    }
}

impl Target for Making<'_> {
    fn start_again(&self) -> Result<()> {
        self.made.lock().unwrap().clear();
        self.rows.store(0, Relaxed);
        self.in_memory.store(0, Relaxed);
        Ok(())
    }

    fn can_leave_out(&self) -> bool {
        false
    }

    fn set_large(&self, is_large: bool) {
        self.is_large.store(is_large, Relaxed);
    }

    fn only(&self, needed: Range<usize>) {
        assert_eq!(needed, 0..usize::MAX, "it can't leave out any");
    }

    fn writer(&self, _: Stop, _: bool) -> Box<dyn RowWriter + Send + '_> {
        let made = Made { chunks: self.columns.iter().map(|_| vec![]).collect(), bounds: vec![None; self.columns.len()], stretches: vec![], texts: vec![], reservation: self.memory.nothing() };
        Box::new(Writer { of: self, made: Some(made), part: 0, most_rows: self.most_rows(), used: 0, is_full: true, of_strings: 0, ended: 0, written: 0, bytes: 0 })
    }

    fn keep_texts(&self, groups: usize, texts: Vec<Vec<u8>>) -> Result<()> {
        // If most groups are there, it's better to take over the memory. But if some chunks are on disk, they have copies of their own.
        if self.len() * 2 >= groups && !self.has_written.load(Relaxed) {
            self.kept.lock().unwrap().extend(texts);
            return Ok(());
        }
        for Made { chunks, stretches, texts: own, .. } in self.made.lock().unwrap().iter_mut() {
            for (_, chunks) in self.columns.iter().zip(chunks).filter(|(column, _)| self.types()[**column].is_text()) {
                for (_, Stretch { chunk, start, rows, .. }) in stretches.iter() {
                    if chunks[*chunk].is_on_disk() {
                        continue;
                    }
                    let own = &mut own[if self.on_disk.is_some() { *chunk } else { 0 }];
                    unsafe { own.keep_all(texts_of(&mut chunks[*chunk], *start..start + rows), 2, 0)? };
                }
            }
        }
        free(texts);
        Ok(())
    }

    fn keep_constants(&self, constants: Vec<ConstantText>) {
        self.constants.lock().unwrap().extend(constants);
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
    /// How many rows the last chunk can have, and how many are in use. The next rows need a new one if it's full.
    most_rows: usize,
    used: usize,
    is_full: bool,
    /// How many bytes the long strings of the last chunk have.
    of_strings: usize,
    /// How many chunks are full, and counted in [`Making::in_memory`]. The first ones of them are on disk.
    ended: usize,
    written: usize,
    /// How many bytes all others have, without their strings.
    bytes: usize,
}

impl<'a> Writer<'_, 'a> {
    fn start_chunk(&mut self) {
        let (Making { columns, memory, on_disk, .. }, types) = (self.of, self.of.types());
        let made = self.made.as_mut().expect("it's only taken at the end");
        for (column, chunks) in columns.iter().zip(&mut made.chunks) {
            chunks.push(if chunks.is_empty() { Chunk::default() } else { Chunk::with_room(self.most_rows, types[*column]) });
            self.bytes += chunks[chunks.len() - 1].bytes();
        }
        if on_disk.is_some() || made.texts.is_empty() {
            made.texts.push(Texts::with_chunks(on_disk.as_ref().map(|on_disk| (on_disk.largest / 4).clamp(LEAST_TEXTS, MOST_TEXTS)), memory));
        }
        (self.used, self.of_strings, self.is_full) = (0, 0, false);
    }

    /// Once the last chunk is full, it can go to disk, and so can those before it. Does nothing if that has happened already.
    fn end_chunk(&mut self) -> Result<()> {
        let Making { memory, in_memory, on_disk: Some(on_disk), .. } = self.of else { return Ok(()) };
        let made = self.made.as_mut().expect("it's only taken at the end");
        if self.ended == made.texts.len() {
            return Ok(());
        }
        let size = |made: &Made, number: usize| made.chunks.iter().map(|chunks| chunks[number].bytes()).sum::<usize>() + made.texts[number].bytes();
        let count = made.texts.len();
        self.ended = count;
        in_memory.fetch_add(size(made, count - 1), Relaxed);
        // Each column gives back some memory, and the strings are last.
        let _writing = memory.writing();
        let mut is_over = on_disk.from == 0 || memory.is_over(on_disk.from) || in_memory.load(Relaxed) > on_disk.most;
        while is_over && self.written < count {
            let bytes = size(made, self.written);
            self.bytes -= self.of.write(&mut made.chunks, self.written, &on_disk.spill)?;
            self.of.has_written.store(true, Relaxed);
            made.texts[self.written] = Texts::new(memory);
            made.reservation.shrink_to(self.bytes);
            self.written += 1;
            let left = in_memory.fetch_sub(bytes, Relaxed) - bytes;
            // What's on its way to the disk is as good as gone.
            let used = memory.used().saturating_sub(memory.later());
            is_over = on_disk.from == 0 || used > memory.limit() / 100 * on_disk.from.saturating_sub(ENOUGH) || left > on_disk.most;
        }
        Ok(())
    }
}

impl RowWriter for Writer<'_, '_> {
    fn start_part(&mut self, number: usize) {
        self.part = number;
        // Stretches start at a whole word of bits.
        self.used = self.used.next_multiple_of(64);
        self.is_full |= self.used >= self.most_rows;
    }

    unsafe fn add(&mut self, mut rows: &[i64], width: usize, places: &[OutputColumn], strings_stay: bool) -> Result<()> {
        while !rows.is_empty() {
            if self.is_full {
                // The last part can have left too few rows in it.
                self.end_chunk()?;
                self.start_chunk();
            }
            let made = self.made.as_mut().expect("it's only taken at the end");
            let at = self.used;
            let mut count = (rows.len() / width).min(self.most_rows - at);
            if let Some(on_disk) = &self.of.on_disk {
                // With long strings, a few rows can be enough. That's also about those that stay for longer, because they are copied once the chunk goes to disk.
                let places: Vec<usize> = places.iter().filter(|place| place.ty.is_text()).map(|place| place.value).collect();
                let mut bytes = self.of_strings;
                let is_enough = |row: &[i64]| {
                    let texts = places.iter().map(|at| Bytes { first: row[*at] as u64, rest: 0 });
                    bytes += texts.filter(Bytes::has_address).map(|text| text.len()).sum::<usize>();
                    bytes >= on_disk.largest
                };
                if !places.is_empty() && let Some(last) = rows.chunks_exact(width).take(count).position(is_enough) {
                    count = last + 1;
                }
                self.of_strings = bytes;
            }
            let now = &rows[..count * width];
            for ((chunks, bounds), place) in made.chunks.iter_mut().zip(&mut made.bounds).zip(places) {
                let chunk = chunks.last_mut().expect("there's one");
                let before = chunk.bytes();
                *bounds = wider(*bounds, chunk.add(at, now, width, *place));
                self.bytes += chunk.bytes() - before;
                if place.ty.is_text() && !strings_stay {
                    unsafe { made.texts.last_mut().expect("there's one").keep_all(texts_of(chunk, at..at + count), 2, 0)? };
                }
            }
            let number = made.chunks.first().map_or(0, Vec::len).saturating_sub(1);
            match made.stretches.last_mut() {
                Some((part, stretch)) if *part == self.part && stretch.chunk == number && stretch.start + stretch.rows == at => stretch.rows += count,
                _ => made.stretches.push((self.part, Stretch { first: 0, chunk: number, start: at, rows: count })),
            }
            made.reservation.grow_to(self.bytes)?;
            self.used += count;
            rows = &rows[count * width..];
            self.is_full = self.used == self.most_rows || self.of.on_disk.as_ref().is_some_and(|on_disk| self.of_strings >= on_disk.largest);
            if self.is_full {
                self.end_chunk()?;
            }
        }
        Ok(())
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

#[cfg(test)]
mod tests {
    use super::*;
    use crate::{
        batch::{Columns, TextKernels},
        sink::{BATCH, Sink},
        spill::{Folder, UseZstd},
    };
    use compiler::{ColumnType, PipelineColumn};
    use std::slice::from_raw_parts;

    const TYPES: [Type; 4] = [Type::Int32, Type::Int64, Type::Float64, Type::Text];

    /// What a row has in the three columns that are stored. Some texts are long enough to fill a chunk with a few rows.
    fn row(number: usize) -> (Option<i32>, i64, String) {
        let long = if number.is_multiple_of(997) { 20_000 } else { number % 40 };
        ((number % 7 != 3 || number < 5000).then_some(number as i32 % 1000 - 500), number as i64 * 3, format!("{number} {}", "x".repeat(long)))
    }

    /// The rows of each morsel.
    #[derive(Default)]
    struct Read(Vec<(usize, Vec<(Option<i32>, i64, String)>)>);

    impl Sink for Read {
        fn start_morsel(&mut self, number: usize) {
            self.0.push((number, vec![]));
        }

        unsafe fn batch(&mut self, columns: &mut dyn Columns, rows: usize) -> Result<()> {
            let [small, large, texts] = [columns.all(0)?, columns.all(1)?, columns.all(2)?];
            unsafe {
                let is_there = |row: usize| small.valid.is_null() || *small.valid.add(row / 8) >> (row % 8) & 1 == 1;
                let (numbers, large, texts) = (from_raw_parts(small.values.cast::<i32>(), rows), from_raw_parts(large.values.cast::<i64>(), rows), from_raw_parts(texts.values.cast::<Bytes>(), rows));
                let of_batch = (0..rows).map(|row| (is_there(row).then(|| numbers[row]), large[row], String::from_utf8(texts[row].bytes().to_vec()).unwrap()));
                self.0.last_mut().unwrap().1.extend(of_batch);
            }
            Ok(())
        }
    }

    /// Several threads make a table from morsels of any size, with some of its chunks on disk. Then several of them read it more than once.
    #[test]
    fn rows_come_back_in_order() {
        let io = tokio::runtime::Builder::new_multi_thread().worker_threads(1).build().unwrap();
        for (from, most, largest, morsels) in [(0, usize::MAX, 60_000, 300), (0, usize::MAX, 4 << 20, 300), (100, 1 << 20, 60_000, 300), (100, usize::MAX, 60_000, 300), (0, usize::MAX, 60_000, 2)] {
            let (memory, cancel) = (QueryMemory::new(256 << 20), Cancel::new());
            let size = |morsel: usize| [1, 700, 5000, 64, 0][morsel * 7 % 5];
            let starts: Vec<usize> = (0..morsels).scan(0, |next, morsel| Some(std::mem::replace(next, *next + size(morsel)))).collect();
            let count: usize = (0..morsels).map(size).sum();
            let spill = Spill::new(Arc::new(Folder(std::env::temp_dir())), UseZstd::IfBusy, io.handle(), &memory, &cancel);
            let making = Making::new(vec![0, 1, 3], (TYPES.to_vec(), None), &memory, ResultOptions::default(), Some(OnDisk { spill, from, most, largest }));
            let next = AtomicUsize::new(0);
            let places = [(TYPES[0], 0, Some(1)), (TYPES[1], 2, None), (TYPES[3], 3, None)].map(|(ty, value, present)| OutputColumn { ty, value, present });
            std::thread::scope(|scope| (0..4).for_each(|_| drop(scope.spawn(|| {
                let mut writer = making.writer(Stop::new(&cancel), false);
                while let morsel = next.fetch_add(1, Relaxed) && morsel < morsels {
                    writer.start_part(morsel);
                    let rows: Vec<_> = (starts[morsel]..starts[morsel] + size(morsel)).map(row).collect();
                    for rows in rows.chunks(BATCH) {
                        let numbers: Vec<i64> = rows.iter().flat_map(|(small, large, text)| {
                            let text = Bytes::new(text.as_bytes());
                            [small.unwrap_or(7) as i64, small.is_some() as i64, *large, text.first as i64, text.rest as i64]
                        }).collect();
                        unsafe { writer.add(&numbers, 5, &places, false).unwrap() };
                    }
                    writer.end_part().unwrap();
                }
            }))));
            assert_eq!(making.len(), count);
            let (table, reservation) = making.table(&cancel).unwrap();
            assert_eq!(table.len(), count);
            let columns = [(0, ColumnType::Int32), (1, ColumnType::Int64), (3, ColumnType::Text)].map(|(number, ty)| PipelineColumn { number, ..PipelineColumn::plain(ty, number == 0) });
            for (enough, per_row) in [(None, 1), (None, 30), (Some(count / 3), 1)] {
                let (kernels, stop) = (TextKernels::new(&columns, &memory), Stop::new(&cancel));
                let morsels: Vec<_> = table.morsels(enough, per_row).collect();
                let from_disk = table.from_disk([0, 1, 3].into_iter(), &morsels, &memory, &stop);
                assert_eq!(from_disk.is_some(), from == 0 || most < usize::MAX, "whether something is on disk");
                let next = AtomicUsize::new(0);
                let mut read: Vec<_> = std::thread::scope(|scope| {
                    let threads: Vec<_> = (0..3).map(|_| scope.spawn(|| {
                        let mut read = Read::default();
                        while let Some(morsel) = morsels.get(next.fetch_add(1, Relaxed)) {
                            table.run(morsel.clone(), None, from_disk.as_ref(), &kernels, &mut read, &stop).unwrap();
                        }
                        read.0
                    })).collect();
                    threads.into_iter().flat_map(|thread| thread.join().unwrap()).collect()
                });
                read.sort_by_key(|(number, _)| *number);
                let rows: Vec<_> = read.into_iter().flat_map(|(_, rows)| rows).collect();
                assert_eq!(rows.len(), enough.unwrap_or(count));
                assert_eq!((0..rows.len()).find(|number| rows[*number] != row(*number)), None, "from {from}, chunks of {largest}");
            }
            drop((table, reservation));
            assert_eq!(memory.used() - memory.kept(), 0);
        }
    }
}
