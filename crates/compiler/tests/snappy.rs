//! Runs the Snappy decompressors on random elements of all kinds, in the interpreter to check what
//! memory they access, and as machine code.

use backend::{Kernel, Pool};
use compiler::{FIRST_CHUNK, SNAPPY_SLACK, SNAPPY_TAIL, Snappy, SnappyFn, SnappyState, SnappyTables};
use std::{mem::MaybeUninit, ops::Range};

/// SplitMix64.
struct Random(u64);

impl Random {
    fn next(&mut self) -> u64 {
        self.0 = self.0.wrapping_add(0x9e3779b97f4a7c15);
        let z = (self.0 ^ self.0 >> 30).wrapping_mul(0xbf58476d1ce4e5b9);
        let z = (z ^ z >> 27).wrapping_mul(0x94d049bb133111eb);
        z ^ z >> 31
    }

    fn within(&mut self, range: Range<usize>) -> usize {
        range.start + self.next() as usize % range.len()
    }

    fn chance(&mut self, percent: usize) -> bool {
        self.within(0..100) < percent
    }
}

/// What a stream mostly consists of, in percent.
#[derive(Clone, Copy, Debug)]
struct Mix {
    literals: usize,
    /// Copies from less than 20 bytes back.
    near: usize,
    /// Elements of more than 16 bytes.
    long: usize,
    /// Literals of more than 60 bytes, and copies with an offset of 4 bytes.
    special: usize,
}

#[derive(Default)]
struct Stream {
    input: Vec<u8>,
    output: Vec<u8>,
    /// Where each element starts in both.
    elements: Vec<(usize, usize)>,
}

impl Stream {
    fn new(random: &mut Random, mix: Mix, elements: usize) -> Self {
        let mut stream = Stream::default();
        stream.literal(random, 16);
        for _ in 0..elements {
            let len = if random.chance(mix.long) { random.within(1..65) } else { random.within(1..17) };
            let special = random.chance(mix.special);
            if random.chance(mix.literals) {
                let len = match (special, random.within(0..20)) {
                    (false, _) => len.min(60),
                    (true, 0) => random.within(60_000..70_000),
                    (true, 1..5) => random.within(900..1100),
                    (true, _) => random.within(61..400),
                };
                stream.literal(random, len);
            } else {
                let most = stream.output.len().min(if random.chance(mix.near) { 20 } else { 65_535 });
                let offset = random.within(1..most + 1);
                stream.copy(random, offset, len, special);
            }
        }
        stream
    }

    fn literal(&mut self, random: &mut Random, len: usize) {
        self.elements.push((self.input.len(), self.output.len()));
        let bytes: Vec<u8> = (0..len).map(|_| random.next() as u8).collect();
        let code = len - 1;
        match code {
            0..60 => self.input.push((code as u8) << 2),
            60..0x100 => self.input.extend([60 << 2, code as u8]),
            0x100..0x10000 => self.input.extend([61 << 2, code as u8, (code >> 8) as u8]),
            _ => self.input.extend([62 << 2, code as u8, (code >> 8) as u8, (code >> 16) as u8]),
        }
        self.input.extend(&bytes);
        self.output.extend(&bytes);
    }

    fn copy(&mut self, random: &mut Random, offset: usize, len: usize, long_offset: bool) {
        self.elements.push((self.input.len(), self.output.len()));
        let code = (len as u8 - 1) << 2;
        if long_offset {
            self.input.push(code | 3);
            self.input.extend((offset as u32).to_le_bytes());
        } else if (4..12).contains(&len) && offset < 2048 && random.chance(90) {
            self.input.extend([(offset >> 8 << 5) as u8 | (len as u8 - 4) << 2 | 1, offset as u8]);
        } else {
            self.input.push(code | 2);
            self.input.extend((offset as u16).to_le_bytes());
        }
        (0..len).for_each(|_| self.output.push(self.output[self.output.len() - offset]));
    }
}

fn range(bytes: &[u8]) -> Range<usize> {
    let range = bytes.as_ptr_range();
    range.start as usize..range.end as usize
}

/// The kernels' tables are static, so they are close to this.
static STATIC: u8 = 0;

/// Everything that a kernel may access.
fn memory(state: &SnappyState, tables: &MaybeUninit<SnappyTables>, input: &[u8], output: &[u8]) -> [Range<usize>; 5] {
    let one = |start: usize, len: usize| start..start + len;
    [
        range(input),
        range(output),
        one(state as *const _ as usize, size_of::<SnappyState>()),
        one(tables.as_ptr() as usize, size_of::<SnappyTables>()),
        one(&raw const STATIC as usize - (16 << 20), 32 << 20),
    ]
}

/// Runs a kernel on the whole stream, and takes over where it asks for that.
fn check(stream: &Stream, mut kernel: impl FnMut(&mut SnappyState, &mut SnappyTables, &[Range<usize>]) -> u64, name: &str) {
    let mut input = stream.input.clone();
    input.extend([0xdd; 64]);
    let mut output = vec![0xee; stream.output.len() + SNAPPY_SLACK];
    let start = output.as_mut_ptr();
    let mut tables = MaybeUninit::<SnappyTables>::uninit();

    // The first element is a literal of 16 bytes.
    unsafe { start.copy_from_nonoverlapping(stream.output.as_ptr(), 16) };
    let input_end = input.as_ptr().wrapping_add(stream.input.len());
    let mut state = SnappyState {
        input: input.as_ptr().wrapping_add(17),
        input_end,
        output: start.wrapping_add(16),
        output_end: start.wrapping_add(stream.output.len()),
        chunk: FIRST_CHUNK,
    };
    let mut checked = 0;
    loop {
        let memory = memory(&state, &tables, &input, &output);
        let result = kernel(&mut state, unsafe { tables.assume_init_mut() }, &memory);
        let at = (state.input as usize - input.as_ptr() as usize, state.output as usize - start as usize);
        let new = unsafe { std::slice::from_raw_parts(start.add(checked), at.1 - checked) };
        let wrong = new.iter().zip(&stream.output[checked..]).position(|(a, b)| a != b);
        assert!(wrong.is_none(), "{name}: wrong output {wrong:?} bytes after {checked}, now at {at:?}");
        checked = at.1;
        if state.input == input_end {
            assert_eq!(checked, stream.output.len(), "{name}");
            return;
        }
        let element = stream.elements.binary_search(&at).unwrap_or_else(|_| panic!("{name}: no element starts at {at:?}"));
        if result == 0 {
            assert!(stream.input.len() - at.0 <= SNAPPY_TAIL, "{name} stopped too early, at {at:?}");
            return;
        }
        let tag = stream.input[at.0];
        assert!(tag & 3 == 3 || tag & 3 == 0 && tag >> 2 > 60, "{name} can't handle {tag:#x}");
        let end = (stream.input.len(), stream.output.len());
        let next = stream.elements.get(element + 1).copied().unwrap_or(end);
        unsafe { state.output.copy_from_nonoverlapping(stream.output[at.1..].as_ptr(), next.1 - at.1) };
        state.input = input.as_ptr().wrapping_add(next.0);
        state.output = start.wrapping_add(next.1);
        if next == end {
            return;
        }
    }
}

const MIXES: [Mix; 7] = [
    Mix { literals: 50, near: 0, long: 0, special: 0 },
    Mix { literals: 50, near: 100, long: 0, special: 0 },
    Mix { literals: 30, near: 50, long: 50, special: 0 },
    Mix { literals: 20, near: 5, long: 100, special: 1 },
    Mix { literals: 0, near: 20, long: 20, special: 0 },
    Mix { literals: 100, near: 0, long: 50, special: 5 },
    Mix { literals: 50, near: 30, long: 30, special: 20 },
];

fn streams(elements: usize) -> Vec<(Mix, Stream)> {
    let stream = |(i, mix): (usize, &Mix)| (*mix, Stream::new(&mut Random((elements * 10 + i) as u64), *mix, elements));
    MIXES.iter().enumerate().map(stream).collect()
}

/// Runs a function on every variant, each in its own thread.
fn for_each_variant(run: impl Fn(Snappy) + Sync) {
    let run = &run;
    std::thread::scope(|scope| Snappy::ALL.into_iter().for_each(|variant| _ = scope.spawn(move || run(variant))));
}

#[test]
fn stays_within_its_memory() {
    for_each_variant(|variant| {
        let function = variant.generate();
        for (mix, stream) in [100, 3000].into_iter().flat_map(streams) {
            let run = |state: &mut SnappyState, tables: &mut SnappyTables, memory: &[Range<usize>]| unsafe {
                function.interpret(&[state as *mut _ as u64, tables as *mut _ as u64], memory)
            };
            check(&stream, run, &format!("{variant:?} on {mix:?}"));
        }
    });
}

#[test]
fn machine_code() {
    for_each_variant(|variant| {
        let kernel = Kernel::new(&variant.generate().allocate(Pool::ALL));
        let run = unsafe { kernel.function::<SnappyFn>() };
        // Many short ones, because the end of a page is special.
        for (mix, stream) in (0..500).chain([1000, 100_000]).flat_map(streams) {
            check(&stream, |state, tables, _| unsafe { run(state, tables) }, &format!("{variant:?} on {mix:?}"));
        }
        // The largest elements that aren't special, in chunks of all lengths.
        for seed in 0..5000 {
            let random = &mut Random(seed);
            let mut stream = Stream::default();
            stream.literal(random, 16);
            for _ in 0..random.within(5..20) {
                let len = random.within(50..61);
                stream.literal(random, len);
            }
            check(&stream, |state, tables, _| unsafe { run(state, tables) }, &format!("{variant:?} on large literals {seed}"));
        }
    });
}

/// Kernels stop at pages that have more output than they claim, or that end in the middle of an
/// element, before they access anything they shouldn't.
#[test]
fn invalid_lengths() {
    let random = &mut Random(1);
    let mut literals = Stream::default();
    (0..100).for_each(|_| literals.literal(random, 1000));
    let mut huge = Stream::default();
    (0..3).for_each(|_| huge.literal(random, 60_000));
    let mut all: Vec<Stream> = streams(3000).into_iter().map(|(_, stream)| stream).collect();
    all.extend([literals, huge]);

    let run = |variant: Snappy, input: &[u8], output_len: usize| {
        let input_end = input.len();
        let input = [input, &[0xdd; 64]].concat();
        let mut output = vec![0; output_len + SNAPPY_SLACK];
        let out = output.as_mut_ptr();
        let mut tables = MaybeUninit::<SnappyTables>::uninit();
        // The first literal is skipped, as if it had been written already.
        let mut state = SnappyState {
            input: input.as_ptr(),
            input_end: input[input_end..].as_ptr(),
            output: out.wrapping_add(16),
            output_end: out.wrapping_add(output_len),
            chunk: FIRST_CHUNK,
        };
        let memory = memory(&state, &tables, &input, &output);
        unsafe { variant.generate().interpret(&[&raw mut state as u64, tables.as_mut_ptr() as u64], &memory) }
    };
    for_each_variant(|variant| {
        for stream in &all {
            let second = stream.elements[1].0;
            for len in [16, 1000, stream.output.len() / 2] {
                // Long literals can stop it earlier.
                assert_eq!(run(variant, &stream.input[second..], len), 1, "{variant:?}");
            }
            // In the stream of literals, the second length ends in the last literal.
            for len in [stream.input.len() / 2, stream.input.len() - 503, stream.input.len() - 1] {
                run(variant, &stream.input[second..len], stream.output.len());
            }
        }
    });

    // The most output that a chunk can have: only the longest copies, and then a literal. The first chunks
    // are smaller, so this looks for the end of the third one.
    for_each_variant(|variant| {
        for copies in 1270..1290 {
            let random = &mut Random(1);
            let mut stream = Stream::default();
            stream.literal(random, 16);
            (0..copies).for_each(|_| stream.copy(random, 16, 64, false));
            stream.literal(random, 1024);
            (0..100).for_each(|_| stream.copy(random, 16, 64, false));
            for copies_before in 596..603 {
                run(variant, &stream.input[17..], 16 + copies_before * 64);
            }
        }
    });
}
