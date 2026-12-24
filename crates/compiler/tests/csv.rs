//! Compares the kernels that find lines and columns in CSV files with a simple version, which looks at one byte after the other.

use backend::{Function, Kernel, Pool};
use compiler::csv::*;
use std::ops::Range;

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

    fn pick<T: Clone>(&mut self, from: &[T]) -> T {
        from[self.below(from.len())].clone()
    }
}

fn range<T>(of: &[T]) -> Range<usize> {
    of.as_ptr() as usize..of.as_ptr() as usize + size_of_val(of)
}

fn one<T>(of: &T) -> Range<usize> {
    range(std::slice::from_ref(of))
}

/// Either machine code or the interpreter, which also checks that no other memory is used.
enum Runner {
    Machine(Kernel),
    Interpreter(Function),
}

impl Runner {
    fn both(code: impl Fn() -> Function) -> [Runner; 2] {
        [Runner::Machine(Kernel::new(&code().allocate(Pool::ALL))), Runner::Interpreter(code())]
    }

    fn run<F: Copy>(&self, call: impl FnOnce(F) -> u64, arguments: &[u64], memory: &[Range<usize>]) -> u64 {
        match self {
            Runner::Machine(kernel) => call(unsafe { kernel.function::<F>() }),
            Runner::Interpreter(code) => unsafe { code.interpret(arguments, memory) },
        }
    }
}

const DELIMITER: u8 = b',';

/// A file with short and long values, some of them in quotes, and quotes in places where they don't belong.
fn file(random: &mut Random, len: usize) -> Vec<u8> {
    let mut file = vec![];
    let quotes = random.pick(&[0, 1, 10, 40]);
    let long = random.pick(&[3, 20, 200]);
    while file.len() < len {
        let text = |random: &mut Random| "abcdefgh".repeat(long / 8 + 1)[..random.below(long)].to_string();
        match random.below(100) {
            i if i < quotes => match random.below(4) {
                0 => file.push(b'"'),
                1 => file.extend(b"\"\""),
                _ => file.extend(format!("\"{},{}\n\"\"{}\"", text(random), text(random), text(random)).bytes()),
            },
            i if i < 50 => file.extend(text(random).bytes()),
            i if i < 90 => file.push(DELIMITER),
            i if i < 92 => file.push(b'\r'),
            _ => file.push(b'\n'),
        }
    }
    file.truncate(len);
    file
}

/// What the marks should be.
#[derive(Clone, Copy, Debug, PartialEq)]
enum State {
    Start,
    Inside,
    Quoted,
    AfterQuote,
}

impl State {
    fn next(self, byte: u8) -> State {
        match (self, byte) {
            (State::Quoted, b'"') => State::AfterQuote,
            (State::Quoted, _) | (State::Start | State::AfterQuote, b'"') => State::Quoted,
            (_, DELIMITER | b'\n') => State::Start,
            _ => State::Inside,
        }
    }

    fn before(self) -> Before {
        Before { quoted: if self == State::Quoted { u64::MAX } else { 0 }, ends: ((self == State::Start || self == State::AfterQuote) as u64) << 63 }
    }
}

fn is_set(marks: &[u64], at: usize) -> bool {
    marks[at / 64] >> (at % 64) & 1 == 1
}

/// The marks of a file that starts in some state, and the state after each byte.
fn simple_marks(file: &[u8], mut state: State) -> (Vec<bool>, Vec<bool>, Vec<State>) {
    let (mut separators, mut breaks, mut states) = (vec![], vec![], vec![]);
    for byte in file {
        let is_plain = state != State::Quoted;
        separators.push(is_plain && matches!(*byte, DELIMITER | b'\n'));
        breaks.push(is_plain && *byte == b'\n');
        state = state.next(*byte);
        states.push(state);
    }
    (separators, breaks, states)
}

#[test]
fn marks() {
    let random = &mut Random(1);
    let markers = [false, true].map(|separators| (separators, Runner::both(|| Marker { delimiter: DELIMITER, separators }.generate())));
    let unquoters = Runner::both(unquote);
    for round in 0..600 {
        let steps = random.pick(&[1, 2, 5, 30]);
        let mut file = file(random, steps * MARKED_AT_ONCE);
        file.shrink_to_fit();
        let first_quote = file.iter().position(|byte| *byte == b'"').map_or(steps, |at| at / MARKED_AT_ONCE);
        for (with_separators, marker) in &markers {
            for i in 0..if round < 60 { 2 } else { 1 } {
                let mut marks = [(); 3].map(|()| vec![u64::MAX; 2 * steps]);
                let [separators, breaks, quotes] = &mut marks;
                let marked = Marked { bytes: file.as_ptr(), separators: separators.as_mut_ptr(), breaks: breaks.as_mut_ptr(), quotes: quotes.as_mut_ptr() };
                let memory = [range(&file), range(separators), range(breaks), range(quotes), one(&marked)];
                let first = marker[i].run::<MarkFn>(|mark| unsafe { mark(&marked, steps) }, &[&raw const marked as u64, steps as u64], &memory);
                assert_eq!(first as usize, first_quote);
                for (at, byte) in file.iter().enumerate() {
                    let has_quotes = at / MARKED_AT_ONCE >= first_quote;
                    assert_eq!(is_set(breaks, at), *byte == b'\n');
                    assert!(is_set(separators, at) == matches!(*byte, DELIMITER | b'\n') || !with_separators && !has_quotes);
                    assert!(is_set(quotes, at) == (*byte == b'"') || !has_quotes);
                }
                if first_quote > 0 {
                    continue;
                }

                // The marks that are left, for each way to start. That can happen in the same place.
                for state in [State::Start, State::Inside, State::Quoted, State::AfterQuote] {
                    let (expected_separators, expected_breaks, states) = simple_marks(&file, state);
                    let mut left = [separators.clone(), breaks.clone()];
                    let [separators_left, breaks_left] = &mut left;
                    let in_place = random.below(2) == 0;
                    let (from_separators, from_breaks) = if in_place { (&*separators_left, &*breaks_left) } else { (&*separators, &*breaks) };
                    let unquoted = Unquoted {
                        separators: from_separators.as_ptr(),
                        breaks: from_breaks.as_ptr(),
                        quotes: quotes.as_ptr(),
                        separators_left: separators_left.as_mut_ptr(),
                        breaks_left: breaks_left.as_mut_ptr(),
                    };
                    let mut before = state.before();
                    let memory = [range(separators), range(breaks), range(quotes), range(separators_left), range(breaks_left), one(&unquoted), one(&before)];
                    let pointer = &raw mut before;
                    let arguments = [&raw const unquoted as u64, 2 * steps as u64, pointer as u64];
                    unquoters[i].run::<UnquoteFn>(|unquote| unsafe { unquote(&unquoted, 2 * steps, pointer) }, &arguments, &memory);
                    let context = || format!("{:?} from {state:?}", String::from_utf8_lossy(&file));
                    for at in 0..file.len() {
                        assert_eq!((is_set(separators_left, at), is_set(breaks_left, at)), (expected_separators[at], expected_breaks[at]), "{at} in {}", context());
                    }
                    let last = states[file.len() - 1];
                    assert_eq!(before.quoted, last.before().quoted, "{}", context());
                    // The last number also says it for the bytes before.
                    for back in 0..64 {
                        let state = states[file.len() - 1 - back];
                        assert!(state == State::Quoted || before.ends >> (63 - back) & 1 == state.before().ends >> 63, "{back} in {}", context());
                    }
                }
            }
        }
    }
}

/// Marks for a file without quotes, as bits, and with separators after the end.
fn bits(marks: impl Iterator<Item = bool>, after: usize) -> Vec<u64> {
    let marks: Vec<bool> = marks.collect();
    let mut bits: Vec<u64> = marks.chunks(64).map(|marks| marks.iter().rev().fold(0, |bits, mark| bits << 1 | *mark as u64)).collect();
    if after > 0 && marks.len() % 64 > 0 {
        *bits.last_mut().unwrap() |= u64::MAX << (marks.len() % 64);
    }
    bits.extend(vec![u64::MAX; after]);
    bits.shrink_to_fit();
    bits
}

/// The start and the line break of each line.
fn simple_lines(file: &[u8], from: usize, with_empty: bool) -> Vec<(u32, u32)> {
    let mut start = from;
    let mut lines = vec![];
    for at in (from..file.len()).filter(|at| file[*at] == b'\n') {
        if with_empty || !matches!(&file[start..at], b"" | b"\r") {
            lines.push((start as u32, at as u32));
        }
        start = at + 1;
    }
    lines
}

#[test]
fn finds_lines() {
    let random = &mut Random(2);
    let kernels = [false, true].map(|with_empty| (with_empty, Runner::both(|| lines(with_empty))));
    for round in 0..500 {
        let len = random.pick(&[1, 60, 64, 1000, 5000]);
        let len = 1 + random.below(len);
        let mut file = file(random, len);
        file.push(b'\n');
        file.shrink_to_fit();
        let breaks = bits(file.iter().map(|byte| *byte == b'\n'), 0);
        let from = random.below(file.len());
        for (with_empty, kernels) in &kernels {
            let expected = simple_lines(&file, from, *with_empty);
            for kernel in &kernels[..if round < 100 { 2 } else { 1 }] {
                // Some at a time, until there are no more.
                let most = random.pick(&[1, 7, 2048]);
                let (mut found, mut from) = (vec![], from as u64);
                while from < file.len() as u64 {
                    let (mut starts, mut ends) = (vec![0u32; most], vec![0u32; most]);
                    let mut search =
                        LineSearch { bytes: file.as_ptr(), breaks: breaks.as_ptr(), from, to: file.len() as u64, starts: starts.as_mut_ptr(), ends: ends.as_mut_ptr() };
                    let memory = [range(&file), range(&breaks), range(&starts), range(&ends), one(&search)];
                    let pointer = &raw mut search;
                    let count = kernel.run::<LinesFn>(|lines| unsafe { lines(pointer, most) }, &[pointer as u64, most as u64], &memory) as usize;
                    found.extend(starts.into_iter().zip(ends).take(count));
                    from = search.from;
                    assert!(count == most || from == file.len() as u64);
                }
                assert_eq!(from, file.len() as u64);
                assert_eq!(found, expected);
            }
        }
    }
}

#[test]
fn finds_columns() {
    let random = &mut Random(3);
    for round in 0..400 {
        let columns = random.pick(&[1, 3, 9, 30, 200]);
        let longest = random.pick(&[1, 3, 20, 200]);
        // Most lines have the right number of columns.
        let value = |random: &mut Random| "a".repeat(random.below(longest + 1));
        let rows = 1 + random.below(40);
        let mut file = String::new();
        for _ in 0..rows {
            let count = if random.below(10) == 0 { 1 + random.below(2 * columns) } else { columns };
            file += &((0..count).map(|_| value(random)).collect::<Vec<_>>().join(",") + "\n");
        }
        let separators = bits(file.bytes().map(|byte| byte == b',' || byte == b'\n'), numbers_after_end(columns));
        let (starts, ends): (Vec<u32>, Vec<u32>) = simple_lines(file.as_bytes(), 0, true).into_iter().unzip();
        let wanted = random.pick(&[1, 2, 5, columns]);
        let mut needed: Vec<usize> = (0..wanted).map(|_| random.below(columns)).collect();
        if wanted == columns {
            needed = (0..columns).collect();
        }
        needed.sort();
        needed.dedup();
        for some in [false, true] {
            let rows: Vec<u32> = (0..rows as u32).filter(|row| !some || row % 3 == 0).collect();
            let finder = ColumnFinder { columns: needed.clone(), some };
            for kernel in &Runner::both(|| finder.generate())[..if round < 60 { 2 } else { 1 }] {
                let mut places = vec![vec![7u32; starts.len()]; needed.len()];
                let pointers: Vec<*mut u32> = places.iter_mut().map(|places| places.as_mut_ptr()).collect();
                let search = ColumnSearch { separators: separators.as_ptr(), starts: starts.as_ptr(), ends: ends.as_ptr(), rows: rows.as_ptr(), places: pointers.as_ptr() };
                let mut memory = vec![range(&separators), range(&starts), range(&ends), range(&rows), range(&pointers), one(&search), ColumnFinder::memory()];
                memory.extend(places.iter().map(|places| range(places)));
                kernel.run::<ColumnsFn>(|columns| unsafe { columns(&search, rows.len()) }, &[&raw const search as u64, rows.len() as u64], &memory);
                for (row, (start, end)) in starts.iter().zip(&ends).enumerate() {
                    let line = &file[*start as usize..*end as usize];
                    let mut starts = vec![*start];
                    starts.extend(line.bytes().enumerate().filter(|(_, byte)| *byte == b',').map(|(at, _)| start + at as u32 + 1));
                    for (column, places) in needed.iter().zip(&places) {
                        let expected = if some && row % 3 > 0 { 7 } else { starts.get(*column).copied().unwrap_or(*end) };
                        assert_eq!(places[row], expected, "column {column} of {line:?}, when looking for {needed:?}");
                    }
                }
            }
        }
    }
}
