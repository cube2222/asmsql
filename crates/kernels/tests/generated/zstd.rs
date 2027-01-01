//! Runs the kernels for zstd on random data, in the interpreter to check what memory they access, and as machine code. How they
//! work together is tested in the runtime, with real pages.

use backend::{Function, Kernel, Pool};
use kernels::{
    generate::zstd::{COPY_SLACK, Copier, CopyFn, CopyState, Entry, Huffman, HuffmanFn, LANES, LEAST_DISTANCE, Lane, MOST_IN_COPY, MOST_IN_ROUND, PAIR_BITS, PARTS, PairHuffman, PairHuffmanFn, PairStream, SMALL_SLACK, STRIDE, SYMBOLS, Sequence, SequencesFn, SmallCopiesFn, SmallCopy, SplitFn, SplitState, Stream, huffman, pair, pair_huffman, sequences, small_copies, split},
};
use std::{array::from_fn, ops::Range};

struct Random(u64);

impl Random {
    fn next(&mut self) -> u64 {
        random::next(&mut self.0)
    }

    fn below(&mut self, n: usize) -> usize {
        self.next() as usize % n
    }

    fn bytes(&mut self, len: usize) -> Vec<u8> {
        (0..len).map(|_| self.next() as u8).collect()
    }
}

fn range<T>(values: &[T]) -> Range<usize> {
    let range = values.as_ptr_range();
    range.start as usize..range.end as usize
}

/// The kernels' tables are static, so they are close to this.
static STATIC: u8 = 0;

fn statics() -> Range<usize> {
    let near = &raw const STATIC as usize;
    near - (16 << 20)..near + (16 << 20)
}

/// Runs a kernel with these arguments, either in the interpreter, where it can only access this memory, or as machine code.
enum Run {
    Interpreter(Function),
    Machine(Kernel),
}

impl Run {
    fn both(generate: impl Fn() -> Function) -> [Run; 2] {
        [Run::Interpreter(generate()), Run::Machine(Kernel::new(&generate().allocate(Pool::ALL)))]
    }

    /// How many random tests to run. The interpreter is a lot slower.
    fn tests(&self) -> u64 {
        if matches!(self, Run::Interpreter(_)) { 60 } else { 3000 }
    }
}

// ---- Copying ----

struct Copies {
    sequences: Vec<Sequence>,
    literals: Vec<u8>,
    output: Vec<u8>,
}

/// Sequences of all kinds after some earlier output, and what comes out.
fn copies(random: &mut Random, start: &[u8]) -> Copies {
    let mut all = Copies { sequences: vec![], literals: vec![], output: start.to_vec() };
    let mut recent = [1, 4, 8];
    // What most of them are like.
    let (longest, longest_literals) = ([7, 15, 40, 300, 100_000][random.below(5)], [2, 7, 15, 40, 3000][random.below(5)]);
    let (farthest, repeated) = ([8, 9, 20, 5000][random.below(4)], random.below(100));
    for _ in 0..1 + random.below(60) {
        let is_rare = random.below(20) == 0;
        let literals = random.below(if is_rare { 200 } else { longest_literals } + 1);
        let len = 3 + random.below(if is_rare { 200 } else { longest });
        let bytes = random.bytes(literals);
        all.output.extend(&bytes);
        all.literals.extend(bytes);

        // Which of the last distances 1 to 3 stand for depends on whether there are literals.
        let offset = 1 + random.below(3);
        let distance = match offset - (literals > 0) as usize {
            3 => recent[0] - 1,
            which => recent[which],
        };
        let is_valid = (1..=all.output.len()).contains(&distance);
        let (offset, distance) = if is_valid && random.below(100) < repeated {
            (offset, distance)
        } else {
            let distance = if random.below(3) == 0 { 8 } else { 1 + random.below(farthest) }.min(all.output.len());
            (distance + 3, distance)
        };
        let is_kept = offset <= 3 && distance == recent[0] && offset - (literals > 0) as usize == 0;
        let is_second = offset <= 3 && offset - (literals > 0) as usize == 1;
        recent = match (is_kept, is_second) {
            (true, _) => recent,
            (_, true) => [distance, recent[0], recent[2]],
            _ => [distance, recent[0], recent[1]],
        };
        (0..len).for_each(|_| all.output.push(all.output[all.output.len() - distance]));
        all.sequences.push(Sequence { literals: literals as u32, len: len as u32, offset: offset as u32 });
    }
    all
}

#[test]
fn copying() {
    for copier in Copier::ALL {
        for run in Run::both(|| copier.generate()) {
            for seed in 0..run.tests() {
                let random = &mut Random(seed);
                let len = 8 + random.below(40);
                let start = random.bytes(len);
                let Copies { sequences, literals, output: expected } = copies(random, &start);
                let after_literals = random.bytes(32);
                let input = [&literals[..], &after_literals].concat();
                // Sometimes there isn't enough room. Nothing after the slack may change then either.
                let room = if random.below(4) == 0 { start.len() + random.below(expected.len() - start.len()) } else { expected.len() };
                const GUARD: usize = 100;
                let mut output = vec![0xee; room + COPY_SLACK + GUARD];
                output[..start.len()].copy_from_slice(&start);
                let first = output.as_mut_ptr();
                let mut state = CopyState {
                    sequence: sequences.as_ptr(),
                    literals: input.as_ptr(),
                    output_start: first,
                    output: first.wrapping_add(start.len()),
                    output_end: first.wrapping_add(room),
                    recent: [1, 4, 8],
                };
                let result = match &run {
                    Run::Machine(kernel) => unsafe { kernel.function::<CopyFn>()(&mut state, sequences.len()) },
                    Run::Interpreter(function) => {
                        let allowed = first as usize..first as usize + room + COPY_SLACK;
                        let own = &raw const state as usize..(&raw const state).wrapping_add(1) as usize;
                        unsafe { function.interpret(&[&raw mut state as u64, sequences.len() as u64], &[range(&sequences), range(&input), allowed, own, statics()]) }
                    }
                };
                let name = format!("{copier:?}, seed {seed}");
                assert!(output[room + COPY_SLACK..].iter().all(|byte| *byte == 0xee), "{name} wrote after the slack");
                assert_eq!(result, (room < expected.len()) as u64, "{name}");
                if result == 0 {
                    assert!(output[..room] == expected, "{name}");
                    assert_eq!(state.output as usize - first as usize, expected.len(), "{name}");
                    assert_eq!(state.literals as usize - input.as_ptr() as usize, literals.len(), "{name}");
                }
            }
        }
    }
}

/// Copies that have been prepared, with and without fetching ahead.
#[test]
fn small_copies_of_any_kind() {
    for ahead in [0, 1, 5, 64] {
        for run in Run::both(|| small_copies(ahead)) {
            for seed in 0..run.tests() / 3 {
                let random = &mut Random(seed);
                let before = LEAST_DISTANCE + random.below(100);
                let (mut expected, mut literals, mut copies) = (random.bytes(before), vec![], vec![]);
                for _ in 0..1 + random.below(200) {
                    let bytes = random.below(MOST_IN_COPY + 1);
                    let bytes = random.bytes(bytes);
                    expected.extend(&bytes);
                    // It may never need what it writes itself.
                    let distance = 1 + random.below(expected.len());
                    let len = random.below(distance.min(MOST_IN_COPY) + 1);
                    expected.extend_from_within(expected.len() - distance..expected.len() - distance + len);
                    copies.push(SmallCopy::new(bytes.len() as u32, len as u32, distance as u32));
                    literals.extend(bytes);
                }
                literals.extend(random.bytes(SMALL_SLACK));
                const GUARD: usize = 100;
                let mut output = vec![0xee; expected.len() + SMALL_SLACK + GUARD];
                output[..before].copy_from_slice(&expected[..before]);
                let to = output[before..].as_mut_ptr();
                match &run {
                    Run::Machine(kernel) => unsafe { kernel.function::<SmallCopiesFn>()(copies.as_ptr(), copies.len(), literals.as_ptr(), to) },
                    Run::Interpreter(function) => {
                        let allowed = range(&output[..expected.len() + SMALL_SLACK]);
                        unsafe { function.interpret(&[copies.as_ptr() as u64, copies.len() as u64, literals.as_ptr() as u64, to as u64], &[range(&copies), range(&literals), allowed]) };
                    }
                }
                assert!(output[..expected.len()] == expected, "{ahead} ahead, seed {seed}");
                assert!(output[expected.len() + SMALL_SLACK..].iter().all(|byte| *byte == 0xee), "{ahead} ahead, seed {seed} wrote too much");
            }
        }
    }
}

/// Sequences of four parts, which become one copy or several. What these do is the same.
#[test]
fn splitting_sequences() {
    for run in Run::both(split) {
        for seed in 0..run.tests() {
            let random = &mut Random(seed);
            let (count, rare) = (1 + random.below(40), [0, 0, 100, 1000][random.below(4)]);
            let mut recent: [[u32; PARTS]; 3] = from_fn(|_| from_fn(|_| (1 + random.below(100)) as u32));
            let (mut at, mut reach): ([i32; PARTS], [i32; PARTS]) = (from_fn(|_| random.below(500_000) as i32), from_fn(|_| random.below(1000) as i32));
            // One more at the end, because the kernel loads a bit more.
            let mut parts = vec![vec![Sequence::default(); count + 1]; PARTS];
            let mut state = SplitState { sequences: [std::ptr::null(); PARTS], copies: [std::ptr::null_mut(); PARTS], recent, at, reach, distances: [0; PARTS] };
            // The places that each part copies its bytes from, one after the other. Literals count from a million on.
            let mut expected = [const { vec![] }; PARTS];
            for (i, part) in parts.iter_mut().enumerate() {
                let (mut literal, mut place) = (1_000_000, at[i] as i64);
                for sequence in &mut part[..count] {
                    let is_rare = random.below(1000) < rare;
                    let [literals, len] = [0, 3].map(|least| least + random.below(if is_rare { 100 } else { MOST_IN_COPY - 2 }) as u32);
                    let last = recent.map(|recent| recent[i]);
                    let which = random.below(3) + (literals == 0) as usize;
                    let (distance, offset) = if random.below(4) == 0 && (which < 3 || last[0] > 1) {
                        (if which < 3 { last[which] } else { last[0] - 1 }, which as u32 + (literals > 0) as u32)
                    } else {
                        let distance = if is_rare && random.below(2) == 0 { 1 + random.below(LEAST_DISTANCE) } else { LEAST_DISTANCE + random.below(100_000) } as u32;
                        (distance, distance + 3)
                    };
                    let next = match offset as usize - (literals > 0) as usize {
                        _ if offset > 3 => [distance, last[0], last[1]],
                        0 => last,
                        1 => [distance, last[0], last[2]],
                        _ => [distance, last[0], last[1]],
                    };
                    (0..3).for_each(|n| recent[n][i] = next[n]);
                    *sequence = Sequence { literals, len, offset };
                    for _ in 0..literals {
                        expected[i].push(literal);
                        (literal, place) = (literal + 1, place + 1);
                    }
                    reach[i] = reach[i].max((distance as i64 - place) as i32);
                    for n in 0..len as i64 {
                        // Bytes that it has written itself come from where these are from.
                        expected[i].push(place - distance as i64 + n % distance as i64);
                    }
                    place += len as i64;
                }
                at[i] = place as i32;
            }

            let mut copies: Vec<Vec<SmallCopy>> = expected.iter().map(|bytes| vec![SmallCopy(0); bytes.len() / MOST_IN_COPY + 7 * count]).collect();
            state.sequences = from_fn(|i| parts[i].as_ptr());
            state.copies = from_fn(|i| copies[i].as_mut_ptr());
            let start = state;
            let result = match &run {
                Run::Machine(kernel) => unsafe { kernel.function::<SplitFn>()(&mut state, count) },
                Run::Interpreter(function) => {
                    let own = &raw const state as usize..(&raw const state).wrapping_add(1) as usize;
                    let memory: Vec<Range<usize>> = parts.iter().map(|part| range(part)).chain(copies.iter().map(|part| range(part))).chain([own]).collect();
                    unsafe { function.interpret(&[&raw mut state as u64, count as u64], &memory) }
                }
            };
            assert_eq!((result, state.recent, state.at, state.reach), (0, recent, at, reach), "seed {seed}");
            for i in 0..PARTS {
                let made = unsafe { state.copies[i].offset_from_unsigned(copies[i].as_ptr()) };
                let (mut actual, first) = (vec![], start.at[i] as i64);
                let mut literal = 1_000_000;
                for SmallCopy(copy) in &copies[i][..made] {
                    let [literals, len, distance] = [copy & 0xff, copy >> 8 & 0xff, copy >> 32].map(|n| n as i64);
                    assert!(literals <= MOST_IN_COPY as i64 && len <= distance.min(MOST_IN_COPY as i64), "seed {seed}");
                    actual.extend(literal..literal + literals);
                    literal += literals;
                    let from = first + actual.len() as i64 - distance;
                    (from..from + len).for_each(|place| actual.push(if place < first { place } else { actual[(place - first) as usize] }));
                }
                // Both ways to say where a byte is from, followed to its source.
                let source = |bytes: &[i64], mut place: i64| {
                    while (first..1_000_000).contains(&place) {
                        place = bytes[(place - first) as usize];
                    }
                    place
                };
                let expected: Vec<i64> = expected[i].iter().map(|place| source(&expected[i], *place)).collect();
                let actual: Vec<i64> = actual.iter().map(|place| source(&actual, *place)).collect();
                assert_eq!(actual, expected, "seed {seed}, part {i}");
                assert_eq!(state.sequences[i], parts[i][count..].as_ptr(), "seed {seed}, part {i}");
            }
        }
    }
}

/// Broken data can have any distance, and also one of 0, which is the last one minus 1. Kernels have to notice that before they read anything from
/// there.
#[test]
fn copying_from_nowhere() {
    /// How much output there is already.
    const BEFORE: usize = 40;
    let sequence = |literals, len, offset| Sequence { literals, len, offset };
    let far = |distance: usize| distance as u32 + 3;
    let broken = [
        // The last one minus 1, twice, which is 2 and then 1, and then 0.
        vec![sequence(0, 5, far(3)), sequence(0, 5, 3), sequence(0, 5, 3), sequence(0, 5, 3)],
        vec![sequence(0, 5, 3)],
        // One byte too far, with few and many bytes, and the largest ones.
        vec![sequence(0, 5, far(BEFORE + 1))],
        vec![sequence(3, 5, far(BEFORE)), sequence(4, 5, far(BEFORE + 3 + 5 + 4 + 1))],
        vec![sequence(0, 100, far(BEFORE + 1))],
        vec![sequence(20, 100, far(BEFORE + 21))],
        vec![sequence(0, 5, u32::MAX)],
        vec![sequence(0, 100, 1 << 29)],
    ];
    for copier in Copier::ALL {
        let function = copier.generate();
        for sequences in &broken {
            let (literals, mut output) = ([0_u8; 64], [0_u8; BEFORE + 200 + COPY_SLACK]);
            let output_start = output.as_mut_ptr();
            let (output_now, output_end) = (output_start.wrapping_add(BEFORE), output_start.wrapping_add(BEFORE + 200));
            let mut state = CopyState { sequence: sequences.as_ptr(), literals: literals.as_ptr(), output_start, output: output_now, output_end, recent: [1, 4, 8] };
            let own = &raw const state as usize..(&raw const state).wrapping_add(1) as usize;
            let memory = [range(sequences), range(&literals), range(&output), own, statics()];
            assert_eq!(unsafe { function.interpret(&[&raw mut state as u64, sequences.len() as u64], &memory) }, 1, "{copier:?} with {sequences:?}");
        }
    }
}

// ---- Bits ----

/// Bytes that have these numbers in the order that decoders read them, which is backwards. Each has a number of bits. There's some more
/// before and after them, and the result says where they are.
fn backwards(random: &mut Random, numbers: &[(u64, usize)]) -> (Vec<u8>, Range<usize>) {
    let mut bits: Vec<bool> = vec![true];
    for (number, count) in numbers {
        bits.extend((0..*count).rev().map(|bit| number >> bit & 1 == 1));
    }
    let mut bytes = random.bytes(8);
    let start = bytes.len();
    bits.reverse();
    bytes.extend(bits.chunks(8).map(|bits| bits.iter().enumerate().fold(0, |byte, (i, bit)| byte | (*bit as u8) << i)));
    let end = bytes.len();
    (bytes, start..end)
}

// ---- Sequences ----

#[test]
fn decoding_sequences() {
    const ENTRIES: usize = 64;
    for lanes in 1..=LANES {
        for run in Run::both(|| sequences(lanes)) {
            for seed in 0..run.tests() {
                let random = &mut Random(seed);
                // Some tables have entries with so many bits that kernels have to stop there.
                let most_extra = [2, 9, 27][random.below(3)];
                let entries: Vec<(Entry, [usize; 4])> = (0..ENTRIES * 3)
                    .map(|_| {
                        let (extra, bits) = (random.below(most_extra + 1), random.below(6));
                        let (base, next) = (random.below(1 << 28), random.below(ENTRIES * 3 - (1 << bits)));
                        (Entry::new(base as u32, extra as u32).with_next(next, bits as u32), [base, extra, next, bits])
                    })
                    .collect();
                let table: Vec<Entry> = entries.iter().map(|(entry, _)| *entry).collect();

                let count = 1 + random.below(30);
                // Broken data can have too few bits.
                let is_broken = random.below(3) == 0;
                let (mut state, mut streams, mut expected) = (vec![], vec![], vec![]);
                for _ in 0..lanes {
                    let first: [usize; 3] = from_fn(|_| random.below(table.len()));
                    // Goes from entry to entry with random bits, and remembers everything after each sequence.
                    let (mut states, mut numbers, mut steps) = (first, vec![], vec![]);
                    for _ in 0..count {
                        let [literals, len, offset] = states.map(|state| entries[state].1);
                        let mut add = |bits: usize| {
                            let number = random.next() & ((1 << bits) - 1);
                            numbers.push((number, bits));
                            number as usize
                        };
                        let [offset_value, len_value, literals_value] = [offset, len, literals].map(|[base, extra, ..]| (base + add(extra)) as u32);
                        let [literals_next, len_next, offset_next] = [literals, len, offset].map(|[_, _, next, bits]| next + add(bits));
                        let total: usize = [literals, len, offset].iter().map(|[_, extra, _, bits]| extra + bits).sum();
                        states = [literals_next, len_next, offset_next];
                        steps.push((Sequence { literals: literals_value, len: len_value, offset: offset_value }, states, total));
                    }
                    let (bytes, mut place) = backwards(random, &numbers);
                    let mut bits: usize = numbers.iter().map(|(_, bits)| bits).sum();
                    if is_broken {
                        let missing = random.below(bits / 8 + 1);
                        place.start += missing;
                        bits -= missing * 8;
                    }
                    streams.push((bytes, place));
                    expected.push(steps);
                    state.push((first, bits));
                }
                let mut output = vec![Sequence::default(); lanes * count];
                let start = output.as_mut_ptr();
                let mut all: Vec<Lane> = (0..lanes)
                    .map(|i| Lane {
                        stream: streams[i].0[streams[i].1.start - 7..].as_ptr(),
                        left: state[i].1 as u64,
                        states: state[i].0.map(|state| state as u64),
                        output: start.wrapping_add(i * count),
                    })
                    .collect();
                match &run {
                    Run::Machine(kernel) => _ = unsafe { kernel.function::<SequencesFn>()(table.as_ptr(), all.as_mut_ptr(), count) },
                    Run::Interpreter(function) => {
                        let mut memory = vec![range(&table), range(&all), range(&output)];
                        // They need something before the start, but not more.
                        memory.extend(streams.iter().map(|(bytes, place)| range(&bytes[place.start - 7..])));
                        unsafe { function.interpret(&[table.as_ptr() as u64, all.as_mut_ptr() as u64, count as u64], &memory) };
                    }
                }

                // The first one with too many bits, in the order in which they are decoded.
                let left = |step: usize, lane: usize| state[lane].1 as isize - expected[lane][..step].iter().map(|(_, _, total)| *total as isize).sum::<isize>();
                let stop = (0..count).flat_map(|step| (0..lanes).map(move |lane| (step, lane))).find(|(step, lane)| {
                    let total = expected[*lane][*step].2;
                    total > 56 || total as isize > left(*step, *lane)
                });
                for (i, (lane, steps)) in all.iter().zip(&expected).enumerate() {
                    let done = stop.map_or(count, |(step, lane)| step + (i < lane) as usize);
                    let name = format!("lane {i} of {lanes}, seed {seed}");
                    assert_eq!(lane.output, start.wrapping_add(i * count + done), "{name}");
                    assert!(output[i * count..][..done].iter().eq(steps[..done].iter().map(|(sequence, ..)| sequence)), "{name}");
                    let states = if done == 0 { state[i].0 } else { steps[done - 1].1 };
                    assert_eq!(lane.states, states.map(|state| state as u64), "{name}");
                    assert_eq!(lane.left as usize, state[i].1 - steps[..done].iter().map(|(_, _, total)| total).sum::<usize>(), "{name}");
                }
            }
        }
    }
}

// ---- Literals ----

/// Random codes for some symbols: for each of the numbers that the next bits can be, the symbol and the length of its code.
fn codes(random: &mut Random) -> Vec<(u8, usize)> {
    // Starts with a single code, and splits them.
    let mut lengths = vec![0];
    let most = [3, 20, 250][random.below(3)];
    let count = 2 + random.below(most);
    while lengths.len() < count {
        let i = random.below(lengths.len());
        if lengths[i] < PAIR_BITS {
            lengths[i] += 1;
            lengths.push(lengths[i]);
        }
    }
    lengths.sort();
    lengths.iter().rev().enumerate().flat_map(|(symbol, length)| vec![(symbol as u8 ^ 0x5a, *length); 1 << (PAIR_BITS - length)]).collect()
}

/// Four streams of random symbols, each with at least `count` of them.
fn literals(random: &mut Random, codes: &[(u8, usize)], count: usize) -> [(Vec<u8>, Vec<u8>, Range<usize>); 4] {
    from_fn(|_| {
        let (mut symbols, mut numbers) = (vec![], vec![]);
        for _ in 0..count {
            let number = random.below(codes.len());
            let (symbol, length) = codes[number];
            symbols.push(symbol);
            numbers.push(((number >> (PAIR_BITS - length)) as u64, length));
        }
        let (bytes, place) = backwards(random, &numbers);
        (symbols, bytes, place)
    })
}

fn stream(bytes: &[u8], place: &Range<usize>) -> Stream {
    let word = u64::from_le_bytes(bytes[place.end - 8..place.end].try_into().unwrap());
    Stream { bits: (word | 1) << (bytes[place.end - 1].leading_zeros() + 1), at: bytes[place.end - 8..].as_ptr() }
}

#[test]
fn decoding_single_symbols() {
    for blocks in 1..=2 {
        for run in Run::both(|| huffman(blocks)) {
            for seed in 0..run.tests() {
                let random = &mut Random(seed);
                let most = [10, 10, STRIDE / SYMBOLS][random.below(3)];
                let rounds = 1 + random.below(most);
                let all: Vec<_> = (0..blocks)
                    .map(|_| {
                        let codes = codes(random);
                        let table: Vec<u16> = codes.iter().map(|(symbol, length)| (*symbol as u16) << 8 | *length as u16).collect();
                        (table, literals(random, &codes, rounds * SYMBOLS))
                    })
                    .collect();
                let mut states: Vec<Huffman> = all
                    .iter()
                    .map(|(table, streams)| Huffman {
                        codes: table.as_ptr(),
                        shift: 64 - PAIR_BITS as u64,
                        streams: from_fn(|i| stream(&streams[i].1, &streams[i].2)),
                    })
                    .collect();
                let mut output = vec![0_u16; blocks * 4 * STRIDE];
                match &run {
                    Run::Machine(kernel) => _ = unsafe { kernel.function::<HuffmanFn>()(states.as_mut_ptr(), output.as_mut_ptr(), rounds) },
                    Run::Interpreter(function) => {
                        let mut memory = vec![range(&states), range(&output)];
                        memory.extend(all.iter().flat_map(|(table, streams)| streams.iter().map(|(_, bytes, _)| range(bytes)).chain([range(table)])));
                        unsafe { function.interpret(&[states.as_mut_ptr() as u64, output.as_mut_ptr() as u64, rounds as u64], &memory) };
                    }
                }
                for (i, (expected, ..)) in all.iter().flat_map(|(_, streams)| streams).enumerate() {
                    let symbols = output[i * STRIDE..][..expected.len()].iter().map(|code| (code >> 8) as u8);
                    assert!(symbols.eq(expected.iter().copied()), "stream {i} of {blocks} blocks, seed {seed}");
                }
            }
        }
    }
}

#[test]
fn decoding_pairs() {
    for blocks in 1..=2 {
        for run in Run::both(|| pair_huffman(blocks)) {
            for seed in 0..run.tests() {
                let random = &mut Random(seed);
                let rounds = 1 + random.below(20);
                let all: Vec<_> = (0..blocks)
                    .map(|_| {
                        let codes = codes(random);
                        // Any entry with room for a second symbol can have one, but doesn't have to.
                        let table: Vec<u32> = codes
                            .iter()
                            .enumerate()
                            .map(|(number, (symbol, length))| {
                                let (second, more) = codes[number << length & ((1 << PAIR_BITS) - 1)];
                                let is_pair = length + more <= PAIR_BITS && random.below(5) > 0;
                                if is_pair { pair([*symbol, second], 2, (length + more) as u32) } else { pair([*symbol, 0], 1, *length as u32) }
                            })
                            .collect();
                        (table, literals(random, &codes, rounds * MOST_IN_ROUND))
                    })
                    .collect();
                // As much room as the most symbols need, and nothing after that.
                let mut output = vec![0_u8; blocks * 4 * rounds * MOST_IN_ROUND];
                let start = output.as_mut_ptr();
                let place = |stream: usize| start.wrapping_add(stream * rounds * MOST_IN_ROUND);
                let mut states: Vec<PairHuffman> = all
                    .iter()
                    .enumerate()
                    .map(|(block, (table, streams))| PairHuffman {
                        pairs: table.as_ptr(),
                        streams: from_fn(|i| PairStream { stream: stream(&streams[i].1, &streams[i].2), output: place(block * 4 + i) }),
                    })
                    .collect();
                match &run {
                    Run::Machine(kernel) => _ = unsafe { kernel.function::<PairHuffmanFn>()(states.as_mut_ptr(), rounds) },
                    Run::Interpreter(function) => {
                        let mut memory = vec![range(&states), range(&output)];
                        memory.extend(all.iter().flat_map(|(table, streams)| streams.iter().map(|(_, bytes, _)| range(bytes)).chain([range(table)])));
                        unsafe { function.interpret(&[states.as_mut_ptr() as u64, rounds as u64], &memory) };
                    }
                }
                for (i, ((expected, ..), after)) in all.iter().flat_map(|(_, streams)| streams).zip(states.iter().flat_map(|state| &state.streams)).enumerate() {
                    let count = after.output as usize - place(i) as usize;
                    assert!((rounds * 4..=rounds * MOST_IN_ROUND).contains(&count));
                    assert!(output[i * rounds * MOST_IN_ROUND..][..count] == expected[..count], "stream {i} of {blocks} blocks, seed {seed}");
                }
            }
        }
    }
}
