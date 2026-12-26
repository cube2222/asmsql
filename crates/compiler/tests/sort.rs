//! Runs the kernels for sorting on random rows, and compares them with simple versions. The interpreter also
//! checks what memory they access.

use backend::{Allocated, Kernel, Pool};
use compiler::{ConstantText, GroupBounds, Input, KNOWN_TEXTS, KeyEnd, KeyText, KnownText, Layout, Loop, Order, Pipeline, Place, SortFn, SortState, Sorter, SplitTree, TEXT_SLACK, Text, TextGroupState, TextGroups, TextGroupsFn, constants, logarithm, string_word};
use std::{
    ops::Range,
    ptr::{null, null_mut},
};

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
    groups: null_mut(),
    previous: 0,
    smaller: 0,
    larger: 0,
    digit_word: 0,
    base: 0,
    shifts: [0; 2],
    mask: 0,
    moves: 0,
    text: 0,
    depth: 0,
    flip: 0,
    root: null(),
    known: null_mut(),
    copies: null_mut(),
    copies_end: null_mut(),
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
            let scaled = |word: u64| if logarithmic { logarithm(word.saturating_sub(base)) } else { word.saturating_sub(base) };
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

        let one = |random: &mut Random| if first.is_empty() || random.below(4) == 0 { random.next() >> random.below(64) } else { first[random.below(first.len())] };
        let (a, b) = (one(random), one(random));
        let (least, largest) = (a.min(b), a.max(b));
        let mut kept = vec![0; first.len() + 1];
        let mut state = SortState { least, largest, smaller: 5, output: kept.as_mut_ptr(), ..STATE };
        run(Sorter::KeepBetween, &first, 1, &mut state, &[range(&kept)], random);
        let expected: Vec<u64> = first.iter().copied().filter(|word| (least..=largest).contains(word)).collect();
        assert_eq!(unsafe { state.output.offset_from(kept.as_ptr()) } as usize, expected.len(), "seed {seed}");
        assert_eq!(kept[..expected.len()], expected, "seed {seed}");
        assert_eq!(state.smaller, 5 + first.iter().filter(|word| **word < least).count() as u64, "seed {seed}");

        // The same for each group, which the first bits say.
        if words <= 2 {
            let bits = 1 + random.below(6);
            let value = |row: &[u64]| row[0] << bits | row.get(1).map_or(0, |second| second >> (64 - bits));
            let mut groups: Vec<GroupBounds> = (0..1 << bits).map(|_| {
                let [a, b] = [0; 2].map(|_| if rows.is_empty() { random.next() } else { value(&rows[random.below(first.len()) * words..][..words]) });
                GroupBounds { least: a.min(b), range: a.max(b) - a.min(b), smaller: random.next() >> 40, between: random.next() >> 40, keeps: random.below(2) as u64, rows: random.next() >> 40 }
            }).collect();
            let (mut expected, mut expected_rows) = (groups.clone(), vec![]);
            for row in rows.chunks_exact(words) {
                let (of, value) = (&mut expected[(row[0] >> (64 - bits)) as usize], value(row));
                let is_between = (of.least..=of.least + of.range).contains(&value);
                (of.rows, of.smaller, of.between) = (of.rows + 1, of.smaller + (value < of.least) as u64, of.between + is_between as u64);
                expected_rows.extend(row.iter().filter(|_| is_between && of.keeps == 1));
            }
            let mut kept = vec![0; rows.len() + words];
            let mut state = SortState { groups: groups.as_mut_ptr(), output: kept.as_mut_ptr(), ..STATE };
            run(Sorter::KeepBetweenInGroups { words, bits }, &rows, words, &mut state, &[range(&kept), range(&groups)], random);
            assert_eq!(unsafe { state.output.offset_from(kept.as_ptr()) } as usize, expected_rows.len(), "seed {seed}");
            assert_eq!((&kept[..expected_rows.len()], &groups), (&expected_rows[..], &expected), "seed {seed}");
        }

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
            let all: Vec<u64> = rows.chunks_exact(words).map(bits).collect();
            let different = run(Sorter::CountDifferent { words }, &rows, words, &mut state, &[], random);
            assert_eq!(different as usize, all.windows(2).position(|pair| pair[0] == pair[1]).unwrap_or(all.len()), "seed {seed}");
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

/// Rows with strings.
struct Texts {
    /// Every string is readable after its end.
    memory: Vec<Vec<u8>>,
    /// With room to read after them.
    rows: Vec<i64>,
    count: usize,
    words: usize,
}

impl Texts {
    /// Strings start at the given words, and the others have few different values.
    fn new(words: usize, at: &[usize], random: &mut Random) -> Texts {
        let mut memory: Vec<Vec<u8>> = [&b""[..], b"\0", b"abcdefg", b"abcdefgh", b"abcdefg\0", &[0xff; 30]].map(|text| text.to_vec()).to_vec();
        let start = b"what all of them have in common, but some are shorter than that";
        for _ in 0..20 {
            let mut text = memory[random.below(memory.len())].clone();
            if random.below(2) == 0 {
                text = start[..random.below(start.len())].to_vec();
            }
            text.extend((0..random.below(20)).map(|_| [b'a', b'b', 0, 0xff][random.below(4)]));
            memory.push(text);
        }
        let lens: Vec<usize> = memory.iter().map(|text| text.len()).collect();
        memory.iter_mut().for_each(|text| text.extend([(); TEXT_SLACK].map(|()| random.next() as u8)));
        let few = [3, memory.len()][random.below(2)];
        let count = random.below(80);
        let mut rows: Vec<i64> = (0..count * words).map(|_| random.below(3) as i64 - 1).collect();
        for row in rows.chunks_exact_mut(words) {
            for at in at {
                let number = random.below(few);
                let text = Text::new(&memory[number][..lens[number]]);
                (row[*at], row[at + 1]) = (text.first as i64, text.rest as i64);
            }
        }
        rows.extend([0x55; TEXT_SLACK / 8]);
        Texts { memory, rows, count, words }
    }

    fn rows(&self) -> impl Iterator<Item = &[i64]> {
        self.rows.chunks_exact(self.words).take(self.count)
    }

    fn numbers(&self) -> &[u64] {
        unsafe { std::slice::from_raw_parts(self.rows.as_ptr().cast(), self.count * self.words) }
    }

    fn ranges(&self) -> Vec<Range<usize>> {
        self.memory.iter().map(|text| range(text)).chain([range(&self.rows)]).collect()
    }
}

fn text(row: &[i64], at: usize) -> Vec<u8> {
    let text = Text { first: row[at] as u64, rest: row[at + 1] as u64 };
    unsafe { text.bytes() }.to_vec()
}

#[test]
fn words_of_strings() {
    let random = &mut Random(1);
    let texts = Texts::new(2, &[0], random);
    for a in texts.rows().map(|row| text(row, 0)) {
        for b in texts.rows().map(|row| text(row, 0)) {
            let same = a.iter().zip(&b).take_while(|(a, b)| a == b).count();
            for from in 0..=same {
                let words = [&a, &b].map(|text| string_word(text, from));
                assert!(words[0] == words[1] && (words[0] & 0xff == 8 || a == b) || words[0].cmp(&words[1]) == a.cmp(&b), "{a:?} and {b:?} from {from}");
            }
        }
    }
}

#[test]
fn strings() {
    for seed in 0..3000 {
        let random = &mut Random(seed);
        let (words, at) = (3 + random.below(3), 1);
        let texts = Texts::new(words, &[at], random);
        let texts_of = |pairs: &[u64]| pairs.chunks_exact(2).map(|pair| text(unsafe { std::slice::from_raw_parts(pair[1] as *const i64, words) }, at)).collect::<Vec<_>>();
        // All of them have the same start.
        let mut rows: Vec<&[i64]> = texts.rows().collect();
        rows.sort_by_key(|row| text(row, at));
        let depth = [0, 0, 5, 12, 20][random.below(5)];
        let start = |row: &[i64]| text(row, at).get(..depth).map(|start| start.to_vec());
        let Some(group) = rows.chunk_by(|a, b| start(a) == start(b)).filter(|rows| start(rows[0]).is_some()).max_by_key(|rows| rows.len()) else { continue };
        let mut pairs: Vec<u64> = group.iter().flat_map(|row| [7, row.as_ptr() as u64]).collect();
        for i in (1..group.len()).rev() {
            let j = random.below(i + 1);
            (0..2).for_each(|word| pairs.swap(2 * i + word, 2 * j + word));
        }
        let before = texts_of(&pairs);
        let descending = random.below(2) == 0;
        let flip = if descending { u64::MAX } else { 0 };
        let mut state = SortState { text: at as u64 * 8, depth: depth as u64, flip, output: pairs.as_mut_ptr(), ..STATE };

        let same = run(Sorter::LoadTexts, &pairs, 2, &mut state, &texts.ranges(), random) as usize;
        let (least, most) = (before.iter().min().unwrap(), before.iter().max().unwrap());
        assert_eq!(same, least.iter().zip(most).take_while(|(a, b)| a == b).count(), "seed {seed}");
        assert_eq!(texts_of(&pairs), before);
        assert!(pairs.iter().step_by(2).zip(&before).all(|(word, text)| *word == string_word(text, same) ^ flip), "seed {seed}");

        run(Sorter::InsertTexts { descending }, &pairs, 2, &mut state, &texts.ranges(), random);
        let mut sorted = before;
        sorted.sort();
        if descending {
            sorted.reverse();
        }
        assert_eq!(texts_of(&pairs), sorted, "seed {seed}");
    }
}

/// For `string_agg`: the texts of neighboring rows with the same key become a single one.
#[test]
fn texts_of_groups() {
    for seed in 0..3000 {
        let random = &mut Random(seed);
        // Two numbers, a text that can be a part of the key, and the one that's put together.
        let (words, key_at, at) = (6, 2, 4);
        let texts = Texts::new(words, &[key_at, at], random);
        let group = KeyEnd { bits: [0, 1 + random.below(64), 64 + random.below(65)][random.below(3)], texts: random.below(2) };
        let key = |row: &[i64]| {
            let bits = (row[0] as u64 as u128) << 64 | row[1] as u64 as u128;
            (if group.bits == 0 { 0 } else { bits >> (128 - group.bits) }, if group.texts > 0 { text(row, key_at) } else { vec![] })
        };
        let mut rows: Vec<&[i64]> = texts.rows().collect();
        if rows.is_empty() {
            continue;
        }
        rows.sort_by_key(|row| key(row));
        let separator = [&b""[..], b",", b", ", b"sixteen letters!", b" and after that, there's "][random.below(5)];
        let groups: Vec<&[&[i64]]> = rows.chunk_by(|a, b| key(a) == key(b)).collect();
        let expected: Vec<(*const i64, Vec<u8>)> = groups.iter().map(|rows| (rows[0].as_ptr(), rows.iter().map(|row| text(row, at)).collect::<Vec<_>>().join(separator))).collect();
        let pairs: Vec<i64> = rows.iter().flat_map(|row| [random.next() as i64, row.as_ptr() as i64]).collect();

        let mut run = |kernel: TextGroups, state: &mut TextGroupState, memory: &[Range<usize>]| {
            let function = kernel.generate().allocate(if random.below(2) == 0 { Pool::ALL } else { Pool::first(12) });
            let count = pairs.len() / 2;
            if random.below(2) == 0 {
                let memory = [memory, &texts.ranges(), &constants(), &[range(&pairs), range(std::slice::from_ref(state))]].concat();
                let arguments = [pairs.as_ptr() as u64, count as u64, &raw mut *state as u64];
                // The first one only looks at the rows.
                let arguments = if let TextGroups::Measure { .. } = kernel { &arguments[..2] } else { &arguments };
                return unsafe { function.interpret(arguments, &memory) } as usize;
            }
            unsafe { Kernel::new(&function).function::<TextGroupsFn>()(pairs.as_ptr(), count, state) }
        };
        let mut state = TextGroupState { output: null_mut(), strings: null_mut() };
        let len = run(TextGroups::Measure { at }, &mut state, &[]);
        assert_eq!(len, rows.iter().map(|row| text(row, at).len()).sum::<usize>(), "seed {seed}");
        let all = len + rows.len() * separator.len();
        let (mut output, mut strings) = (vec![0i64; pairs.len()], vec![0u8; all + TEXT_SLACK]);
        let mut state = TextGroupState { output: output.as_mut_ptr(), strings: strings.as_mut_ptr() };
        let separator = ConstantText::new(separator);
        let memory = [range(&output), range(&strings), separator.memory()];
        run(TextGroups::Join { at, group, texts: vec![key_at; group.texts], separator: separator.clone() }, &mut state, &memory);
        assert_eq!(unsafe { state.output.offset_from(output.as_ptr()) } as usize, 2 * expected.len(), "seed {seed}");
        for (pair, (first, joined)) in output.chunks_exact(2).zip(&expected) {
            assert_eq!(pair[1] as *const i64, *first, "seed {seed}");
            let row = unsafe { std::slice::from_raw_parts(*first, words) };
            assert_eq!((pair[0], text(row, at)), (row[0], joined.clone()), "seed {seed}");
        }
    }
}

#[test]
fn copying() {
    for seed in 0..1000 {
        let random = &mut Random(seed);
        let (words, at) = (2 + random.below(3), 0);
        let mut texts = Texts::new(words, &[at], random);
        let before: Vec<Vec<u8>> = texts.rows().map(|row| text(row, at)).collect();
        let mut copies = vec![0u8; random.below(1500) + TEXT_SLACK];
        let end = copies.len() - TEXT_SLACK;
        let mut state = SortState { copies: copies.as_mut_ptr(), copies_end: copies[end..].as_mut_ptr(), ..STATE };
        let ranges = [texts.ranges(), vec![range(&copies)]].concat();
        let done = run(Sorter::CopyTexts { words }, texts.numbers(), words, &mut state, &ranges, random) as usize;
        let size = |text: &Vec<u8>| if text.len() > 12 { text.len() } else { 0 };
        let mut used = 0;
        let fitting = before.iter().take_while(|text| { used += size(text); used <= end }).count();
        assert_eq!(done, fitting, "seed {seed}");
        assert_eq!(state.copies as usize - copies.as_ptr() as usize, before[..done].iter().map(size).sum::<usize>());
        // The old ones aren't needed anymore.
        let is_copied = |row: &[i64]| row[at] as u32 <= 12 || range(&copies).contains(&(row[at + 1] as usize));
        assert!(texts.rows().take(done).all(is_copied));
        texts.memory.iter_mut().for_each(|text| text.fill(0));
        assert!(texts.rows().map(|row| text(row, at)).take(done).eq(before.into_iter().take(done)), "seed {seed}");
    }
}

/// An order with keys that are text, whose numbers in a row aren't about their first bytes.
fn order(random: &mut Random) -> (Order, Vec<usize>) {
    let keys = 1 + random.below(2);
    let first = 1 + random.below(2);
    let after: Vec<usize> = (0..keys).map(|key| first + key).collect();
    let last = first + keys - 1;
    // Often, there's a number after the last string.
    let key_bits = last * 64 + [0, 0, 7, 64][random.below(4)];
    let words = key_bits.div_ceil(64) + random.below(2);
    let texts: Vec<KeyText> = after.into_iter().enumerate().map(|(key, after)| KeyText { after, at: words + 2 * key, descending: random.below(2) == 0 }).collect();
    let strings = texts.iter().map(|text| text.at).collect();
    let output = Pipeline { columns: vec![], layout: Layout::default(), loops: vec![Loop { input: Input::RowPointers, steps: vec![], bounds: vec![] }], ..Pipeline::default() };
    let order = Order { words: words + 2 * keys, key_bits, texts, strings, errors: vec![], keeps_best: false, first_of_each: None, best_of_each: None, first: None, windows: None, output };
    let strings = order.strings.clone();
    (order, strings)
}

#[test]
fn parts_with_strings() {
    let mut nodes = 0;
    for seed in 0..3000 {
        let random = &mut Random(seed);
        let (order, at) = order(random);
        let texts = Texts::new(order.words, &at, random);
        let rows: Vec<&[i64]> = texts.rows().collect();
        if rows.is_empty() {
            continue;
        }
        let compare = |a: &[i64], b: &[i64]| unsafe { order.compare(Place::START, a, b) };
        let mut splitters: Vec<&[i64]> = (0..1 + random.below(20)).map(|_| rows[random.below(rows.len())]).collect();
        splitters.sort_by(|a, b| compare(a, b));
        let tree = unsafe { SplitTree::new(&order, Place::START, &splitters) };
        let parts = tree.parts.len();
        nodes += tree.memory().len();
        let (mut found, mut counts) = (vec![0u16; rows.len()], vec![0u32; 2 * parts]);
        let mut known = vec![KnownText::NONE; KNOWN_TEXTS + 1];
        let mut state = SortState { root: tree.root(), known: known.as_mut_ptr(), parts: found.as_mut_ptr(), counts: counts.as_mut_ptr(), ..STATE };
        let memory = [texts.ranges(), tree.memory(), vec![range(&found), range(&counts), range(&known)]].concat();
        let first = order.first_text().map(|text| text.at);
        let repeats = random.below(2) == 0;
        // The same rows again, which are all known by then.
        for _ in 0..random.below(2) {
            run(Sorter::AssignTexts { words: order.words, first, repeats }, texts.numbers(), order.words, &mut state, &memory, random);
            (state.parts, state.counts) = (found.as_mut_ptr(), counts.as_mut_ptr());
            counts.fill(0);
        }
        run(Sorter::AssignTexts { words: order.words, first, repeats }, texts.numbers(), order.words, &mut state, &memory, random);
        assert!(rows.iter().zip(&found).all(|(_, part)| (parts..2 * parts).contains(&(*part as usize))));
        let in_part = |part: usize| rows.iter().zip(&found).filter(move |(_, p)| **p as usize == parts + part).map(|(row, _)| *row);
        // Parts are in order, and so are the splitters, each of which is in a part of its own.
        let mut last: Option<&[i64]> = None;
        for part in 0..parts {
            let rows: Vec<&[i64]> = in_part(part).collect();
            assert_eq!(counts[parts + part] as usize, rows.len());
            if let (Some(last), Some(least)) = (last, rows.iter().min_by(|a, b| compare(a, b))) {
                assert!(compare(last, least).is_lt(), "seed {seed}");
            }
            last = rows.iter().copied().max_by(|a, b| compare(a, b)).or(last);
            // Everything before a place is really the same.
            for pair in rows.windows(2) {
                match tree.parts[part] {
                    None => assert!(compare(pair[0], pair[1]).is_eq()),
                    Some(place) => assert_eq!(unsafe { order.compare(place, pair[0], pair[1]) }, compare(pair[0], pair[1]), "seed {seed}"),
                }
                if let Some(Place::Text { number, depth }) = tree.parts[part] {
                    let [a, b] = [pair[0], pair[1]].map(|row| text(row, order.texts[number].at)[..depth].to_vec());
                    assert_eq!(a, b);
                }
            }
        }
        let mut same = splitters.chunk_by(|a, b| compare(a, b).is_eq()).enumerate();
        assert!(same.all(|(i, same)| in_part(2 * i + 1).any(|row| row == same[0]) && (same.len() == 1 || tree.parts[2 * i + 1].is_none())));
    }
    assert!(nodes > 10_000);
}
