//! Runs the kernels for DEFLATE on random data, in the interpreter to check what memory they access, and as machine code. How they work together is tested in the runtime, with real files.

use backend::{Function, Kernel, Pool};
use kernels::{
    generate::deflate::{COPY_SLACK, Copier, CopyFn, Copying, DISTANCE_BITS, DecodeFn, Decoding, Distance, LONGEST, Missing, PARTS, SYMBOL_BITS, Symbol, TRACE_SLACK, Token, TraceFn, Tracing, WINDOW, copier, decoder, tracer},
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
}

fn range<T>(values: &[T]) -> Range<usize> {
    let range = values.as_ptr_range();
    range.start as usize..range.end as usize
}

fn one<T>(value: &T) -> Range<usize> {
    range(std::slice::from_ref(value))
}

/// The kernels' tables are static, so they are close to this.
static STATIC: u8 = 0;

fn statics() -> Range<usize> {
    let near = &raw const STATIC as usize;
    near - (16 << 20)..near + (16 << 20)
}

fn both(generate: impl Fn() -> Function) -> (Function, Kernel) {
    (generate(), Kernel::new(&generate().allocate(Pool::ALL)))
}

// ---- Decoding ----

/// What bits stand for: up to three literals, and then maybe a copy.
#[derive(Clone, Debug, PartialEq)]
struct Expected {
    literals: Vec<u8>,
    /// The length and the distance.
    copy: Option<(usize, usize)>,
}

/// Tables where every code has as many bits as it says, and the bits for them. Codes are numbers that select an entry directly, so all of them are as long as an index of the first table,
/// or longer.
struct Tables {
    symbol_bits: u32,
    distance_bits: u32,
    symbols: Vec<Symbol>,
    distances: Vec<Distance>,
    /// What each of the first entries stands for, the additional bits of its length and its number of bits. `None` in the second table.
    of_symbols: Vec<Option<(Expected, usize, u32)>>,
}

const SECOND_BITS: u32 = 3;

fn tables(random: &mut Random) -> Tables {
    let [symbol_bits, distance_bits] = [SYMBOL_BITS, DISTANCE_BITS].map(|bits| *bits.start() + random.below(bits.clone().count()) as u32);
    let (mut symbols, mut of_symbols) = (vec![], vec![]);
    let any = |random: &mut Random, bits: u32| {
        let literals: Vec<u8> = (0..random.below(4)).map(|_| random.next() as u8).collect();
        let mut symbol = Symbol::default();
        for (i, literal) in literals.iter().enumerate() {
            symbol = if i == 0 { Symbol::literal(*literal).with_code(1) } else { symbol.then(Symbol::literal(*literal).with_code(1)) };
        }
        let used = literals.len() as u32;
        // Without literals, there has to be a copy.
        let has_copy = literals.is_empty() || random.below(3) > 0;
        if !has_copy {
            // The rest belongs to the last literal.
            let last = Symbol::default().with_code(bits - used);
            return (symbol.then(last), Expected { literals, copy: None }, 0, 0);
        }
        let more = random.below(6);
        let smallest = 3 + random.below(LONGEST - 3 - 31);
        let copy = Symbol::length(smallest, more as u32).with_code(bits - used);
        let symbol = if literals.is_empty() { copy } else { symbol.then(copy) };
        (symbol, Expected { literals, copy: Some((smallest, 0)) }, smallest, more)
    };
    let first = 1usize << symbol_bits;
    let mut second = vec![];
    for _ in 0..first {
        if random.below(20) == 0 {
            symbols.push(Symbol::second(first + second.len(), SECOND_BITS));
            of_symbols.push(None);
            second.extend((0..1 << SECOND_BITS).map(|_| any(random, symbol_bits + SECOND_BITS)));
        } else {
            let (symbol, expected, _, more) = any(random, symbol_bits);
            symbols.push(symbol);
            of_symbols.push(Some((expected, more, symbol_bits)));
        }
    }
    for (symbol, expected, _, more) in second {
        symbols.push(symbol);
        of_symbols.push(Some((expected, more, symbol_bits + SECOND_BITS)));
    }
    let first = 1usize << distance_bits;
    let mut distances: Vec<Distance> = vec![];
    let mut second = vec![];
    let any = |random: &mut Random, bits: u32| {
        let more = random.below(14) as u32;
        Distance::new(1 + random.below(WINDOW - (1 << more)), more).with_code(bits)
    };
    for _ in 0..first {
        if random.below(20) == 0 && second.len() < 80 {
            distances.push(Distance::second(first + second.len(), SECOND_BITS));
            second.extend((0..1 << SECOND_BITS).map(|_| any(random, distance_bits + SECOND_BITS)));
        } else {
            distances.push(any(random, distance_bits));
        }
    }
    distances.extend(second);
    Tables { symbol_bits, distance_bits, symbols, distances, of_symbols }
}

impl Tables {
    /// Decoding that starts at these bits.
    fn decoding(&self, input: &[u8], starts: &[u64]) -> Decoding {
        Decoding {
            input: input.as_ptr(),
            symbols: self.symbols.as_ptr(),
            distances: self.distances.as_ptr(),
            symbol_bits: self.symbol_bits as u64,
            distance_bits: self.distance_bits as u64,
            at: from_fn(|part| starts[part.min(starts.len() - 1)]),
        }
    }
}

/// The next bits, for a simple version of the kernel.
fn bits(input: &[u8], at: &mut u64, count: u32) -> usize {
    let all = (0..count as u64).fold(0, |all, i| all | (input[((*at + i) / 8) as usize] as usize >> ((*at + i) % 8) & 1) << i);
    *at += count as u64;
    all
}

fn simple(tables: &Tables, input: &[u8], at: &mut u64) -> Expected {
    let start = *at;
    let first = bits(input, at, tables.symbol_bits);
    let place = if tables.of_symbols[first].is_some() { first } else {
        let next = bits(input, at, SECOND_BITS);
        // Second tables come in the same order.
        let number = tables.of_symbols[..first].iter().filter(|symbol| symbol.is_none()).count();
        (1 << tables.symbol_bits) + (number << SECOND_BITS) + next
    };
    let (mut expected, more, used) = tables.of_symbols[place].clone().unwrap();
    assert_eq!(*at - start, used as u64);
    let Some((length, distance)) = &mut expected.copy else { return expected };
    *length += bits(input, at, more as u32);
    let first = bits(input, at, tables.distance_bits);
    let entry = tables.distances[first];
    // What the entries are made from is in there.
    let of = |entry: Distance| ((entry.0 >> 16 & 0xffff) as usize, (entry.0 & 0xff) as u32 - (entry.0 >> 8 & 63) as u32);
    let entry = if entry.0 >> 32 & 1 == 0 { entry } else { tables.distances[(entry.0 >> 16 & 0x3ff) as usize + bits(input, at, SECOND_BITS)] };
    let (smallest, more) = of(entry);
    *distance = smallest + bits(input, at, more);
    expected
}

#[test]
fn decoding() {
    let random = &mut Random(1);
    for parts in 1..=PARTS {
        let (function, kernel) = both(|| decoder(parts));
        for round in 0..150 {
            let tables = tables(random);
            let rounds = 1 + random.below(60);
            let input: Vec<u8> = (0..parts * rounds * 8 + 64).map(|_| random.next() as u8).collect();
            let starts: Vec<u64> = (0..parts).map(|part| (part * rounds * 64 + random.below(64)) as u64).collect();
            let mut expected = vec![];
            let mut ends = starts.clone();
            for _ in 0..rounds {
                expected.extend(ends.iter_mut().map(|end| (*end, simple(&tables, &input, end))));
            }
            for is_machine in [false, true] {
                let mut state = tables.decoding(&input, &starts);
                let mut tokens = vec![Token(u64::MAX); parts * rounds];
                let arguments = [&raw mut state as u64, tokens.as_mut_ptr() as u64, rounds as u64];
                let left = if is_machine { unsafe { kernel.function::<DecodeFn>()(&mut state, tokens.as_mut_ptr(), rounds) } } else {
                    if round > 10 {
                        continue;
                    }
                    unsafe { function.interpret(&arguments, &[range(&input), range(&tokens), one(&state), range(&tables.symbols), range(&tables.distances)]) }
                };
                assert_eq!(left, 0);
                for (token, (at, expected)) in tokens.iter().zip(&expected) {
                    assert_eq!(token.missing(), None);
                    let own = Expected { literals: token.literals()[..token.count()].to_vec(), copy: (token.length() > 0).then(|| (token.length(), token.distance())) };
                    assert_eq!((token.place(), own), (at % Token::PLACES, expected.clone()));
                }
                assert_eq!(state.at[..parts], ends);
            }
        }
    }
}

/// It stops at the end of a block, and at codes that nothing has.
#[test]
fn stopping() {
    let random = &mut Random(2);
    for parts in 1..=PARTS {
        let (_, kernel) = both(|| decoder(parts));
        for _ in 0..500 {
            let mut tables = tables(random);
            let rounds = 40;
            let input: Vec<u8> = (0..parts * rounds * 8 + 64).map(|_| random.next() as u8).collect();
            // A few symbols, and also some that take two lookups.
            let len = tables.symbols.len();
            let places = random.below(len / 50);
            let is_end = random.below(2) == 0;
            for _ in 0..places {
                tables.symbols[random.below(len)] = if is_end { Symbol::end().with_code(9) } else { Symbol::BROKEN };
            }
            for _ in 0..random.below(3) {
                tables.distances[random.below(1 << tables.distance_bits)] = Distance::BROKEN;
            }
            let starts: Vec<u64> = (0..parts).map(|part| (part * rounds * 64) as u64).collect();
            let mut state = tables.decoding(&input, &starts);
            let mut tokens = vec![Token(u64::MAX); parts * rounds];
            let left = unsafe { kernel.function::<DecodeFn>()(&mut state, tokens.as_mut_ptr(), rounds) } as usize;
            let done = rounds - left;
            assert!(tokens[..done * parts].iter().all(|token| token.missing().is_none()));
            for part in 0..parts {
                // Everything before that is right, and each token says where it is.
                let mut at = starts[part];
                for token in tokens[part..].iter().step_by(parts).take(done) {
                    assert_eq!(token.place(), at % Token::PLACES);
                    at += simple_len(&tables, &input, at);
                }
                if left == 0 {
                    assert_eq!(state.at[part], at);
                    continue;
                }
                let last = tokens[done * parts + part];
                assert_eq!(last.place(), at % Token::PLACES);
                match last.missing() {
                    None => assert_eq!(state.at[part], at + simple_len(&tables, &input, at)),
                    Some(Missing::End { bits }) => assert!(bits == 9 && is_end && state.at[part] == at),
                    Some(Missing::Broken) => assert!(state.at[part] >= at),
                }
            }
            assert_eq!(left > 0, left > 0 && tokens[done * parts..][..parts].iter().any(|token| token.missing().is_some()));
        }
    }
}

/// How many bits come before the next token.
fn simple_len(tables: &Tables, input: &[u8], at: u64) -> u64 {
    let mut end = at;
    simple(tables, input, &mut end);
    end - at
}

// ---- Copying ----

fn token(literals: &[u8], length: usize, distance: usize, others: u64) -> Token {
    let bytes = literals.iter().rev().fold(0u64, |all, byte| all << 8 | *byte as u64);
    Token(distance as u64 | bytes << 18 | (literals.len() as u64) << 42 | (length as u64) << 44 | others << 53)
}

#[test]
fn copying() {
    let random = &mut Random(3);
    for number in 0..Copier::COUNT {
        let which = Copier { is_long: number & 2 > 0, is_checked: number & 1 > 0 };
        assert_eq!(which.number(), number);
        let (function, kernel) = both(|| copier(which));
        for round in 0..2000 {
            let (count, stride) = (1 + random.below(40), 1 + random.below(4));
            // Everything before the start is there, but only the unchecked ones may use it.
            let before = random.below(300);
            let mut start: Vec<u8> = (0..WINDOW).map(|_| random.next() as u8).collect();
            let mut tokens = vec![Token(u64::MAX); (count - 1) * stride + 1];
            let mut expected = start.clone();
            let mut is_broken = false;
            let (longest, farthest) = ([4, 16, 40, 258][random.below(4)], [8, 40, 400, WINDOW][random.below(4)]);
            for i in 0..count {
                let literals: Vec<u8> = (0..random.below(4)).map(|_| random.next() as u8).collect();
                expected.extend(&literals);
                let length = if random.below(4) == 0 { 0 } else { 3 + random.below(longest - 2) };
                let distance = 1 + random.below(farthest);
                if length > 0 {
                    is_broken |= distance > before + expected.len() - WINDOW;
                    for _ in 0..length {
                        expected.push(expected[expected.len() - distance]);
                    }
                }
                tokens[i * stride] = token(&literals, length, distance, random.next() & 0x7ff);
            }
            let len = expected.len();
            start.resize(len + COPY_SLACK, 0x55);
            for is_machine in [false, true] {
                if !is_machine && round > 60 {
                    continue;
                }
                let mut output = start.clone();
                let mut state = Copying { tokens: tokens.as_ptr(), output: unsafe { output.as_mut_ptr().add(WINDOW) }, start: unsafe { output.as_ptr().add(WINDOW - before) } };
                let arguments = [&raw mut state as u64, count as u64, 8 * stride as u64];
                let result = if is_machine { unsafe { kernel.function::<CopyFn>()(&mut state, count, 8 * stride) } } else {
                    unsafe { function.interpret(&arguments, &[range(&tokens), range(&output), one(&state), statics()]) }
                };
                assert_eq!(result, (which.is_checked && is_broken) as u64);
                if result == 0 {
                    assert_eq!(state.output as usize - output.as_ptr() as usize, len);
                    assert!(output[..len] == expected[..], "{which:?}");
                }
            }
        }
    }
}

/// The same with 16 bits for each byte. Those before the start can be anything.
#[test]
fn tracing() {
    let random = &mut Random(4);
    let kernels = [false, true].map(|is_long| both(|| tracer(is_long)));
    for round in 0..5000 {
        let (function, kernel) = &kernels[round % 2];
        let (count, stride) = (1 + random.below(40), 1 + random.below(5));
        let mut start: Vec<u16> = (0..WINDOW).map(|_| random.next() as u16).collect();
        let mut tokens = vec![Token(u64::MAX); (count - 1) * stride + 1];
        let mut expected = start.clone();
        let (longest, farthest) = ([4, 16, 40, 258][random.below(4)], [3, 16, 40, 400, WINDOW][random.below(5)]);
        for i in 0..count {
            let literals: Vec<u8> = (0..random.below(4)).map(|_| random.next() as u8).collect();
            expected.extend(literals.iter().map(|byte| *byte as u16));
            let length = if random.below(4) == 0 { 0 } else { 3 + random.below(longest - 2) };
            let distance = 1 + random.below(farthest);
            (0..length).for_each(|_| expected.push(expected[expected.len() - distance]));
            tokens[i * stride] = token(&literals, length, distance, random.next() & 0x7ff);
        }
        let len = expected.len();
        start.resize(len + TRACE_SLACK, 0x5555);
        for is_machine in [false, true] {
            if !is_machine && round > 100 {
                continue;
            }
            let mut output = start.clone();
            let mut state = Tracing { tokens: tokens.as_ptr(), output: unsafe { output.as_mut_ptr().add(WINDOW) } };
            let arguments = [&raw mut state as u64, count as u64, 8 * stride as u64];
            if is_machine { unsafe { kernel.function::<TraceFn>()(&mut state, count, 8 * stride) } } else {
                unsafe { function.interpret(&arguments, &[range(&tokens), range(&output), one(&state), statics()]) }
            };
            assert_eq!((state.output as usize - output.as_ptr() as usize) / 2, len);
            assert!(output[..len] == expected[..]);
        }
    }
}
