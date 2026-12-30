//! Regular expressions that are calculated, so that each row can have another one:
//!
//! ```text
//! row → does the thread know its pattern? ── no → reads the pattern, and runs it as it is
//!                    ↓ yes                                      ↑
//!       did it take enough work so far? ──────── no ────────────┘
//!                    ↓ yes
//!                its kernel, which all threads share
//! ```
//!
//! With a kernel, most rows only take a few nanoseconds, but generating it takes as long as running a pattern a hundred times.

use crate::{
    Error,
    batch::WorkBuffers,
    kernels::compile,
    limit::QueryMemory,
};
use backend::Kernel;
use compiler::{Bytes, CalculatedRegex, Interpreter, RegexBuffers, RowFunction, TextFn, TextFunction, WorkSize};
use std::{
    collections::HashMap,
    ptr::null_mut,
    sync::{Arc, Mutex, OnceLock},
};

/// After how many steps of running it as it is a pattern gets a kernel. That takes about as long as generating one, so it's never far from the best choice, whether the
/// pattern comes again or not.
const ENOUGH_STEPS: usize = 10_000;

/// How many patterns can get one. All others still work, and it takes a mistake or bad intentions to get there.
const MOST_KERNELS: usize = 4096;

/// About how much memory a kernel takes.
const KERNEL: usize = 16 << 10;

/// How many patterns a thread keeps at most, and about how many bytes they take together. After that, it forgets those without a kernel.
const MOST_KEPT: usize = 4096;
const MOST_BYTES: usize = 16 << 20;

/// What all threads share.
pub struct Patterns {
    regex: CalculatedRegex,
    /// By the pattern and the replacement.
    kernels: Mutex<HashMap<Box<[u8]>, Arc<OnceLock<PatternKernel>>>>,
    enough_steps: usize,
}

/// A pattern that has a kernel.
struct PatternKernel {
    function: TextFunction,
    kernel: Kernel,
    /// For strings that the first one can't do.
    other: OnceLock<Kernel>,
}

/// What a thread knows about a pattern.
struct Known {
    key: Box<[u8]>,
    interpreter: Interpreter,
    /// How many steps it took so far.
    steps: usize,
    kernel: Option<Arc<OnceLock<PatternKernel>>>,
}

/// What a thread needs. New strings stay there until the next batch.
pub struct PatternBuffers {
    known: HashMap<Box<[u8]>, Box<Known>>,
    /// About how many bytes these take, and how many of them count for the query already.
    size: usize,
    counted: usize,
    /// The same texts often come again. So these have the numbers of some of them, and what's known about these. There are two places for each hash.
    recent: Vec<[Recent; 2]>,
    /// A different one for each batch, because other texts can be at the same addresses then.
    batch: u64,
    key: Vec<u8>,
    interpreter: RegexBuffers,
    result: Vec<u8>,
    /// Everything that a kernel needs apart from room for new strings.
    work: WorkBuffers,
    strings: Strings,
}

#[derive(Clone, Copy)]
struct Recent {
    numbers: [u64; 4],
    batch: u64,
    known: *mut Known,
}

const RECENT: usize = 1024;

const NONE: Recent = Recent { numbers: [0; 4], batch: 0, known: null_mut() };

/// Room for new strings, in pieces that never move.
#[derive(Default)]
struct Strings {
    pieces: Vec<Vec<u8>>,
    /// The piece that's in use, and how much of it.
    piece: usize,
    used: usize,
}

const PIECE: usize = 64 << 10;

impl Strings {
    fn clear(&mut self) {
        (self.piece, self.used) = (0, 0);
    }

    /// Room for this many bytes. How many are really used is up to [`Self::keep`].
    fn room(&mut self, bytes: usize, memory: &QueryMemory) -> *mut u8 {
        while self.pieces.get(self.piece).is_some_and(|piece| piece.capacity() - self.used < bytes) {
            (self.piece, self.used) = (self.piece + 1, 0);
        }
        if self.piece == self.pieces.len() {
            let size = bytes.max(PIECE);
            memory.keep(size);
            self.pieces.push(Vec::with_capacity(size));
        }
        unsafe { self.pieces[self.piece].as_mut_ptr().add(self.used) }
    }

    fn keep(&mut self, bytes: usize) {
        self.used += bytes;
    }
}

impl Patterns {
    /// `None` if the function has nothing to do with patterns.
    pub fn new(function: RowFunction) -> Option<Patterns> {
        if let RowFunction::Regex(regex) = function { Some(Patterns { regex, kernels: Mutex::default(), enough_steps: ENOUGH_STEPS }) } else { None }
    }

    /// The kernel for a pattern. The first thread that needs it generates it, and others wait for that.
    fn kernel(&self, key: &[u8], memory: &QueryMemory) -> Option<Arc<OnceLock<PatternKernel>>> {
        let mut kernels = self.kernels.lock().unwrap();
        if let Some(kernel) = kernels.get(key) {
            return Some(kernel.clone());
        }
        if kernels.len() >= MOST_KERNELS {
            return None;
        }
        memory.keep(KERNEL);
        Some(kernels.entry(key.into()).or_default().clone())
    }

    /// Calculates the results of a batch. If a pattern is broken, this returns its row and the error, and only the rows before it have a result.
    ///
    /// # Safety
    /// `values` has all texts of each row, which have to be there, and it must be possible to read some bytes after the last one, as for [`RowFn`](compiler::RowFn).
    /// `results` needs room for all rows. If the bit of a row in `valid` isn't set, nobody needs it.
    pub unsafe fn run(&self, values: &[u64], rows: usize, valid: &[u64], results: *mut u8, buffers: &mut PatternBuffers, memory: &QueryMemory) -> Option<(usize, Error)> {
        let (width, is_condition) = (2 * self.regex.texts(), !self.regex.ty().is_text());
        buffers.start_batch();
        for (row, values) in values.chunks_exact(width).take(rows).enumerate() {
            let result = unsafe { results.add(row * if is_condition { size_of::<i32>() } else { size_of::<Bytes>() }) };
            if valid[row / 64] >> (row % 64) & 1 == 0 {
                unsafe { if is_condition { result.cast::<i32>().write(0) } else { result.cast::<Bytes>().write(Bytes::default()) } }
                continue;
            }
            let texts = |number: usize| unsafe { &*values[2 * number..].as_ptr().cast::<Bytes>() };
            let text = unsafe { texts(0).bytes() };
            let known = match unsafe { self.known(values, buffers, memory) } {
                Ok(known) => unsafe { &mut *known },
                Err(reason) => return Some((row, CalculatedRegex::error(unsafe { texts(1).bytes() }, &reason).into())),
            };
            if known.kernel.is_none() && (known.steps >= self.enough_steps || known.interpreter.is_slow(text.len())) {
                known.kernel = self.kernel(buffers.key_of(values), memory);
                // If there are too many, it asks again after a while.
                known.steps = 0;
            }
            if let Some(kernel) = &known.kernel {
                let PatternKernel { function, kernel, other } = kernel.get_or_init(|| {
                    let others: Vec<&[u8]> = (1..self.regex.texts()).map(|number| unsafe { texts(number).bytes() }).collect();
                    let function = TextFunction::Regex(self.regex.regex(&others).expect("it wasn't broken before").into());
                    PatternKernel { kernel: compile(|| function.generate()), function, other: OnceLock::new() }
                });
                let size = function.work_size([text.len()].into_iter());
                let mut work = buffers.work.reserve(WorkSize { strings: 0, ..size }, memory);
                work.strings = if is_condition { null_mut() } else { buffers.strings.room(size.strings, memory) };
                let before = work.strings as usize;
                if unsafe { kernel.function::<TextFn>()(texts(0), 1, result, &mut work) } > 0 {
                    let other = other.get_or_init(|| compile(|| function.generate_other().expect("the first one does all others")));
                    unsafe { other.function::<TextFn>()(texts(0), 1, result, &mut work) };
                }
                buffers.strings.keep(work.strings as usize - before);
                continue;
            }
            buffers.interpreter.steps = 0;
            if is_condition {
                unsafe { result.cast::<i32>().write(known.interpreter.matches(text, &mut buffers.interpreter) as i32) };
            } else {
                buffers.result.clear();
                known.interpreter.text(text, &mut buffers.interpreter, &mut buffers.result);
                let new = &buffers.result;
                let place = buffers.strings.room(new.len() + compiler::TEXT_SLACK, memory);
                let new = unsafe {
                    place.copy_from_nonoverlapping(new.as_ptr(), new.len());
                    std::slice::from_raw_parts(place, new.len())
                };
                let new = Bytes::new(new);
                buffers.strings.keep(if new.has_address() { new.len() } else { 0 });
                unsafe { result.cast::<Bytes>().write(new) };
            }
            known.steps += buffers.interpreter.steps;
        }
        None
    }

    /// Finds what's known about the pattern of a row, or reads it. It stays there until the next batch starts, or until there are too many. Fails if it's broken.
    ///
    /// # Safety
    /// See [`Self::run`].
    unsafe fn known(&self, values: &[u64], buffers: &mut PatternBuffers, memory: &QueryMemory) -> Result<*mut Known, String> {
        let mut numbers = [0; 4];
        numbers[..values.len() - 2].copy_from_slice(&values[2..]);
        let hash = numbers.iter().fold(0u64, |hash, number| (hash.rotate_left(23) ^ number).wrapping_mul(0x9e37_79b9_7f4a_7c15));
        let (recent, batch) = ((hash >> 48) as usize % RECENT, buffers.batch);
        if let Some(found) = buffers.recent[recent].iter_mut().find(|recent| recent.numbers == numbers && !recent.known.is_null()) {
            // Short ones are in the numbers themselves.
            if found.batch == batch || unsafe { (*found.known).is_of(values) } {
                found.batch = batch;
                return Ok(found.known);
            }
        }
        buffers.key_of(values);
        if !buffers.known.contains_key(&buffers.key[..]) {
            let others: Vec<&[u8]> = values[2..].chunks_exact(2).map(|text| unsafe { (*text.as_ptr().cast::<Bytes>()).bytes() }).collect();
            let interpreter = self.regex.interpreter(&others)?;
            buffers.make_room();
            buffers.size += interpreter.size() + 2 * buffers.key.len() + size_of::<Known>();
            if buffers.size > buffers.counted {
                let more = (buffers.size - buffers.counted).max(1 << 16);
                memory.keep(more);
                buffers.counted += more;
            }
            buffers.known.insert(buffers.key[..].into(), Box::new(Known { key: buffers.key[..].into(), interpreter, steps: 0, kernel: None }));
        }
        let known = &raw mut **buffers.known.get_mut(&buffers.key[..]).expect("it's there now");
        let [first, second] = &mut buffers.recent[recent];
        *second = std::mem::replace(first, Recent { numbers, batch: buffers.batch, known });
        Ok(known)
    }
}

impl Known {
    /// Whether it's the pattern of a row, going by its bytes. Those of a short text can't have changed if its numbers haven't.
    unsafe fn is_of(&self, values: &[u64]) -> bool {
        let mut at = 0;
        values[2..].chunks_exact(2).all(|text| {
            let text = unsafe { &*text.as_ptr().cast::<Bytes>() };
            let start = at + size_of::<u32>();
            at = start + text.len();
            !text.has_address() || self.key[start..at] == *unsafe { text.bytes() }
        })
    }
}

impl PatternBuffers {
    pub fn new() -> PatternBuffers {
        PatternBuffers {
            known: HashMap::new(), size: 0, counted: 0, recent: vec![[NONE; 2]; RECENT], batch: 0, key: vec![], interpreter: RegexBuffers::default(), result: vec![], work: WorkBuffers::default(),
            strings: Strings::default(),
        }
    }

    fn start_batch(&mut self) {
        self.strings.clear();
        self.batch += 1;
    }

    /// What tells the pattern of a row apart from all others: the lengths and the bytes of all texts but the first one.
    fn key_of(&mut self, values: &[u64]) -> &[u8] {
        self.key.clear();
        for text in values[2..].chunks_exact(2) {
            let text = unsafe { (*text.as_ptr().cast::<Bytes>()).bytes() };
            self.key.extend((text.len() as u32).to_le_bytes());
            self.key.extend(text);
        }
        &self.key
    }

    /// Forgets patterns if there are too many. Those with a kernel come often, so they stay, unless there are only such.
    fn make_room(&mut self) {
        if self.known.len() < MOST_KEPT && self.size < MOST_BYTES {
            return;
        }
        self.known.retain(|_, known| known.kernel.is_some());
        if self.known.len() > MOST_KEPT / 2 {
            self.known.clear();
        }
        self.size = self.known.iter().map(|(key, known)| known.interpreter.size() + 2 * key.len() + size_of::<Known>()).sum();
        self.recent.fill([NONE; 2]);
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use compiler::{Regex, TEXT_SLACK};

    /// SplitMix64.
    struct Random(u64);

    impl Random {
        fn below(&mut self, n: usize) -> usize {
            self.0 = self.0.wrapping_add(0x9e3779b97f4a7c15);
            let z = (self.0 ^ self.0 >> 30).wrapping_mul(0xbf58476d1ce4e5b9);
            let z = (z ^ z >> 27).wrapping_mul(0x94d049bb133111eb);
            ((z ^ z >> 31) % n as u64) as usize
        }

        fn some_of(&mut self, parts: &[&str], most: usize) -> String {
            (0..self.below(most + 1)).map(|_| parts[self.below(parts.len())]).collect()
        }
    }

    const PATTERNS: [&str; 24] = ["a", "b", "k", "é", ".", "[ab]", "[^a]", "\\w", "\\d", "\\b", "+", "*", "?", "{2}", "{1,3}", "*?", "|", "(", ")", "(a|b)", "^", "$", "longer than that", "\\"];
    const TEXTS: [&str; 12] = ["a", "b", "ab", "k", "K", "é", "7", " ", "aaaa", "a longer one", "longer than that", "\n"];

    /// Rows with random patterns, some of which come again and again, compared with a pattern as a constant for each of them.
    #[test]
    fn rows_with_different_patterns() {
        let mut random = Random(5);
        let (mut with_kernel, mut broken, mut matching) = (0, 0, 0);
        for round in 0..400 {
            let options = ["", "i", "s", "l"][random.below(4)];
            let group = random.below(2);
            let regex = match round % 3 {
                0 => CalculatedRegex::matches(options),
                1 => CalculatedRegex::extract(group, options),
                _ => CalculatedRegex::replace(&format!("{options}{}", ["", "g"][random.below(2)])),
            }.unwrap();
            let all = round % 3 == 2 && format!("{regex:?}").contains("all: true");
            let mut patterns = Patterns::new(RowFunction::Regex(regex)).unwrap();
            patterns.enough_steps = [0, 100, 500, usize::MAX][random.below(4)];
            let mut buffers = PatternBuffers::new();
            let memory = QueryMemory::new(1 << 30);
            let few: Vec<[String; 2]> = (0..1 + random.below(20)).map(|_| [random.some_of(&PATTERNS, 6), random.some_of(&["x", "\\0", "\\1", "yz", "\\\\"], 3)]).collect();
            for _ in 0..4 {
                let rows: Vec<Vec<Vec<u8>>> = (0..random.below(200)).map(|_| {
                    let [pattern, with] = few[random.below(few.len())].clone();
                    let mut texts = vec![random.some_of(&TEXTS, 9), pattern, with];
                    texts.truncate(regex.texts());
                    texts.into_iter().map(|text| [text.as_bytes(), &[b'a'; TEXT_SLACK]].concat()).collect()
                }).collect();
                let bytes = |text: &Vec<u8>| text[..text.len() - TEXT_SLACK].to_vec();
                let mut values: Vec<u64> = rows.iter().flatten().flat_map(|text| { let text = Bytes::new(&text[..text.len() - TEXT_SLACK]); [text.first, text.rest] }).collect();
                values.extend([7; TEXT_SLACK / 8]);
                let valid: Vec<u64> = (0..rows.len().div_ceil(64)).map(|_| if random.below(2) == 0 { u64::MAX } else { !(1 << random.below(64)) }).collect();
                let mut results = vec![0u64; 2 * rows.len() + 2];
                let count = rows.len();
                let failed = unsafe { patterns.run(&values[..count * 2 * regex.texts()], count, &valid, results.as_mut_ptr().cast(), &mut buffers, &memory) };
                let ended = failed.as_ref().map_or(count, |(row, _)| *row);
                for (row, texts) in rows.iter().enumerate().take(ended + 1) {
                    if valid[row / 64] >> (row % 64) & 1 == 0 {
                        assert!(row != ended, "nobody needs that row");
                        continue;
                    }
                    let texts: Vec<Vec<u8>> = texts.iter().map(bytes).collect();
                    let text = |number: usize| std::str::from_utf8(&texts[number]).unwrap();
                    let same = match round % 3 {
                        0 => Regex::matches(text(1), options),
                        1 => Regex::extract(text(1), group, options),
                        _ => Regex::replace(text(1), text(2), &format!("{options}{}", if all { "g" } else { "" })),
                    };
                    let context = format!("{regex:?} of {:?}, in row {row} of {count}", (0..texts.len()).map(text).collect::<Vec<_>>());
                    if row == ended {
                        let (reason, (_, error)) = (same.map(|_| ()).unwrap_err(), failed.as_ref().unwrap());
                        assert!(error.to_string().contains(&reason) && error.to_string().contains(&format!("`{}`", text(1))), "{context}: {error}");
                        broken += 1;
                        continue;
                    }
                    let same = same.unwrap_or_else(|error| panic!("{context} should fail: {error}"));
                    if regex.ty().is_text() {
                        let result = unsafe { *results.as_ptr().cast::<Bytes>().add(row) };
                        assert_eq!(String::from_utf8_lossy(unsafe { result.bytes() }), String::from_utf8_lossy(&same.apply_text(&texts[0])), "{context}");
                    } else {
                        let result = unsafe { *results.as_ptr().cast::<i32>().add(row) };
                        assert_eq!(result as i64, same.apply(&texts[0]), "{context}");
                        matching += result;
                    }
                }
            }
            with_kernel += patterns.kernels.lock().unwrap().values().filter(|kernel| kernel.get().is_some()).count();
        }
        println!("{with_kernel} kernels, {broken} broken patterns, {matching} matches");
        assert!(with_kernel > 300 && broken > 100 && matching > 1000);
    }

    /// A thread only keeps some of them, and forgetting the others makes no difference.
    #[test]
    fn many_patterns() {
        let regex = CalculatedRegex::matches("").unwrap();
        let patterns = Patterns { enough_steps: 1000, ..Patterns::new(RowFunction::Regex(regex)).unwrap() };
        let (mut buffers, memory) = (PatternBuffers::new(), QueryMemory::new(1 << 30));
        for batch in 0..20u64 {
            let numbers: Vec<u64> = (0..1000).map(|row| if row % 2 == 0 { row % 10 } else { batch * 1000 + row }).collect();
            let mut values: Vec<u64> = numbers.iter().flat_map(|number| {
                let (text, pattern) = (Bytes::new(format!("a{}", number / 2 * 2).as_bytes()), Bytes::new(format!("^a{number}$").as_bytes()));
                [text.first, text.rest, pattern.first, pattern.rest]
            }).collect();
            values.extend([0; TEXT_SLACK / 8]);
            let mut results = vec![7i32; 1000];
            assert!(unsafe { patterns.run(&values[..4000], 1000, &[u64::MAX; 16], results.as_mut_ptr().cast(), &mut buffers, &memory) }.is_none());
            assert!(results.iter().zip(&numbers).all(|(result, number)| *result == (number % 2 == 0) as i32));
            assert!(buffers.known.len() <= MOST_KEPT);
        }
        // Only those that come again got a kernel.
        assert_eq!(patterns.kernels.lock().unwrap().len(), 5);
    }
}
