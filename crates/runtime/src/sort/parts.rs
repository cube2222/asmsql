//! Moves rows to parts that can be sorted on their own. A sample of the rows gives the splitters between them.

use super::{Known, NO_SORT_STATE, SortOptions, in_parallel, part::Sorting, run};
use crate::{Result, limit::QueryMemory, rows::Chunk, schedule::Cancel};
use compiler::{KNOWN_TEXTS, KnownText, Order, Place, SortState, Sorter, SplitTree, logarithm};
use std::{ops::Range, ptr::null_mut, sync::Mutex};

/// Rows that can be sorted on their own.
#[derive(Clone, Copy)]
pub struct Part {
    /// In numbers.
    pub size: usize,
    pub known: Known,
    /// See [`Task::place`](super::Task::place).
    pub place: Place,
}

/// Moves all rows into one chunk, and returns the parts that it consists of, in order. All rows are the same before `place`.
pub fn split<'a>(
    pieces: &[&[i64]],
    order: &Order,
    place: Place,
    options: &SortOptions,
    memory: &'a QueryMemory,
    threads: usize,
    cancel: &Cancel,
) -> Result<(Chunk<'a>, Vec<Part>)> {
    let words = order.words;
    let numbers: usize = pieces.iter().map(|piece| piece.len()).sum();
    let mut all = Chunk::new(numbers, memory)?;
    if numbers <= options.part_size {
        pieces.iter().for_each(|piece| all.numbers.extend(*piece));
        return Ok((all, vec![Part { size: numbers, known: Known::Nothing, place }]));
    }
    let count = numbers.div_ceil(options.part_size);
    let splitters = if order.texts.is_empty() { Splitters::new(pieces, order, count) } else { Splitters::with_texts(pieces, order, place, options, memory, count) };
    // Each row gets the number of its part, and each piece counts its rows for every part and has a place there. If rows are a
    // single word, that's a quarter of what they take.
    let own = numbers / words * size_of::<u16>() + pieces.len() * splitters.parts.len() * (2 * size_of::<u32>() + size_of::<usize>());
    let _reservation = memory.reserve(own)?;
    let assigned: Vec<Mutex<Option<Assigned>>> = pieces.iter().map(|_| Mutex::new(None)).collect();
    in_parallel(threads, pieces.iter().zip(&assigned), cancel, || Ok(()), |(), (piece, assigned)| {
        *assigned.lock().unwrap() = Some(Assigned::new(piece, words, &splitters));
        Ok(())
    })?;
    let assigned: Vec<Assigned> = assigned.into_iter().map(|a| a.into_inner().unwrap().expect("all tasks are done")).collect();
    let (places, ranges) = places(&assigned, words);
    let output = Shared(all.numbers.as_mut_ptr());
    let tasks = pieces.iter().zip(assigned).zip(places);
    in_parallel(threads, tasks, cancel, || Ok(()), |(), ((piece, mut assigned), places)| {
        unsafe { assigned.distribute(piece, words, places.iter().map(|place| output.pointer().add(*place).cast()).collect()) };
        Ok(())
    })?;
    unsafe { all.numbers.set_len(numbers) };
    let parts = ranges.into_iter().zip(splitters.parts).map(|(range, place)| {
        let known = if place.is_none() { Known::Constant } else { Known::Nothing };
        Part { size: range.len(), known, place: place.unwrap_or(Place::START) }
    });
    Ok((all, parts.collect()))
}

/// Several threads write to different parts of what it points to.
struct Shared(*mut i64);

unsafe impl Sync for Shared {}

impl Shared {
    fn pointer(&self) -> *mut i64 {
        self.0
    }
}

/// Cuts the range of all rows into parts.
pub struct Splitters {
    /// For each part, where its rows aren't the same anymore, or `None` if all of them have the same key.
    pub parts: Vec<Option<Place>>,
    search: Search,
}

/// How to find the part of a row. See [`SortState`] for what this needs.
enum Search {
    /// If there's only one part.
    Nothing,
    /// Works for all splitters. The number of parts is 2 to the power of `levels`. `compared` is how many words of a row are
    /// compared with them.
    Tree { compared: usize, levels: usize, tree: Vec<u64> },
    /// Looks at the first bits of a row, which is faster if no range of rows has more than a few splitters.
    Direct { splitters: usize, logarithmic: bool, before: Vec<u64>, ranges: Vec<u16>, base: u64, shift: usize },
    /// Also compares strings. `first` is where the one of the first word starts, and `repeats` whether the same ones come
    /// again.
    Texts { first: Option<usize>, repeats: bool, tree: SplitTree },
}

/// With more parts, there are too many places to write to at once.
const MOST_LEVELS: usize = 10;
/// How many rows to look at for each part.
pub const SAMPLES: usize = 16;
/// How many bits of a row to look at, and the most splitters to compare with after that.
const RANGE_BITS: usize = 13;
const MOST_IN_RANGE: usize = 5;

impl Splitters {
    /// For rows without any key. All of them are in the only part.
    pub fn none() -> Self {
        Splitters { parts: vec![None], search: Search::Nothing }
    }

    /// For about this many parts of similar size.
    pub fn new(pieces: &[&[i64]], order: &Order, parts: usize) -> Self {
        let words = order.words;
        let levels = (parts.next_power_of_two().ilog2() as usize).clamp(1, MOST_LEVELS);
        let first_words = |row: &[i64]| (row[0] as u64 as u128) << 64 | row.get(1).map_or(0, |word| *word as u64 as u128);
        let mut samples: Vec<u128> = sample(pieces, words, SAMPLES << levels).into_iter().map(first_words).collect();
        samples.sort_unstable();
        // The order of rows with the same key doesn't matter. So if there are many of them, they get a part of
        // their own, which doesn't have to be sorted.
        let unit = 1 << 128usize.saturating_sub(order.key_bits);
        // The first two words of rows, or 0 in place of the second one, without any bits after the key.
        let mut all: Vec<u128> = vec![];
        for part in 1..1 << levels {
            let key = samples[part * SAMPLES] & !(unit - 1);
            let last = all.last().copied().unwrap_or(0);
            let splitter = if key > last { key } else { key.saturating_add(unit) };
            if splitter > last {
                all.push(splitter);
            }
        }
        // The first word is enough if it tells all parts apart.
        let compared = if all.windows(2).all(|pair| pair[0] >> 64 < pair[1] >> 64) { 1 } else { words.min(2) };
        let direct = || if compared == 1 { Search::direct(&all, false).or_else(|| Search::direct(&all, true)) } else { None };
        let search = direct().unwrap_or_else(|| {
            // A tree has a fixed size, so the last parts may stay empty.
            all.resize((1 << levels) - 1, *all.last().expect("the first splitter is larger than 0"));
            let mut tree = vec![0; compared << levels];
            plant(&all, 1, compared, &mut tree);
            Search::Tree { compared, levels, tree }
        });
        let is_constant = |part: usize| {
            let first = if part == 0 { 0 } else { all[part - 1] };
            order.key_bits <= compared * 64 && all.get(part).is_some_and(|end| end - first == unit)
        };
        Splitters { parts: (0..=all.len()).map(|part| (!is_constant(part)).then_some(Place::START)).collect(), search }
    }

    /// The same if some keys are strings. They have to exist for as long as the splitters are used.
    pub fn with_texts(pieces: &[&[i64]], order: &Order, place: Place, options: &SortOptions, memory: &QueryMemory, parts: usize) -> Self {
        let parts = parts.next_power_of_two().clamp(2, 1 << MOST_LEVELS);
        let samples = Sorting::new(order, options, memory).sorted(&sample(pieces, order.words, SAMPLES * parts), place);
        // If all rows have the same first string, it doesn't matter anymore.
        let first = order.first_text().filter(|_| matches!(place, Place::START | Place::Text { number: 0, .. })).map(|text| text.at);
        // Longer strings have different addresses.
        let is_same = |pair: &&[&[i64]], at: usize| pair[0][0] == pair[1][0] && pair[0][at..at + 2] == pair[1][at..at + 2];
        let repeats = first.is_some_and(|at| samples.windows(2).filter(|pair| is_same(pair, at)).count() * 2 > samples.len());
        let splitters: Vec<&[i64]> = samples.into_iter().skip(SAMPLES).step_by(SAMPLES).collect();
        let tree = unsafe { SplitTree::new(order, place, &splitters) };
        Splitters { parts: tree.parts.clone(), search: Search::Texts { first, repeats, tree } }
    }
}

impl Search {
    /// Only if the first words of the splitters are spread evenly enough.
    fn direct(all: &[u128], logarithmic: bool) -> Option<Search> {
        // The largest row before each splitter.
        let before: Vec<u64> = all.iter().map(|splitter| ((splitter >> 64) as u64).checked_sub(1)).collect::<Option<_>>()?;
        let base = before[0];
        let scaled = |row: u64| if logarithmic { logarithm(row - base) } else { row - base };
        let last = scaled(before[before.len() - 1]);
        let shift = (64 - last.leading_zeros() as usize).saturating_sub(RANGE_BITS);
        let mut in_ranges = vec![0; (last >> shift) as usize + 1];
        before.iter().for_each(|row| in_ranges[(scaled(*row) >> shift) as usize] += 1);
        let splitters = *in_ranges.iter().max().expect("there is at least one splitter");
        if splitters > MOST_IN_RANGE {
            return None;
        }
        let parts = all.len() + 1;
        let first_parts = in_ranges.iter().scan(parts, |part, count| Some(std::mem::replace(part, *part + count) as u16));
        let ranges = first_parts.collect();
        let before = std::iter::repeat_n(0, parts).chain(before).chain([u64::MAX]).collect();
        Some(Search::Direct { splitters, logarithmic, before, ranges, base, shift })
    }
}

/// Random rows.
pub fn sample<'r>(pieces: &[&'r [i64]], words: usize, count: usize) -> Vec<&'r [i64]> {
    let rows: usize = pieces.iter().map(|piece| piece.len() / words).sum();
    let mut samples = Vec::with_capacity(count);
    let (mut piece, mut start) = (0, 0);
    for i in 0..count {
        // One in each of as many ranges of the same size.
        let random = (i as u64 + 1).wrapping_mul(0x9e37_79b9_7f4a_7c15);
        let random = (random ^ random >> 32).wrapping_mul(0x94d0_49bb_1331_11eb) >> 32;
        let position = (((i as u128) << 32) + random as u128) * rows as u128 / count as u128;
        let row = (position >> 32) as usize;
        while row - start >= pieces[piece].len() / words {
            start += pieces[piece].len() / words;
            piece += 1;
        }
        samples.push(&pieces[piece][(row - start) * words..][..words]);
    }
    samples
}

/// Stores the middle splitter at a position of the tree, and the ones on both sides below that.
fn plant(splitters: &[u128], at: usize, compared: usize, tree: &mut [u64]) {
    if splitters.is_empty() {
        return;
    }
    let middle = splitters.len() / 2;
    let words = [(splitters[middle] >> 64) as u64, splitters[middle] as u64];
    tree[at * compared..][..compared].copy_from_slice(&words[..compared]);
    plant(&splitters[..middle], 2 * at, compared, tree);
    plant(&splitters[middle + 1..], 2 * at + 1, compared, tree);
}

/// Which parts the rows of a piece belong to.
pub struct Assigned {
    /// See [`SortState::parts`] and [`SortState::counts`].
    parts: Vec<u16>,
    counts: Vec<u32>,
}

impl Assigned {
    pub fn new(rows: &[i64], words: usize, splitters: &Splitters) -> Self {
        if let Search::Nothing = splitters.search {
            let count = rows.len() / words;
            // See `SortState::ends` for why they start with 1.
            return Assigned { parts: vec![1; count], counts: vec![0, count as u32] };
        }
        let mut assigned = Assigned { parts: Vec::with_capacity(rows.len() / words), counts: vec![0; 2 * splitters.parts.len()] };
        let (parts, counts) = (assigned.parts.as_mut_ptr(), assigned.counts.as_mut_ptr());
        let state = SortState { parts, counts, ..NO_SORT_STATE };
        let mut known = vec![];
        let (kernel, mut state) = match splitters.search {
            Search::Nothing => unreachable!("see above"),
            Search::Tree { compared, levels, ref tree } => {
                (Sorter::Assign { words, compared, levels }, SortState { splitters: tree.as_ptr(), ..state })
            }
            Search::Direct { splitters, logarithmic, ref before, ref ranges, base, shift } => {
                let (last, shifts) = (ranges.len() as u64 - 1, [shift as u64, 0]);
                let state = SortState { splitters: before.as_ptr(), ranges: ranges.as_ptr(), base, shifts, mask: last, ..state };
                (Sorter::AssignDirectly { words, splitters, logarithmic }, state)
            }
            Search::Texts { first, repeats, ref tree } => {
                known.resize(if repeats { KNOWN_TEXTS + 1 } else { 0 }, KnownText::NONE);
                (Sorter::AssignTexts { words, first, repeats }, SortState { root: tree.root(), known: known.as_mut_ptr(), ..state })
            }
        };
        unsafe {
            run(kernel, rows, words, &mut state);
            assigned.parts.set_len(rows.len() / words);
        }
        assigned
    }

    /// How many rows a part gets.
    pub fn count(&self, part: usize) -> usize {
        self.counts[self.counts.len() / 2 + part] as usize
    }

    /// Moves the rows, given where the first one of each part goes.
    ///
    /// # Safety
    /// There has to be room for all rows of the piece in each part.
    pub unsafe fn distribute(&mut self, rows: &[i64], words: usize, places: Vec<*mut u64>) {
        // See `SortState::ends`.
        let mut ends = vec![null_mut(); places.len()];
        ends.extend(places);
        let mut state = SortState { parts: self.parts.as_mut_ptr(), ends: ends.as_mut_ptr(), ..NO_SORT_STATE };
        unsafe { run(Sorter::Distribute { words }, rows, words, &mut state) };
    }
}

/// Where the rows of each piece go in each part, and the range of each part. All of it counts numbers, not
/// rows. The parts come one after the other, and so do the pieces within a part.
fn places(assigned: &[Assigned], words: usize) -> (Vec<Vec<usize>>, Vec<Range<usize>>) {
    let parts = assigned[0].counts.len() / 2;
    let mut places = vec![Vec::with_capacity(parts); assigned.len()];
    let (mut ranges, mut end) = (Vec::with_capacity(parts), 0);
    for part in 0..parts {
        let start = end;
        for (piece, places) in assigned.iter().zip(&mut places) {
            places.push(end);
            end += piece.count(part) * words;
        }
        ranges.push(start..end);
    }
    (places, ranges)
}
