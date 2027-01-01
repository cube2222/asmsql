//! Calculates window functions. The rows are sorted by their partition and then by the order, and after that, a few passes over neighboring rows
//! give the values of all functions, see [`Windows`].
//!
//! Every part is sorted by one thread, which goes right on with the partitions that are completely inside. Partitions that go over several parts
//! have to wait until all of these are sorted:
//!
//! ```text
//! part 1        part 2     part 3
//! a a b b c c | c c c c | c c d d e
//!     ↑                       ↑      right after sorting
//! ↑ ↑     ↑ ↑   ↑ ↑ ↑ ↑   ↑ ↑     ↑  once everything is sorted
//! ```
//!
//! If there are many rows in one of those, several threads take some of them each. First, each one only finds out how many groups its rows have, and
//! what they add up to. Then it's quick to go through these in order, and after that, every thread knows where its rows start.
//!
//! Rows with the same place in the order stay in the one that they came in, so the same query always has the same result.

mod ranges;

pub use ranges::windows_in_ranges;

use super::{
    Known, NO_SORT_STATE, Part, SortOptions, Sorted, Sorting, Task,
    by_hash::{Calculate, Calculated, in_parts},
    frame_values::{self, InFrame, Records},
    groups::Groups,
    if_apart,
    on_disk::{RangeWriter, SortOnDisk, parts_of},
    parts::split,
    run, tasks,
};
use crate::{
    Result,
    copy::RowWriter,
    kernels::compile,
    limit::{QueryMemory, Reservation},
    result::Piece,
    rows::{Chunk, Results},
    schedule::{Cancel, Stop, in_parallel},
    sink::{GroupKernel, NO_STATE},
    text::Texts,
};
use backend::Kernel;
use compiler::{
    AddedUp, GroupState, MOST_LEVELS, OfFrame, Order, Place, SEARCHED, SearchFn, SearchState, Searched, Slid, SlideFn, SlideState, SortState, Sorter, WindowFn, WindowKernel, WindowState,
    Windows, add_records, group_size, search, slide,
};
use std::{
    cmp::Reverse,
    ops::Range,
    ptr::{null, null_mut},
    slice::{from_raw_parts, from_raw_parts_mut},
    sync::{OnceLock, atomic::{AtomicUsize, Ordering::Relaxed}},
};

/// How many rows a thread works on at once, if they are in several partitions. Everything about them stays in the cache then.
const AT_ONCE: usize = 1 << 12;

/// Pieces of the table with fewer numbers are put together before they are sorted.
const SMALL_PIECE: usize = 1 << 12;

/// The largest size of a new chunk of the result, in numbers, unless a few rows need more.
const LARGEST_CHUNK: usize = 1 << 17;

/// All rows of the result, and where they are in there, in order. `pieces` says where the rows are in the chunks, in the order of the table. With `keep`, the chunks aren't gone once their rows are
/// sorted, because they also have the texts.
pub fn windows<'a>(calculation: &Calculation<'a, '_>, options: &SortOptions, (chunks, keep): (Vec<Chunk<'a>>, Option<&mut Vec<Chunk<'a>>>), pieces: Vec<Piece>, threads: usize, cancel: &Cancel) -> Result<(Vec<Chunk<'a>>, Vec<Piece>)> {
    let (shared, order) = (calculation.shared, calculation.partition.order);
    let words = order.words;
    let count = pieces.iter().map(|piece| piece.numbers.len()).sum::<usize>() / words;
    if count == 0 {
        return Ok((vec![], vec![]));
    }
    let small = joined(&chunks, &pieces, shared.memory)?;
    let pieces: Vec<&[i64]> = small.iter().flat_map(|piece| piece.numbers(&chunks).chunks(options.part_size.next_multiple_of(words))).collect();
    let is_sorted = order.key_bits == 0 && order.texts.is_empty();
    let known = if is_sorted { Some(vec![Known::Constant; pieces.len()]) } else { if_apart(&pieces, order, threads, cancel)? };
    let mut all;
    let mut to_sort: Vec<(Task, Option<&[i64]>)> = if let Some(known) = known {
        // They only have to be next to each other.
        all = Chunk::new(count * words, shared.memory)?;
        let parts = pieces.iter().zip(known).map(|(piece, known)| Part { size: piece.len(), known, place: Place::START }).collect();
        let place = unsafe { from_raw_parts_mut(all.numbers.as_mut_ptr(), count * words) };
        tasks(0, place, words, parts).zip(&pieces).map(|(task, piece)| (task, Some(*piece))).collect()
    } else {
        let parts;
        (all, parts) = split(&pieces, order, Place::START, options, shared.memory, threads, cancel)?;
        tasks(0, &mut all.numbers, words, parts).flat_map(|task| task.divide(options.part_size.next_multiple_of(words), words)).map(|task| (task, None)).collect()
    };
    let rows = Rows { first: to_sort[0].0.rows.as_mut_ptr(), words };
    to_sort.sort_by_key(|(task, _)| Reverse(task.rows.len()));
    let start = || Ok((Sorting::new(order, options, shared.memory), Worker::new(calculation), vec![]));
    let sorted = in_parallel(threads.min(to_sort.len()), to_sort.into_iter(), cancel, start, |(sorting, worker, edges), (task, source)| {
        if let Some(source) = source {
            task.rows.copy_from_slice(source);
        }
        let mut done = |start: usize, sorted: Sorted| {
            let count = put(sorted, rows.from(start), &mut worker.gathered);
            worker.part(start, rows.from(start), count, edges)
        };
        match task.known {
            Known::Constant | Known::Sorted => done(task.start, Sorted::Rows(task.rows)),
            Known::Nothing | Known::Reversed => sorting.run(task, &|_, _| true, &mut done),
        }
    })?;
    drop(small);
    match keep {
        Some(keep) => keep.extend(chunks),
        None => drop(chunks),
    }

    let mut made = Made::default();
    let mut edges: Vec<Range<usize>> = vec![];
    for (_, worker, more) in sorted {
        made.append(worker.made);
        edges.extend(more);
    }
    edges.sort_by_key(|edge| edge.start);
    let is_same = |a: &Range<usize>, b: &Range<usize>| a.end == b.start && calculation.partition.same(rows.row(a.end - 1), rows.row(b.start));
    let partitions = edges.chunk_by(is_same).map(|edges| edges[0].start..edges[edges.len() - 1].end).collect();
    calculation.whole_partitions(partitions, rows, options.part_size.div_ceil(words), threads, cancel, &mut made)?;
    Ok(made.in_order())
}

// ---- On disk ----

/// Window functions over [parts](super::by_hash) of the rows, each of which has whole partitions.
struct OfParts<'s, 'a> {
    calculation: Calculation<'a, 's>,
    options: &'s SortOptions,
    cancel: &'s Cancel,
    /// How many parts of the result were passed on so far.
    passed_on: AtomicUsize,
}

/// Rows of the result with their texts, or where they go instead.
struct Passing<'s, 'a> {
    rows: Vec<Chunk<'a>>,
    texts: Texts<'a>,
    to: Option<Box<dyn RowWriter + Send + 's>>,
}

impl<'s, 'a> Calculate<'a> for OfParts<'s, 'a> {
    type Thread = Passing<'s, 'a>;
    const ROWS: &str = "rows for window functions";
    const TOGETHER: &'static str = "of one partition";

    fn needs(&self, rows: usize, all: usize) -> usize {
        // A copy of them while they are sorted, and the result.
        all + rows + rows / self.calculation.partition.order.words * self.calculation.shared.query.width
    }

    fn thread(&self) -> Result<Passing<'s, 'a>> {
        let shared = self.calculation.shared;
        Ok(Passing { rows: vec![], texts: Texts::new(shared.memory), to: shared.windows_to.map(|to| to.writer(Stop::new(self.cancel), false)) })
    }

    fn calculate(&self, rows: Vec<Chunk<'a>>, threads: usize, cancel: &Cancel) -> Result<Calculated<'a>> {
        let pieces = rows.iter().enumerate().map(|(part, chunk)| Piece { part, numbers: 0..chunk.numbers.len() }).collect();
        let mut kept = vec![];
        let keep = (!self.calculation.partition.order.strings.is_empty()).then_some(&mut kept);
        // The order between partitions doesn't matter, and the rows of each one are next to each other.
        let (rows, _) = windows(&self.calculation, self.options, (rows, keep), pieces, threads, cancel)?;
        Ok(Calculated { rows, kept: (kept, vec![]) })
    }

    fn pass_on(&self, thread: &mut Passing<'s, 'a>, mut rows: Chunk<'a>) -> Result<()> {
        let (columns, width) = (&self.calculation.shared.query.columns, self.calculation.shared.query.width);
        if let Some(to) = &mut thread.to {
            to.start_part(self.passed_on.fetch_add(1, Relaxed));
            unsafe { to.add(&rows.numbers, width, columns, false)? };
            return to.end_part();
        }
        columns.iter().filter(|column| column.ty.is_text()).try_for_each(|column| unsafe { thread.texts.keep_all(&mut rows.numbers, width, column.value) })?;
        thread.rows.push(rows);
        Ok(())
    }
}

/// The result of all rows, in several parts, and their texts. It's empty if the rows [go somewhere else](Results::windows_to). Each thread's rows have to be in its writer.
pub fn windows_in_parts<'a>(calculation: Calculation<'a, '_>, on_disk: &SortOnDisk<'a>, writers: Vec<RangeWriter<'_, 'a>>, cancel: &Cancel) -> Result<(Vec<Vec<i64>>, Vec<Texts<'a>>)> {
    let Some((split, writers)) = parts_of(on_disk, writers) else { return Ok((vec![], vec![])) };
    let of = OfParts { calculation, options: &on_disk.rows.options.sort, cancel, passed_on: AtomicUsize::new(0) };
    let done = in_parts(&of, on_disk, split, writers, cancel)?;
    // Only now, because the result counts towards the limit while there are more parts.
    let (rows, texts): (Vec<Vec<Chunk>>, Vec<Texts>) = done.into_iter().map(|Passing { rows, texts, .. }| (rows, texts)).unzip();
    Ok((rows.into_iter().flatten().map(Chunk::into_numbers).collect(), texts))
}

// ---- Rows ----

/// Rows that are next to each other. They have numbers, starting with 0.
#[derive(Clone, Copy)]
struct Rows {
    first: *mut i64,
    words: usize,
}

// Threads only change different ones.
unsafe impl Send for Rows {}
unsafe impl Sync for Rows {}

impl Rows {
    fn from(self, row: usize) -> Rows {
        Rows { first: self.first.wrapping_add(row * self.words), ..self }
    }

    fn row(&self, row: usize) -> &[i64] {
        unsafe { from_raw_parts(self.from(row).first, self.words) }
    }
}

/// Some rows as they came in, or copies of them.
enum Joined<'a> {
    Direct(Piece),
    Copied(Chunk<'a>),
}

impl Joined<'_> {
    fn numbers<'c>(&'c self, chunks: &'c [Chunk]) -> &'c [i64] {
        match self {
            Joined::Direct(Piece { part, numbers }) => &chunks[*part].numbers[numbers.clone()],
            Joined::Copied(chunk) => &chunk.numbers,
        }
    }
}

/// Puts small pieces together. If few rows pass a filter, there can be very many of them.
fn joined<'a>(chunks: &[Chunk], pieces: &[Piece], memory: &'a QueryMemory) -> Result<Vec<Joined<'a>>> {
    let is_small = |piece: &Piece| piece.numbers.len() < SMALL_PIECE;
    let mut joined = vec![];
    for same in pieces.chunk_by(|a, b| is_small(a) && is_small(b)) {
        if let [only] = same {
            joined.push(Joined::Direct(only.clone()));
            continue;
        }
        let mut chunk = Chunk::new(same.iter().map(|piece| piece.numbers.len()).sum(), memory)?;
        same.iter().for_each(|Piece { part, numbers }| chunk.numbers.extend_from_slice(&chunks[*part].numbers[numbers.clone()]));
        joined.push(Joined::Copied(chunk));
    }
    Ok(joined)
}

/// Rows of the result, and the numbers of the first row that each piece is about.
#[derive(Default)]
struct Made<'a> {
    chunks: Vec<Chunk<'a>>,
    pieces: Vec<(usize, Piece)>,
}

impl<'a> Made<'a> {
    /// Where the next rows go, which need this many numbers at most.
    fn room(&mut self, numbers: usize, memory: &'a QueryMemory) -> Result<*mut i64> {
        if self.chunks.last().is_none_or(|chunk| chunk.room() < numbers) {
            let last = self.chunks.last().map_or(0, |chunk| chunk.numbers.capacity());
            self.chunks.push(Chunk::new(numbers.max((2 * last).min(LARGEST_CHUNK)), memory)?);
        }
        Ok(self.chunks.last_mut().expect("it was just added").numbers.spare_capacity_mut().as_mut_ptr().cast())
    }

    /// Adds the rows that were written there, given the end.
    fn add(&mut self, first_row: usize, end: *const i64) {
        let part = self.chunks.len() - 1;
        let numbers = &mut self.chunks[part].numbers;
        let start = numbers.len();
        unsafe { numbers.set_len(end.offset_from(numbers.as_ptr()) as usize) };
        if numbers.len() > start {
            self.pieces.push((first_row, Piece { part, numbers: start..numbers.len() }));
        }
    }

    fn append(&mut self, more: Made<'a>) {
        let before = self.chunks.len();
        self.pieces.extend(more.pieces.into_iter().map(|(row, piece)| (row, Piece { part: before + piece.part, ..piece })));
        self.chunks.extend(more.chunks);
    }

    fn in_order(mut self) -> (Vec<Chunk<'a>>, Vec<Piece>) {
        self.pieces.sort_unstable_by_key(|(row, _)| *row);
        (self.chunks, self.pieces.into_iter().map(|(_, piece)| piece).collect())
    }
}

// ---- Calculating ----

/// What's the same for all threads.
pub struct Calculation<'a, 'q> {
    shared: &'q Results<'a>,
    windows: &'q Windows,
    /// Tells whether two rows are in the same partition.
    partition: Groups<'q>,
    /// How many numbers a record has.
    fields: usize,
    find_groups: Kernel,
    /// Adds up records, and either puts the sum up to each of them in its place, or only returns the last one.
    add_up: OnceLock<Kernel>,
    total: OnceLock<Kernel>,
    records: Option<GroupKernel<'q>>,
    lists: Vec<GroupKernel<'q>>,
    searches: Vec<Searching<'q>>,
    slides: Vec<Sliding<'q>>,
    output: GroupKernel<'q>,
}

/// Finds ends of frames that depend on the values of the key. See [`Searched`].
struct Searching<'q> {
    rows: GroupKernel<'q>,
    /// How many numbers each of these rows has.
    words: usize,
    is_after: &'q [bool],
    search: Kernel,
}

impl Searching<'_> {
    /// An end that's found for a row among all of a partition, given their rows for the search.
    fn first_end(&self, all: *const i64, row: usize, end: usize) -> u64 {
        let word = |row: usize, word: usize| unsafe { *all.add(row * self.words + word) };
        let limit = word(row, SEARCHED + end);
        let (mut first, mut last) = (word(row, 1) as usize, word(row, 2) as usize);
        while first < last {
            let middle = first + (last - first) / 2;
            let key = word(middle, 0);
            if key < limit || self.is_after[end] && key == limit { first = middle + 1 } else { last = middle }
        }
        first as u64
    }
}

/// Finds something out about the frame of each row. See [`Slid`].
struct Sliding<'q> {
    /// One for each part of a frame.
    frames: Vec<GroupKernel<'q>>,
    records: GroupKernel<'q>,
    /// How many numbers a record has, and how many there are for a frame in the end.
    words: usize,
    size: usize,
    how: How<'q>,
}

enum How<'q> {
    Merging(Merging),
    /// It's about the values, see [`frame_values`].
    Values { of: &'q OfFrame, is_text: bool },
}

struct Merging {
    /// None of them starts again.
    fields: Vec<AddedUp>,
    slide: Kernel,
    /// What several records add up to.
    total: OnceLock<Kernel>,
}

/// Where groups start among some rows.
#[derive(Default)]
struct Found {
    /// See [`WindowState::flags`] and [`WindowState::groups`].
    flags: Vec<u8>,
    groups: Vec<Vec<u64>>,
    /// How many groups there are at each level.
    counts: [u64; MOST_LEVELS],
}

const NO_WINDOW_STATE: WindowState = WindowState {
    first: 0,
    flags: null_mut(),
    groups: [null_mut(); MOST_LEVELS],
    counts: [0; MOST_LEVELS],
    is_start: 0,
    before: null_mut(),
    records: null(),
    lists: null(),
    searched: null(),
    slid: null(),
};

/// Comes after the last row of a list.
const AFTER_ALL: u64 = i64::MAX as u64;

impl<'a, 'q> Calculation<'a, 'q> {
    pub fn new(shared: &'q Results<'a>, order: &'q Order, windows: &'q Windows) -> Self {
        let Windows { levels, records, fields, lists, searched, slid, .. } = windows;
        let find_groups = WindowKernel::FindGroups { words: order.words, levels: levels.clone(), texts: order.texts.iter().map(|text| text.at).collect() };
        Calculation {
            shared,
            windows,
            partition: Groups { order, bits: levels[0].bits, texts: levels[0].texts },
            fields: fields.len(),
            find_groups: compile(|| find_groups.generate()),
            add_up: OnceLock::new(),
            total: OnceLock::new(),
            records: records.as_ref().map(GroupKernel::new),
            lists: lists.iter().map(GroupKernel::new).collect(),
            searches: searched.iter().map(|Searched { rows, is_after }| {
                Searching { rows: GroupKernel::new(rows), words: SEARCHED + is_after.len(), is_after, search: compile(|| search(is_after)) }
            }).collect(),
            slides: slid.iter().map(|Slid { frames, records, of }| {
                let (words, how) = match of {
                    OfFrame::Merged(fields) => {
                        let added_up = fields.iter().map(|merge| AddedUp { merge: *merge, level: None }).collect();
                        (fields.len(), How::Merging(Merging { fields: added_up, slide: compile(|| slide(fields)), total: OnceLock::new() }))
                    }
                    OfFrame::Ranked(_) => (Records::size(false), How::Values { of, is_text: false }),
                    OfFrame::Different { is_text } => (Records::size(*is_text), How::Values { of, is_text: *is_text }),
                };
                Sliding { frames: frames.iter().map(GroupKernel::new).collect(), records: GroupKernel::new(records), words, size: of.size(), how }
            }).collect(),
            output: GroupKernel::new(&order.output),
        }
    }

    fn levels(&self) -> usize {
        self.windows.levels.len()
    }

    /// Finds the groups of some rows. The first one starts new groups if that's set, and is compared with the one before it otherwise. The numbers of
    /// groups start with 0 here.
    ///
    /// # Safety
    /// There has to be room for the flags of these rows.
    unsafe fn find_groups(&self, rows: Rows, range: Range<usize>, is_start: bool, flags: *mut u8, groups: &mut Vec<Vec<u64>>) -> [u64; MOST_LEVELS] {
        groups.resize_with(self.levels(), Vec::new);
        let mut state = WindowState { first: range.start as u64, flags, is_start: is_start as u64, ..NO_WINDOW_STATE };
        for (level, groups) in groups.iter_mut().enumerate() {
            groups.clear();
            // One more is written after each group, and the end comes last.
            groups.reserve((range.len() + 1) * group_size(level, self.levels()));
            state.groups[level] = groups.as_mut_ptr();
        }
        unsafe { self.find_groups.function::<WindowFn>()(rows.from(range.start).first, range.len(), &mut state) };
        for (level, groups) in groups.iter_mut().enumerate() {
            unsafe { groups.set_len(state.counts[level] as usize * group_size(level, self.levels())) };
        }
        state.counts
    }

    /// Makes the records of some rows.
    ///
    /// # Safety
    /// There has to be room for these.
    unsafe fn records(&self, rows: Rows, range: Range<usize>, output: *mut i64) -> Result<()> {
        let Some(kernel) = &self.records else { return Ok(()) };
        unsafe { make(kernel, rows, range, &NO_WINDOW_STATE, output) }
    }

    /// Adds up the records of some rows, starting with those that `before` has. In the end, that's what all of them add up to. `writes` says whether
    /// the records are replaced by the sums up to them.
    ///
    /// # Safety
    /// They have to be there, and so do the flags of all rows.
    unsafe fn add_up(&self, records: *mut i64, range: Range<usize>, flags: *mut u8, before: &mut [i64], writes: bool) {
        if before.is_empty() {
            return;
        }
        let kernel = if writes { &self.add_up } else { &self.total };
        let kernel = kernel.get_or_init(|| compile(|| WindowKernel::AddUp { fields: self.windows.fields.clone(), writes }.generate()));
        let mut state = WindowState { first: range.start as u64, flags, before: before.as_mut_ptr(), ..NO_WINDOW_STATE };
        unsafe { kernel.function::<WindowFn>()(records, range.len(), &mut state) };
    }

    /// Finds everything about the frames of some rows, before their results can be made. `known` is what's known about all rows, and for large
    /// partitions, `shared` has what other threads have found.
    fn frames(&self, rows: Rows, range: Range<usize>, known: &WindowState, shared: Option<&LargeFrames>, own: &mut Frames<'a>) -> Result<()> {
        let count = range.len();
        own.found.resize_with(self.searches.len(), Vec::new);
        for (number, (searching, found)) in self.searches.iter().zip(&mut own.found).enumerate() {
            let Searching { rows: kernel, words, is_after, search } = searching;
            let ends = is_after.len();
            let (first, starts): (*const i64, Vec<u64>) = if let Some(shared) = shared {
                let all = shared.searched[number].numbers.as_ptr();
                (all, (0..ends).map(|end| searching.first_end(all, range.start, end)).collect())
            } else {
                own.searched.clear();
                own.searched.reserve(count * words);
                unsafe { make(kernel, rows, range.clone(), known, own.searched.as_mut_ptr())? };
                (own.searched.as_ptr().wrapping_sub(range.start * words), vec![range.start as u64; ends])
            };
            found.clear();
            found.reserve(count * ends);
            let state = SearchState { rows: first, output: found.as_mut_ptr(), ends: starts.as_ptr() };
            unsafe {
                search.function::<SearchFn>()(first.wrapping_add(range.start * words), count, &state);
                found.set_len(count * ends);
            }
        }
        own.searched_at.clear();
        own.searched_at.extend(self.searches.iter().zip(&own.found).map(|(searching, found)| found.as_ptr().wrapping_sub(range.start * searching.is_after.len())));
        let known = WindowState { searched: own.searched_at.as_ptr(), ..known.clone() };

        own.slid.resize_with(self.slides.len(), Vec::new);
        own.in_frames.resize_with(self.slides.len(), || None);
        let mut slid = std::mem::take(&mut own.slid);
        for (number, (sliding, slid)) in self.slides.iter().zip(&mut slid).enumerate() {
            own.frames.resize_with(sliding.frames.len(), Vec::new);
            for (kernel, frames) in sliding.frames.iter().zip(&mut own.frames) {
                frames.clear();
                frames.reserve(count);
                unsafe {
                    make(kernel, rows, range.clone(), &known, frames.as_mut_ptr().cast())?;
                    frames.set_len(count);
                }
            }
            if shared.is_none() {
                own.records.clear();
                own.records.reserve(count * sliding.words);
                unsafe {
                    make(&sliding.records, rows, range.clone(), &NO_WINDOW_STATE, own.records.as_mut_ptr())?;
                    own.records.set_len(count * sliding.words);
                }
            }
            slid.clear();
            let shared = shared.map(|shared| (shared, &shared.slid[number]));
            match &sliding.how {
                How::Merging(merging) => merging.merge(range.clone(), shared.map(|(_, shared)| shared), own, self.shared.memory, slid)?,
                How::Values { of, is_text } => self.of_values(of, *is_text, number, range.start, shared, own, slid)?,
            }
        }
        own.slid = slid;
        own.slid_at.clear();
        own.slid_at.extend(self.slides.iter().zip(&own.slid).map(|(sliding, slid)| slid.as_ptr().wrapping_sub(range.start * sliding.size)));
        Ok(())
    }

    /// Finds out something about the values in the frames of some rows, starting with this one. `number` is that of the slide.
    #[allow(clippy::too_many_arguments)]
    fn of_values(&self, of: &OfFrame, is_text: bool, number: usize, start: usize, shared: Option<(&LargeFrames, &LargeSlide)>, own: &mut Frames<'a>, slid: &mut Vec<i64>) -> Result<()> {
        let memory = self.shared.memory;
        let Some((LargeFrames { start: partition, .. }, LargeSlide { known, .. })) = shared else {
            // All of their partitions are here, so rows are counted from the first one of these.
            own.frames.iter_mut().flatten().flatten().for_each(|row| *row -= start as u64);
            let known = frame_values::Known::new(of, Records { numbers: &own.records, is_text }, own.frames.len() > 1, None, memory)?;
            InFrame::new(of, &known, memory)?.go_on(&known, &own.frames, slid);
            return Ok(());
        };
        let known = known.as_ref().expect("it was prepared");
        // Threads usually get rows that come after those they had before. Then the frame only has to go on.
        let in_frame = &mut own.in_frames[number];
        if in_frame.as_ref().is_none_or(|(of, frame)| of != partition || !frame.is_before(&own.frames)) {
            // The old one goes first, because of its memory.
            *in_frame = None;
            *in_frame = Some((*partition, InFrame::new(of, known, memory)?));
        }
        let (_, in_frame) = in_frame.as_mut().expect("it was just made");
        in_frame.go_on(known, &own.frames, slid);
        Ok(())
    }

    /// The rows for each list, without an end.
    fn lists(&self, rows: Rows, range: Range<usize>, lists: &mut Vec<Vec<u64>>) -> Result<()> {
        lists.resize_with(self.lists.len(), Vec::new);
        let windows = WindowState { first: range.start as u64, ..NO_WINDOW_STATE };
        for (kernel, list) in self.lists.iter().zip(lists) {
            list.clear();
            list.reserve(range.len() + 1);
            let mut state = GroupState { output: list.as_mut_ptr().cast(), windows: &windows, ..NO_STATE };
            unsafe {
                kernel.run(rows.from(range.start).first.cast(), range.len(), &mut state)?;
                list.set_len(state.output.offset_from(list.as_ptr().cast()) as usize);
            }
        }
        Ok(())
    }

    /// Makes the rows of the result, once everything that they need is known.
    #[allow(clippy::too_many_arguments)]
    fn output(&self, start: usize, rows: Rows, range: Range<usize>, known: WindowState, lists: &[Vec<u64>], shared: Option<&LargeFrames>, own: &mut Frames<'a>, made: &mut Made<'a>) -> Result<()> {
        self.frames(rows, range.clone(), &known, shared, own)?;
        let output = made.room(range.len() * self.shared.query.width, self.shared.memory)?;
        let lists: Vec<*const u64> = lists.iter().map(|list| list.as_ptr()).collect();
        let windows = WindowState { first: range.start as u64, lists: lists.as_ptr(), searched: own.searched_at.as_ptr(), slid: own.slid_at.as_ptr(), ..known };
        let mut state = GroupState { output, windows: &windows, ..NO_STATE };
        unsafe { self.output.run(rows.from(range.start).first.cast(), range.len(), &mut state)? };
        made.add(start + range.start, state.output);
        Ok(())
    }

    /// Partitions that go over several parts, or that could have. Large ones are split between threads.
    fn whole_partitions(&self, partitions: Vec<Range<usize>>, rows: Rows, at_once: usize, threads: usize, cancel: &Cancel, made: &mut Made<'a>) -> Result<()> {
        // Every block belongs to a single thread.
        let at_once = if self.slides.is_empty() { at_once } else { at_once.next_multiple_of(BLOCK) };
        let mut large = vec![];
        let mut steps: Vec<Step> = vec![];
        for partition in partitions {
            if partition.len() <= at_once {
                steps.push(Step::Small(partition));
                continue;
            }
            let ranges = (0..partition.len()).step_by(at_once).map(|start| start..partition.len().min(start + at_once));
            steps.extend(ranges.map(|range| Step::Large(large.len(), range)));
            large.push(Large::new(self, partition)?);
        }
        let start = || Ok((Worker::new(self), vec![]));
        let done = in_parallel(threads.min(steps.len()), steps.into_iter(), cancel, start, |(worker, segments), step| match step {
            Step::Small(partition) => worker.partition(partition.start, rows.from(partition.start), partition.len()),
            Step::Large(number, range) => {
                segments.push((number, large[number].start_segment(self, rows, range)?));
                Ok(())
            }
        })?;
        let mut segments: Vec<(usize, Segment)> = vec![];
        for (worker, more) in done {
            made.append(worker.made);
            segments.extend(more);
        }
        if segments.is_empty() {
            return Ok(());
        }
        segments.sort_by_key(|(number, segment)| (*number, segment.rows.start));
        for (number, segment) in &mut segments {
            large[*number].add_segment(self, segment);
        }
        large.iter_mut().try_for_each(|large| large.finish(self, threads, cancel))?;
        // What the records add up to is needed for all rows before the first one of them is done.
        let segments = &segments;
        in_parallel(threads.min(segments.len()), segments.iter(), cancel, || Ok(()), |(), (number, segment)| large[*number].prepare(self, rows, segment))?;
        let done = in_parallel(threads.min(segments.len()), segments.iter(), cancel, || Ok((Frames::default(), Made::default())), |(own, made), (number, segment)| {
            large[*number].output(self, rows, segment, own, made)
        })?;
        done.into_iter().for_each(|(_, more)| made.append(more));
        Ok(())
    }
}

/// Runs a pipeline that makes numbers for some rows.
///
/// # Safety
/// There has to be room for these.
unsafe fn make(kernel: &GroupKernel, rows: Rows, range: Range<usize>, known: &WindowState, output: *mut i64) -> Result<()> {
    let windows = WindowState { first: range.start as u64, ..known.clone() };
    unsafe { kernel.run(rows.from(range.start).first.cast(), range.len(), &mut GroupState { output, windows: &windows, ..NO_STATE }) }
}

/// What a thread needs for the frames of the rows that it's working on.
#[derive(Default)]
struct Frames<'a> {
    /// The rows for a search, and for each search what was found.
    searched: Vec<i64>,
    found: Vec<Vec<u64>>,
    searched_at: Vec<*const u64>,
    /// For each part of a frame, the numbers of its first row, and the one after the last. What's known about each row, and what's found for the frames.
    frames: Vec<Vec<[u64; 2]>>,
    records: Vec<i64>,
    slid: Vec<Vec<i64>>,
    slid_at: Vec<*const i64>,
    /// The values in the last frame of a large partition, and where that starts.
    in_frames: Vec<Option<(usize, InFrame<'a>)>>,
    /// See [`SlideState::before`].
    before: Option<Chunk<'a>>,
}

// The pointers are to memory that it owns.
unsafe impl Send for Frames<'_> {}

/// What a thread does next.
enum Step {
    /// All of a partition.
    Small(Range<usize>),
    /// Some rows of a large one.
    Large(usize, Range<usize>),
}

/// What a thread has for the rows that it's working on.
struct Worker<'a, 'q, 'c> {
    calculation: &'c Calculation<'a, 'q>,
    found: Found,
    /// Starts with a record that only has zeros.
    records: Vec<i64>,
    lists: Vec<Vec<u64>>,
    frames: Frames<'a>,
    /// Rows in the right order, before they can go to their place.
    gathered: Vec<i64>,
    made: Made<'a>,
}

impl<'a, 'q, 'c> Worker<'a, 'q, 'c> {
    fn new(calculation: &'c Calculation<'a, 'q>) -> Self {
        Worker { calculation, found: Found::default(), records: vec![], lists: vec![], frames: Frames::default(), gathered: vec![], made: Made::default() }
    }

    fn find_groups(&mut self, rows: Rows, count: usize) {
        let Found { flags, groups, counts } = &mut self.found;
        flags.clear();
        flags.reserve(count);
        *counts = unsafe { self.calculation.find_groups(rows, 0..count, true, flags.as_mut_ptr(), groups) };
        end_groups(groups, *counts, count);
    }

    /// The partitions that are completely inside of these rows. The first and the last one may not be, so they are added to the edges.
    fn part(&mut self, start: usize, rows: Rows, count: usize, edges: &mut Vec<Range<usize>>) -> Result<()> {
        let is_same = |a: usize, b: usize| self.calculation.partition.same(rows.row(a), rows.row(b));
        let first = first_different(count, |row| is_same(0, row));
        edges.push(start..start + first);
        if first == count {
            return Ok(());
        }
        let last = count - first_different(count - first, |row| is_same(count - 1, count - 1 - row));
        edges.push(start + last..start + count);
        if first == last {
            return Ok(());
        }
        let (start, rows) = (start + first, rows.from(first));
        self.find_groups(rows, last - first);
        let size = group_size(0, self.calculation.levels());
        let partitions = self.found.counts[0] as usize;
        let first_row = |found: &Found, partition: usize| found.groups[0][partition * size] as usize;
        let mut next = 0;
        while next < partitions {
            let most = first_row(&self.found, next) + AT_ONCE;
            // At least one of them.
            let more = first_different(partitions - next, |more| first_row(&self.found, next + more + 1) <= most);
            self.output(start, rows, next..next + more)?;
            next += more;
        }
        Ok(())
    }

    /// The same for the rows of a single partition.
    fn partition(&mut self, start: usize, rows: Rows, count: usize) -> Result<()> {
        self.find_groups(rows, count);
        self.output(start, rows, 0..1)
    }

    fn output(&mut self, start: usize, rows: Rows, partitions: Range<usize>) -> Result<()> {
        let Worker { calculation, found, records, lists, frames, made, .. } = self;
        let (levels, fields) = (calculation.levels(), calculation.fields);
        let partition = |number: usize| &found.groups[0][number * levels..][..levels];
        let range = partition(partitions.start)[0] as usize..partition(partitions.end)[0] as usize;
        let mut counts = [0; MOST_LEVELS];
        counts[0] = partitions.start as u64;
        counts[1..levels].copy_from_slice(&partition(partitions.start)[1..]);

        records.clear();
        records.reserve((range.len() + 1) * fields);
        records.resize(fields, 0);
        let first = unsafe { records.as_mut_ptr().add(fields) };
        let flags = found.flags.as_ptr().cast_mut();
        unsafe {
            calculation.records(rows, range.clone(), first)?;
            calculation.add_up(first, range.clone(), flags, &mut vec![0; fields], true);
        }
        calculation.lists(rows, range.clone(), lists)?;
        lists.iter_mut().for_each(|list| list.push(AFTER_ALL));
        let known = found.state(counts, first.wrapping_sub(range.start * fields));
        calculation.output(start, rows, range, known, lists, None, frames, made)
    }
}

/// Moves sorted rows to where they stay, unless they are there already. Returns how many there are. `gathered` is room for them before that.
fn put(sorted: Sorted, place: Rows, gathered: &mut Vec<i64>) -> usize {
    let words = place.words;
    let sorted = match sorted {
        Sorted::Rows(rows) => rows,
        Sorted::Pairs(pairs) => {
            let numbers = pairs.len() / 2 * words;
            gathered.clear();
            gathered.reserve(numbers);
            let mut state = SortState { output: gathered.as_mut_ptr().cast(), ..NO_SORT_STATE };
            unsafe {
                run(Sorter::Gather { words }, pairs, 2, &mut state);
                gathered.set_len(numbers);
            }
            gathered
        }
    };
    if sorted.as_ptr() != place.first {
        unsafe { place.first.copy_from_nonoverlapping(sorted.as_ptr(), sorted.len()) };
    }
    sorted.len() / words
}

impl Found {
    /// What pipelines need to know about rows. `counts` are the groups that start before them.
    fn state(&self, counts: [u64; MOST_LEVELS], records: *const i64) -> WindowState {
        let mut groups = [null_mut(); MOST_LEVELS];
        groups.iter_mut().zip(&self.groups).for_each(|(pointer, groups)| *pointer = groups.as_ptr().cast_mut());
        WindowState { flags: self.flags.as_ptr().cast_mut(), groups, counts, records, ..NO_WINDOW_STATE }
    }
}

/// Adds the group that would start after the last row.
fn end_groups(groups: &mut [Vec<u64>], counts: [u64; MOST_LEVELS], rows: usize) {
    let levels = groups.len();
    for (level, groups) in groups.iter_mut().enumerate() {
        groups.push(rows as u64);
        groups.extend(&counts[level + 1..levels]);
    }
}

/// How many of the first ones are the same, if all after these are different. Looks further and further away, so it's quick for a few as well as for
/// many. The first one is always the same.
fn first_different(count: usize, is_same: impl Fn(usize) -> bool) -> usize {
    let (mut same, mut step) = (0, 1);
    while same + step < count && is_same(same + step) {
        (same, step) = (same + step, step * 2);
    }
    let mut different = count.min(same + step);
    while same + 1 < different {
        let middle = same + (different - same) / 2;
        if is_same(middle) { same = middle } else { different = middle }
    }
    different
}

// ---- Partitions for several threads ----

/// A partition with so many rows that several threads work on it.
struct Large<'a> {
    rows: Range<usize>,
    found: Found,
    /// Like in [`Worker`].
    records: Chunk<'a>,
    lists: Vec<Vec<u64>>,
    /// What all records so far add up to.
    sums: Vec<i64>,
    frames: LargeFrames<'a>,
    _reservation: Reservation<'a>,
}

/// How many rows have a common sum, so that finding out what many of them add up to doesn't take long.
const BLOCK: usize = 128;

/// What threads share for the frames of a large partition.
struct LargeFrames<'a> {
    /// The first row of the partition.
    start: usize,
    /// For each search, its rows.
    searched: Vec<Chunk<'a>>,
    slid: Vec<LargeSlide<'a>>,
}

struct LargeSlide<'a> {
    records: Chunk<'a>,
    /// First what each block of records adds up to, and then what each two of those before do, until there's only one left.
    blocks: Vec<Vec<i64>>,
    /// If it's about the values. Then the records aren't needed anymore.
    known: Option<frame_values::Known<'a>>,
}

impl LargeSlide<'_> {
    /// Adds the records of some rows to others.
    fn add_up(&self, merging: &Merging, rows: Range<usize>, sums: &mut [i64]) {
        let size = sums.len();
        let blocks = rows.start.div_ceil(BLOCK)..rows.end / BLOCK;
        if blocks.is_empty() {
            return merging.add_up(self.records.numbers.as_ptr(), rows, sums);
        }
        merging.add_up(self.records.numbers.as_ptr(), rows.start..blocks.start * BLOCK, sums);
        merging.add_up(self.records.numbers.as_ptr(), blocks.end * BLOCK..rows.end, sums);
        let Range { mut start, mut end } = blocks;
        for level in &self.blocks {
            let mut add = |block: usize| add_records(&merging.fields, |_| false, sums, &level[block * size..][..size]);
            if start % 2 == 1 && start < end {
                add(start);
                start += 1;
            }
            if end % 2 == 1 && start < end {
                end -= 1;
                add(end);
            }
            if start == end {
                break;
            }
            (start, end) = (start / 2, end / 2);
        }
    }

    /// Once all blocks are there.
    fn finish(&mut self, fields: &[AddedUp]) {
        let size = fields.len();
        while let Some(last) = self.blocks.last()
            && last.len() > size
        {
            let next = last.chunks(2 * size).flat_map(|pair| {
                let mut sums = pair[..size].to_vec();
                if pair.len() > size {
                    add_records(fields, |_| false, &mut sums, &pair[size..]);
                }
                sums
            });
            let next = next.collect();
            self.blocks.push(next);
        }
    }
}

impl Merging {
    /// Merges the records for the frames of some rows, which are in `own`.
    fn merge<'a>(&self, range: Range<usize>, shared: Option<&LargeSlide>, own: &mut Frames<'a>, memory: &'a QueryMemory, merged: &mut Vec<i64>) -> Result<()> {
        let (count, size) = (range.len(), self.fields.len());
        let records = shared.map_or_else(|| own.records.as_ptr().wrapping_sub(range.start * size), |shared| shared.records.numbers.as_ptr());
        for frames in &own.frames {
            let ([start, end], [last_start, last_end]) = (frames[0], frames[count - 1]);
            let pivot = start.max(end);
            let mut sums = vec![0; size];
            // If several threads work on the partition, each one could otherwise start by adding up nearly all of it.
            let middle = shared.map_or(pivot, |shared| {
                let middle = last_start.min(pivot);
                shared.add_up(self, middle as usize..pivot as usize, &mut sums);
                middle
            });
            let room = (middle - start).max(last_start.max(last_end).saturating_sub(pivot)) as usize + 1;
            if own.before.as_ref().is_none_or(|before| before.room() < room * size) {
                own.before = Some(Chunk::new(room * size, memory)?);
            }
            let before = own.before.as_mut().expect("it was just made").numbers.as_mut_ptr();
            merged.reserve(count * size);
            let state = SlideState { records, output: merged.spare_capacity_mut().as_mut_ptr().cast(), before, middle: [middle, pivot], sums: sums.as_ptr() };
            unsafe {
                self.slide.function::<SlideFn>()(frames.as_ptr(), count, &state);
                merged.set_len(merged.len() + count * size);
            }
        }
        // It's rare that there are several parts.
        let (first, others) = merged.split_at_mut(count * size);
        for part in others.chunks_exact(count * size) {
            first.chunks_exact_mut(size).zip(part.chunks_exact(size)).for_each(|(sums, record)| add_records(&self.fields, |_| false, sums, record));
        }
        merged.truncate(count * size);
        Ok(())
    }

    /// Adds the records of some rows to others.
    fn add_up(&self, records: *const i64, rows: Range<usize>, sums: &mut [i64]) {
        let kernel = self.total.get_or_init(|| compile(|| WindowKernel::AddUp { fields: self.fields.clone(), writes: false }.generate()));
        let mut state = WindowState { before: sums.as_mut_ptr(), ..NO_WINDOW_STATE };
        unsafe { kernel.function::<WindowFn>()(records.add(rows.start * self.fields.len()).cast_mut(), rows.len(), &mut state) };
    }
}

/// Some of its rows.
struct Segment {
    rows: Range<usize>,
    /// Without numbers for what's before them.
    groups: Vec<Vec<u64>>,
    counts: [u64; MOST_LEVELS],
    lists: Vec<Vec<u64>>,
    /// First what its own records add up to, and then what those before it do.
    sums: Vec<i64>,
    /// For each frame that records are merged for, what each block adds up to.
    blocks: Vec<Vec<i64>>,
}

impl<'a> Large<'a> {
    fn new(calculation: &Calculation<'a, '_>, rows: Range<usize>) -> Result<Self> {
        let (count, memory) = (rows.len(), calculation.shared.memory);
        let mut records = Chunk::new((count + 1) * calculation.fields, memory)?;
        records.numbers.resize(calculation.fields, 0);
        let found = Found { flags: Vec::with_capacity(count), groups: vec![vec![]; calculation.levels()], counts: [0; MOST_LEVELS] };
        let frames = LargeFrames {
            start: rows.start,
            searched: calculation.searches.iter().map(|search| Chunk::new(count * search.words, memory)).collect::<Result<_>>()?,
            slid: calculation.slides.iter().map(|slide| Ok(LargeSlide { records: Chunk::new(count * slide.words, memory)?, blocks: vec![vec![]], known: None })).collect::<Result<_>>()?,
        };
        Ok(Large { rows, found, records, lists: vec![vec![]; calculation.lists.len()], sums: vec![0; calculation.fields], frames, _reservation: memory.reserve(count)? })
    }

    /// The record of a row, which only one thread uses at a time.
    fn record(&self, row: usize) -> *mut i64 {
        let fields = self.sums.len();
        self.records.numbers.as_ptr().cast_mut().wrapping_add((row + 1) * fields)
    }

    fn flags(&self) -> *mut u8 {
        self.found.flags.as_ptr().cast_mut()
    }

    /// Finds out what the rows are like on their own.
    fn start_segment(&self, calculation: &Calculation<'a, '_>, rows: Rows, range: Range<usize>) -> Result<Segment> {
        let rows = rows.from(self.rows.start);
        let (mut groups, mut lists, mut sums) = (vec![], vec![], vec![0; calculation.fields]);
        let counts = unsafe { calculation.find_groups(rows, range.clone(), range.start == 0, self.flags(), &mut groups) };
        groups.iter_mut().for_each(Vec::shrink_to_fit);
        unsafe {
            calculation.records(rows, range.clone(), self.record(range.start))?;
            calculation.add_up(self.record(range.start), range.clone(), self.flags(), &mut sums, false);
        }
        calculation.lists(rows, range.clone(), &mut lists)?;
        let mut blocks = vec![];
        for (slide, of_all) in calculation.slides.iter().zip(&self.frames.slid) {
            let size = slide.words;
            let records = of_all.records.numbers.as_ptr();
            unsafe { make(&slide.records, rows, range.clone(), &NO_WINDOW_STATE, records.cast_mut().add(range.start * size))? };
            let How::Merging(merging) = &slide.how else {
                blocks.push(vec![]);
                continue;
            };
            blocks.push(range.clone().step_by(BLOCK).flat_map(|start| {
                let mut sums = vec![0; size];
                merging.add_up(records, start..range.end.min(start + BLOCK), &mut sums);
                sums
            }).collect());
        }
        Ok(Segment { rows: range, groups, counts, lists, sums, blocks })
    }

    /// The groups at later levels have other numbers among all rows than in the segment, if there are so many before.
    fn count_from(groups: &mut [Vec<u64>], before: &[u64; MOST_LEVELS]) {
        let levels = groups.len();
        for (level, groups) in groups.iter_mut().enumerate().filter(|(level, _)| group_size(*level, levels) > 1) {
            groups.chunks_exact_mut(group_size(level, levels)).for_each(|group| group[1..].iter_mut().zip(&before[level + 1..]).for_each(|(number, before)| *number += before));
        }
    }

    /// Finds out what's before the rows. The segments come in order.
    fn add_segment(&mut self, calculation: &Calculation, segment: &mut Segment) {
        Large::count_from(&mut segment.groups, &self.found.counts);
        self.found.groups.iter_mut().zip(&mut segment.groups).for_each(|(all, groups)| all.append(groups));
        let own = segment.counts;
        segment.counts = self.found.counts;
        self.found.counts.iter_mut().zip(own).for_each(|(all, own)| *all += own);
        self.lists.iter_mut().zip(&mut segment.lists).for_each(|(all, list)| all.append(list));
        self.frames.slid.iter_mut().zip(&mut segment.blocks).for_each(|(all, blocks)| all.blocks[0].append(blocks));
        let before = self.sums.clone();
        // The partition only starts once, and nothing comes before that.
        add_records(&calculation.windows.fields, |_| false, &mut self.sums, &segment.sums);
        segment.sums = before;
    }

    /// Once all segments are there.
    fn finish(&mut self, calculation: &Calculation<'a, '_>, threads: usize, cancel: &Cancel) -> Result<()> {
        let rows = self.rows.len();
        end_groups(&mut self.found.groups, self.found.counts, rows);
        self.lists.iter_mut().for_each(|list| list.push(AFTER_ALL));
        for (slid, sliding) in self.frames.slid.iter_mut().zip(&calculation.slides) {
            match &sliding.how {
                How::Merging(merging) => slid.finish(&merging.fields),
                How::Values { of, is_text } => {
                    let memory = calculation.shared.memory;
                    let mut records = std::mem::replace(&mut slid.records, Chunk::new(0, memory)?);
                    unsafe { records.numbers.set_len(rows * sliding.words) };
                    slid.known = Some(frame_values::Known::new(of, Records { numbers: &records.numbers, is_text: *is_text }, sliding.frames.len() > 1, Some((threads, cancel)), memory)?);
                }
            }
        }
        Ok(())
    }

    fn state(&self, segment: &Segment) -> WindowState {
        self.found.state(segment.counts, self.record(0))
    }

    /// Everything that's needed for all rows before the first one of them is done.
    fn prepare(&self, calculation: &Calculation<'a, '_>, rows: Rows, segment: &Segment) -> Result<()> {
        unsafe { calculation.add_up(self.record(segment.rows.start), segment.rows.clone(), self.flags(), &mut segment.sums.clone(), true) };
        for (search, all) in calculation.searches.iter().zip(&self.frames.searched) {
            let output = all.numbers.as_ptr().cast_mut().wrapping_add(segment.rows.start * search.words);
            unsafe { make(&search.rows, rows.from(self.rows.start), segment.rows.clone(), &self.state(segment), output)? };
        }
        Ok(())
    }

    fn output(&self, calculation: &Calculation<'a, '_>, rows: Rows, segment: &Segment, own: &mut Frames<'a>, made: &mut Made<'a>) -> Result<()> {
        calculation.output(self.rows.start, rows.from(self.rows.start), segment.rows.clone(), self.state(segment), &self.lists, Some(&self.frames), own, made)
    }
}
