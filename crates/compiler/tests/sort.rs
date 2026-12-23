//! Runs the kernels for sorting on random rows, and compares them with simple versions. The interpreter also
//! checks what memory they access.

use backend::{Allocated, Kernel, Pool};
use compiler::{SortFn, SortState, Sorter, float_bits};
use std::{ops::Range, ptr::null_mut};

/// SplitMix64.
struct Random(u64);

impl Random {
    fn next(&mut self) -> u64 {
        self.0 = self.0.wrapping_add(0x9e3779b97f4a7c15);
        let z = (self.0 ^ self.0 >> 30).wrapping_mul(0xbf58476d1ce4e5b9);
        let z = (z ^ z >> 27).wrapping_mul(0x94d049bb133111eb);
        z ^ z >> 31
    }

    fn below(&mut self, n: usize) -> usize {
        (self.next() % n as u64) as usize
    }

    /// Rows whose words have few different values, many, or are nearly sorted.
    fn rows(&mut self, words: usize) -> Vec<u64> {
        let (rows, kind) = (self.below(60), self.below(4));
        let mut numbers = vec![];
        for row in 0..rows {
            for _ in 0..words {
                numbers.push(match kind {
                    0 => self.next(),
                    1 => self.next() >> 62 << 62 | self.next() >> 63,
                    2 => self.next() >> 61,
                    _ if self.below(10) == 0 => self.next(),
                    _ => (row as u64) << 32,
                });
            }
        }
        numbers
    }
}

const STATE: SortState = SortState {
    splitters: null_mut(),
    ranges: null_mut(),
    parts: null_mut(),
    counts: null_mut(),
    ends: null_mut(),
    output: null_mut(),
    ignored: 0,
    least: u64::MAX,
    largest: 0,
    previous: 0,
    smaller: 0,
    larger: 0,
    digit_word: 0,
    base: 0,
    shifts: [0; 2],
    mask: 0,
    moves: 0,
};

fn range<T>(slice: &[T]) -> Range<usize> {
    let range = slice.as_ptr_range();
    range.start as usize..range.end as usize
}

/// Runs the machine code, and in half of the cases the interpreter for instructions.
fn run(sorter: Sorter, rows: &[u64], words: usize, state: &mut SortState, memory: &[Range<usize>], random: &mut Random) -> u64 {
    let pool = if random.below(2) == 0 { Pool::ALL } else { Pool::first(8) };
    let function: Allocated = sorter.generate().allocate(pool);
    let count = rows.len() / words;
    if random.below(2) == 0 {
        let memory = [memory, &[range(rows), range(std::slice::from_ref(state))]].concat();
        return unsafe { function.interpret(&[rows.as_ptr() as u64, count as u64, &raw mut *state as u64], &memory) };
    }
    unsafe { Kernel::new(&function).function::<SortFn>()(rows.as_ptr(), count, state) }
}

/// The tree that the splitters make, starting at position 1.
fn tree(splitters: &[Vec<u64>], at: usize, tree: &mut [Vec<u64>]) {
    if !splitters.is_empty() {
        let middle = splitters.len() / 2;
        tree[at] = splitters[middle].clone();
        self::tree(&splitters[..middle], 2 * at, tree);
        self::tree(&splitters[middle + 1..], 2 * at + 1, tree);
    }
}

#[test]
fn parts() {
    for seed in 0..2000 {
        let mut random = Random(seed);
        let random = &mut random;
        let words = 1 + random.below(9);
        let (compared, levels) = (1 + random.below(words.min(2)), 1 + random.below(5));
        let rows = random.rows(words);
        let count = rows.len() / words;
        let parts = 1 << levels;
        let mut splitters: Vec<Vec<u64>> = (1..parts)
            .map(|_| match random.below(2) {
                0 if count > 0 => rows[random.below(count) * words..][..compared].to_vec(),
                _ => (0..compared).map(|_| random.next()).collect(),
            })
            .collect();
        splitters.sort();
        let mut levels_of_tree = vec![vec![0; compared]; parts];
        tree(&splitters, 1, &mut levels_of_tree);
        let tree = levels_of_tree.concat();

        let (mut found, mut counts) = (vec![0u16; count], vec![0u32; 2 * parts]);
        let mut state = SortState { splitters: tree.as_ptr(), parts: found.as_mut_ptr(), counts: counts.as_mut_ptr(), ..STATE };
        let memory = [range(&tree), range(&found), range(&counts)];
        run(Sorter::Assign { words, compared, levels }, &rows, words, &mut state, &memory, random);
        let part_of = |row: &[u64]| splitters.iter().filter(|splitter| row[..compared] >= splitter[..]).count();
        let expected: Vec<usize> = rows.chunks_exact(words).map(part_of).collect();
        assert!(found.iter().map(|part| *part as usize - parts).eq(expected.iter().copied()), "seed {seed}");
        assert!((0..parts).all(|part| counts[parts + part] as usize == expected.iter().filter(|p| **p == part).count()));

        if compared == 1 && splitters[0][0] > 0 {
            // The same with ranges of rows, which take as many steps as they have splitters.
            let logarithmic = random.below(2) == 0;
            let base = splitters[0][0] - 1;
            let scaled = |word: u64| if logarithmic { float_bits(word.saturating_sub(base)) } else { word.saturating_sub(base) };
            let last = scaled(splitters[parts - 2][0] - 1);
            let shift = random.below(6) + (64 - last.leading_zeros() as usize).saturating_sub(6);
            let range_of = |word: u64| (scaled(word) >> shift).min(last >> shift) as usize;
            let mut in_ranges = vec![0; (last >> shift) as usize + 1];
            splitters.iter().for_each(|splitter| in_ranges[range_of(splitter[0] - 1)] += 1);
            let ranges: Vec<u16> = (0..in_ranges.len()).map(|i| (parts + in_ranges[..i].iter().sum::<usize>()) as u16).collect();
            let before: Vec<u64> = std::iter::repeat_n(0, parts).chain(splitters.iter().map(|s| s[0] - 1)).chain([u64::MAX]).collect();
            let (mut found, mut same) = (vec![0u16; count], vec![0u32; 2 * parts]);
            let shifts = [shift as u64, 0];
            let mut state = SortState { splitters: before.as_ptr(), ranges: ranges.as_ptr(), parts: found.as_mut_ptr(), counts: same.as_mut_ptr(), base, shifts, mask: last >> shift, ..STATE };
            let memory = [range(&before), range(&ranges), range(&found), range(&same)];
            let sorter = Sorter::AssignDirectly { words, splitters: *in_ranges.iter().max().unwrap(), logarithmic };
            run(sorter, &rows, words, &mut state, &memory, random);
            assert!(found.iter().map(|part| *part as usize - parts).eq(expected.iter().copied()), "seed {seed}");
            assert_eq!(same, counts);
        }

        // With some space between the parts.
        let mut output: Vec<Vec<u64>> = (0..parts).map(|part| vec![7; counts[parts + part] as usize * words]).collect();
        let mut ends = vec![null_mut(); parts];
        ends.extend(output.iter_mut().map(|part| part.as_mut_ptr()));
        let mut state = SortState { parts: found.as_mut_ptr(), ends: ends.as_mut_ptr(), ..STATE };
        let memory = [vec![range(&found), range(&ends)], output.iter().map(|part| range(part)).collect()].concat();
        run(Sorter::Distribute { words }, &rows, words, &mut state, &memory, random);
        for (number, part) in output.iter().enumerate() {
            let rows = rows.chunks_exact(words).zip(&expected).filter(|(_, p)| **p == number).flat_map(|(row, _)| row);
            assert!(part.iter().eq(rows), "seed {seed}");
        }
    }
}

#[test]
fn inspecting() {
    for seed in 0..2000 {
        let mut random = Random(seed);
        let random = &mut random;
        let words = 1 + random.below(5);
        let rows = random.rows(words);
        let first: Vec<u64> = rows.iter().step_by(words).copied().collect();
        let ignored = random.below(2) * random.below(64);
        let previous = random.next() >> random.below(64) >> ignored;
        let mut state = SortState { ignored: ignored as u64, previous, ..STATE };
        run(Sorter::Inspect { words }, &rows, words, &mut state, &[], random);
        assert_eq!(state.least, first.iter().copied().min().unwrap_or(u64::MAX));
        assert_eq!(state.largest, first.iter().copied().max().unwrap_or(0));
        let keys: Vec<u64> = std::iter::once(previous).chain(first.iter().map(|word| word >> ignored)).collect();
        assert_eq!(state.smaller, keys.windows(2).filter(|w| w[1] < w[0]).count() as u64, "seed {seed}");
        assert_eq!(state.larger, keys.windows(2).filter(|w| w[1] > w[0]).count() as u64, "seed {seed}");
        assert_eq!(state.previous, *keys.last().unwrap());

        let mut pairs = vec![0; 2 * first.len()];
        let mut state = SortState { output: pairs.as_mut_ptr(), ..STATE };
        run(Sorter::Refer { words }, &rows, words, &mut state, &[range(&pairs)], random);
        assert!(pairs.chunks_exact(2).zip(rows.chunks_exact(words)).all(|(pair, row)| *pair == [row[0], row.as_ptr() as u64]));
        assert_eq!(state.output.cast_const(), pairs.as_ptr_range().end);
    }
}

#[test]
fn digits() {
    for seed in 0..2000 {
        let mut random = Random(seed);
        let random = &mut random;
        let words = 1 + random.below(2);
        let rows = random.rows(words);
        let digit_word = random.below(words);
        let values = 1 << (1 + random.below(6));
        let (base, shifts) = (random.next() >> random.below(64), [random.below(64), random.below(64)]);
        let digit = |word: u64, number: usize| (word.wrapping_sub(base) >> shifts[number]) as usize % values;

        let mut counts = vec![0u32; 2 * values];
        let state = SortState { base, shifts: shifts.map(|shift| shift as u64), mask: values as u64 - 1, digit_word: digit_word as u64, ..STATE };
        let mut counting = SortState { counts: counts.as_mut_ptr(), ..state.clone() };
        run(Sorter::Count { words }, &rows, words, &mut counting, &[range(&counts)], random);
        let mut expected = vec![0; 2 * values];
        for row in rows.chunks_exact(words) {
            expected[digit(row[0], 0)] += 1;
            expected[values + digit(row[0], 1)] += 1;
        }
        assert_eq!(counts, expected, "seed {seed}");

        if !rows.is_empty() {
            let mut state = SortState { output: rows.as_ptr().cast_mut(), ..state.clone() };
            let same = run(Sorter::CountSame { words }, &rows, words, &mut state, &[], random);
            let bits = |row: &[u64]| row[0].wrapping_sub(base) >> shifts[0];
            assert_eq!(same as usize, rows.chunks_exact(words).take_while(|row| bits(row) == bits(&rows)).count(), "seed {seed}");
        }

        let mut output = vec![0; rows.len()];
        let of_row = |row: &[u64]| digit(row[digit_word], 0);
        let starts = (0..values).map(|value| rows.chunks_exact(words).filter(|row| of_row(row) < value).count() * words);
        let mut ends: Vec<*mut u64> = starts.map(|start| output.as_mut_ptr().wrapping_add(start)).collect();
        let mut scattering = SortState { ends: ends.as_mut_ptr(), ..state };
        run(Sorter::Scatter { words }, &rows, words, &mut scattering, &[range(&ends), range(&output)], random);
        let mut sorted: Vec<&[u64]> = rows.chunks_exact(words).collect();
        sorted.sort_by_key(|row| of_row(row));
        assert_eq!(output, sorted.concat(), "seed {seed}");
    }
}

#[test]
fn inserting() {
    let mut failed = 0;
    for seed in 0..3000 {
        let mut random = Random(seed);
        let random = &mut random;
        let words = 1 + random.below(2);
        let compared = 1 + random.below(words);
        let ignored = random.below(2) * random.below(64);
        let mut rows = random.rows(words);
        let mut sorted: Vec<Vec<u64>> = rows.chunks_exact(words).map(|row| row.to_vec()).collect();
        let key = |row: &[u64]| [&row[..compared - 1], &[row[compared - 1] >> ignored]].concat();
        let pairs = || (0..sorted.len()).flat_map(|i| (0..i).map(move |j| (i, j)));
        let needed = pairs().filter(|(i, j)| key(&sorted[*i]) < key(&sorted[*j])).count();
        let moves = 1 + random.below(2 * needed + 1);
        let mut state = SortState { output: rows.as_mut_ptr(), ignored: ignored as u64, moves: moves as u64, ..STATE };
        let status = run(Sorter::Insert { words, compared }, &rows, words, &mut state, &[], random);
        assert_eq!(status, (moves <= needed) as u64, "seed {seed}: {needed} moves of {moves}");
        if status == 0 {
            sorted.sort_by_key(|row| key(row));
            assert_eq!(rows, sorted.concat(), "seed {seed}");
        } else {
            failed += 1;
            // All rows are still there.
            let mut left: Vec<&[u64]> = rows.chunks_exact(words).collect();
            left.sort();
            sorted.sort();
            assert_eq!(left, sorted);
        }
    }
    assert!(failed > 500);
}
