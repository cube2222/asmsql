//! Calls kernels. This is the only place of the crate with unsafe code, so everything that kernels rely on is checked here: where they read and write, and that each code is in its dictionary.
//!
//! The addresses of texts are only checked for as long as this reads them. Whoever passes them on has to make sure that the bytes stay there.

#![allow(unsafe_code)]

use super::{Chain, Source, Step, generate::generate, moments, runs, texts};
use crate::packed::BLOCK;
use extension::{Bytes, SharedKernels, Type, require};
use ::kernels::{cached::{make_lists, number_like}, generate::lists::{RANGES_SLACK, RangesKind, RangesState, ranges_size}};
use std::{ops::Range, ptr::null, sync::Arc};

type Function = unsafe extern "C" fn(input: *const u8, times: usize, arguments: *const u64, out: *mut u8) -> u64;

static KERNELS: SharedKernels<Chain> = SharedKernels::new();

/// A chain with everything that it needs, as one kernel, or as two if that's [faster](Chain::split).
#[derive(Clone)]
pub struct Kernel {
    first: Stage,
    /// What happens to the numbers that the first one has written.
    second: Option<Stage>,
}

#[derive(Clone)]
struct Stage {
    chain: Chain,
    function: Function,
    /// Those of all steps.
    arguments: Vec<u64>,
    /// How many bytes it reads and writes each time.
    read: usize,
    written: usize,
    /// So that it's there for as long as the kernel, which only has its address.
    dictionary: Option<Dictionary>,
}

/// Which entries of a table codes stand for.
#[derive(Clone)]
pub struct Dictionary {
    pub table: Arc<Table>,
    /// The entry of code 0.
    pub first: usize,
}

/// The values of a dictionary, for a step that looks them up.
pub enum Table {
    Int32(Vec<i32>),
    Int64(Vec<i64>),
    /// For [`Step::LookUpBytes`], with `bytes` times `entries` bytes.
    Bytes { entries: usize, planes: Vec<u8> },
}

/// What a result can be written as.
#[allow(private_bounds)]
pub trait Stored: Whole + Copy + Default + 'static {
    /// It has to fit.
    fn from_i64(number: i64) -> Self;

    /// The same numbers if they have 64 bits.
    fn as_i64(numbers: &mut [Self]) -> Option<&mut [i64]>;

    fn to_i64(self) -> i64;

    /// Moves it up by so many bits, and puts another number below.
    fn above(self, bits: usize, low: Self) -> Self;

    /// Whether none of them is outside of these limits. The compiler makes vector instructions of a loop as simple as these: for 2,048 numbers with 32 bits, it takes 0.06 ns for each, and any other way
    /// of writing it took at least 0.18.
    fn are_within(numbers: &[Self], limits: [i64; 2]) -> bool;
}

impl Stored for i32 {
    fn from_i64(number: i64) -> Self {
        number as i32
    }

    fn as_i64(_: &mut [Self]) -> Option<&mut [i64]> {
        None
    }

    fn to_i64(self) -> i64 {
        self as i64
    }

    fn above(self, bits: usize, low: Self) -> Self {
        self << bits | low
    }

    fn are_within(numbers: &[Self], [least, most]: [i64; 2]) -> bool {
        let (mut smallest, mut largest) = (i32::MAX, i32::MIN);
        for number in numbers {
            smallest = smallest.min(*number);
            largest = largest.max(*number);
        }
        numbers.is_empty() || smallest as i64 >= least && largest as i64 <= most
    }
}

impl Stored for i64 {
    fn from_i64(number: i64) -> Self {
        number
    }

    fn as_i64(numbers: &mut [Self]) -> Option<&mut [i64]> {
        Some(numbers)
    }

    fn to_i64(self) -> i64 {
        self
    }

    fn above(self, bits: usize, low: Self) -> Self {
        self << bits | low
    }

    fn are_within(numbers: &[Self], [least, most]: [i64; 2]) -> bool {
        let (mut smallest, mut largest) = (i64::MAX, i64::MIN);
        for number in numbers {
            smallest = smallest.min(*number);
            largest = largest.max(*number);
        }
        numbers.is_empty() || smallest >= least && largest <= most
    }
}

impl Table {
    fn len(&self) -> usize {
        match self {
            Table::Int32(values) => values.len(),
            Table::Int64(values) => values.len(),
            Table::Bytes { entries, .. } => *entries,
        }
    }
}

impl Kernel {
    /// For the arguments, there's a 0 where the dictionary belongs, if the chain has one.
    pub fn new(chain: Chain, mut arguments: Vec<u64>, dictionary: Option<Dictionary>) -> Self {
        if let Source::Packed { width, .. } = chain.source {
            // Nobody compares packed codes with the size of their dictionary, because the bits say how large they can be. After another step, that wouldn't be known.
            assert!(!chain.steps.iter().skip(1).any(|step| step.looks_up()), "nothing can change codes before they are looked up");
            if let (Some(Step::LookUp { .. }), Some(Dictionary { table, first })) = (chain.steps.first(), &dictionary) {
                assert!(first + (1 << width) <= table.len(), "all codes that the bits allow need an entry");
            }
        }
        let (first, second) = chain.split();
        let later = arguments.split_off(first.steps.iter().map(|step| step.arguments()).sum());
        match second {
            Some(second) => Kernel { first: Stage::new(first, arguments, None), second: Some(Stage::new(second, later, dictionary)) },
            None => Kernel { first: Stage::new(first, arguments, dictionary), second: None },
        }
    }

    /// How many bits each number has in the file.
    pub fn word(&self) -> usize {
        self.first.chain.source.word()
    }

    /// Writes all numbers of some blocks, given the bytes of all of them. The buffer is for numbers on their way. Up to [`MORE`] more can follow, with anything in them.
    pub fn unpack<T: Stored>(&self, bytes: &[u8], blocks: Range<usize>, out: &mut [T], buffer: &mut Vec<u64>) {
        let Source::Packed { width, .. } = self.first.chain.source else { panic!("it's for other numbers") };
        if blocks.is_empty() {
            return;
        }
        let bytes = &bytes[blocks.start * BLOCK / 8 * width..blocks.end * BLOCK / 8 * width];
        let (count, out) = (blocks.len() * BLOCK, as_bytes(out));
        let Some(second) = &self.second else { return self.first.run(bytes, blocks.len(), &mut out[..count * size_of::<T>()]) };
        let len = count * self.first.chain.result() / 8;
        buffer.resize(buffer.len().max(len.div_ceil(8)), 0);
        let between = &mut as_bytes(buffer)[..len];
        self.first.run(bytes, blocks.len(), between);
        second.convert(between, out);
    }

    /// The same for numbers that something else has written.
    pub fn convert_numbers<T: Stored>(&self, numbers: &[i64], out: &mut [T]) {
        // All of these have 8 bytes without gaps.
        let bytes = unsafe { std::slice::from_raw_parts(numbers.as_ptr().cast(), size_of_val(numbers)) };
        assert_eq!(self.word(), 64, "it's for other numbers");
        self.convert(bytes, out);
    }

    /// Writes as many numbers as there are bytes for. Up to [`MORE`] more can follow, with anything in them.
    pub fn convert<T: Stored>(&self, bytes: &[u8], out: &mut [T]) {
        self.first.check_codes(bytes);
        self.first.convert(bytes, as_bytes(out));
    }
}

impl Stage {
    fn new(chain: Chain, mut arguments: Vec<u64>, dictionary: Option<Dictionary>) -> Self {
        assert_eq!(chain.steps.iter().map(|step| step.arguments()).sum::<usize>(), arguments.len(), "each step has its arguments");
        for (number, step) in chain.steps.iter().enumerate() {
            if step.looks_up() {
                assert!(number == 0, "nothing can change codes before they are looked up");
                let Some(Dictionary { table, first }) = &dictionary else { panic!("a chain with codes needs a dictionary") };
                arguments[0] = match (&**table, *step) {
                    (Table::Int32(values), Step::LookUp { to: 32 }) => values[*first..].as_ptr() as u64,
                    (Table::Int64(values), Step::LookUp { to: 64 }) => values[*first..].as_ptr() as u64,
                    // The kernel gives 0 for all codes that are too large.
                    (Table::Bytes { entries, planes }, Step::LookUpBytes { entries: expected, bytes }) if *entries == expected && planes.len() == entries * bytes && *first == 0 => planes.as_ptr() as u64,
                    _ => panic!("the dictionary doesn't fit to its chain"),
                };
            }
        }
        // The type is the one that all of them are generated for.
        let function = unsafe { KERNELS.get(chain.clone(), generate) };
        let (read, numbers) = match chain.source {
            Source::Packed { width, .. } => (BLOCK / 8 * width, BLOCK),
            Source::Plain { word } => (16 * chain.vectors(), 128 / word * chain.vectors()),
        };
        Stage { read, written: numbers * chain.result() / 8, chain, function, arguments, dictionary }
    }

    fn convert(&self, bytes: &[u8], out: &mut [u8]) {
        let Source::Plain { .. } = self.chain.source else { panic!("it's for other numbers") };
        let times = bytes.len() / self.read;
        let (whole, rest) = bytes.split_at(times * self.read);
        let (first, last) = out.split_at_mut(times * self.written);
        if times > 0 {
            self.run(whole, times, first);
        }
        if !rest.is_empty() {
            let mut padded = [0; 128];
            padded[..rest.len()].copy_from_slice(rest);
            self.run(&padded[..self.read], 1, &mut last[..self.written]);
        }
    }

    /// Codes that aren't packed can be anything.
    fn check_codes(&self, bytes: &[u8]) {
        let (Some(Dictionary { table, first }), Some(Step::LookUp { .. })) = (&self.dictionary, self.chain.steps.first()) else { return };
        let known = (table.len() - first) as u64;
        let is_fine = match self.chain.source.word() {
            8 => known > u8::MAX as u64 || bytes.iter().max().is_none_or(|code| (*code as u64) < known),
            16 => bytes.as_chunks().0.iter().map(|code| u16::from_le_bytes(*code)).max().is_none_or(|code| (code as u64) < known),
            32 => bytes.as_chunks().0.iter().map(|code| u32::from_le_bytes(*code)).max().is_none_or(|code| (code as u64) < known),
            _ => bytes.as_chunks().0.iter().map(|code| u64::from_le_bytes(*code)).max().is_none_or(|code| code < known),
        };
        require(is_fine, "a code in it isn't in its dictionary");
    }

    /// Runs the kernel, given exactly what it reads and writes.
    fn run(&self, input: &[u8], times: usize, out: &mut [u8]) {
        assert!(times > 0 && input.len() == times * self.read && out.len() == times * self.written, "a kernel needs room for everything");
        // It only reads and writes what's in these, and whatever is in a dictionary: codes that aren't packed were checked, and others can't be larger than what their bits allow.
        unsafe { (self.function)(input.as_ptr(), times, self.arguments.as_ptr(), out.as_mut_ptr()) };
    }
}

/// The same memory as bytes.
#[allow(private_bounds)]
pub fn as_bytes<T: Whole>(numbers: &mut [T]) -> &mut [u8] {
    // There are no gaps in these, and any bytes are a number.
    unsafe { std::slice::from_raw_parts_mut(numbers.as_mut_ptr().cast(), size_of_val(numbers)) }
}

/// Whole numbers. It's private, so that no other type can say that it's one.
trait Whole {}
impl Whole for i32 {}
impl Whole for i64 {}
impl Whole for u64 {}

/// Writes the value of each run for all of its rows. The runs come with where they end, and with the rows that somebody wants, the first of which is in the first one. Up to [`runs::AT_ONCE`] more
/// numbers can follow, with anything in them.
pub fn repeat_runs<T: Stored>(ends: &[i64], values: &[i64], rows: Range<usize>, out: &mut [T]) {
    type Function = unsafe extern "C" fn(ends: *const i64, values: *const i64, row: usize, stop: usize, out: *mut u8) -> u64;
    static KERNELS: SharedKernels<usize> = SharedKernels::new();
    if rows.is_empty() {
        return;
    }
    // The kernel stops at the first run that reaches the last row, so at this one at the latest, whatever the ends are.
    let last = ends.partition_point(|end| *end < rows.end as i64);
    assert!(last < values.len() && ends[last] >= rows.end as i64 && out.len() >= rows.len() + runs::AT_ONCE, "a kernel needs enough runs, and room for everything");
    unsafe {
        let kernel: Function = KERNELS.get(8 * size_of::<T>(), runs::generate);
        kernel(ends.as_ptr(), values.as_ptr(), rows.start, rows.end, out.as_mut_ptr().cast());
    }
}

/// Makes a moment of each day in the unit of the result, second and rest of a second, given how many of these units the last two have. Up to [`moments::AT_ONCE`] of all of them are read and written after the last one.
pub fn put_moments_together(parts: [&[i64]; 3], units: [i64; 2], count: usize, out: &mut [i64]) {
    type Function = unsafe extern "C" fn(days: *const i64, seconds: *const i64, rest: *const i64, units: *const i64, times: usize, out: *mut i64) -> u64;
    static KERNELS: SharedKernels<bool> = SharedKernels::new();
    let times = count.div_ceil(moments::AT_ONCE);
    let all = times * moments::AT_ONCE;
    assert!(times > 0 && parts.iter().all(|part| part.len() >= all) && out.len() >= all, "a kernel needs room for everything");
    unsafe {
        let kernel: Function = KERNELS.get(units[1] == 1, moments::generate);
        kernel(parts[0].as_ptr(), parts[1].as_ptr(), parts[2].as_ptr(), units.as_ptr(), times, out.as_mut_ptr());
    }
}

/// The tokens of a dictionary for OnPair.
pub struct Tokens {
    /// See [`texts::pairs`]. There's one for each code with this many bits, which is empty if there's no such token. After it, there can be anything.
    tokens: Vec<[u8; texts::LONGEST_TOKEN]>,
    lengths: Vec<u8>,
    bits: usize,
}

impl Tokens {
    /// Given where each one starts, and where the last one ends. None has more than [`texts::LONGEST_TOKEN`] bytes, and there are at most 65,536.
    pub fn new(bytes: &[u8], starts: &[usize]) -> Self {
        let count = starts.len().saturating_sub(1);
        // Most dictionaries have up to 4,096, so all of these share a kernel.
        let bits = count.next_power_of_two().ilog2().max(12) as usize;
        let (mut tokens, mut lengths) = (vec![[0; texts::LONGEST_TOKEN]; 1 << bits], vec![0; 1 << bits]);
        // Copying 16 bytes is far faster than any other number of them.
        let bytes = [bytes, &[0; texts::LONGEST_TOKEN]].concat();
        for (number, token) in starts.windows(2).enumerate() {
            tokens[number].copy_from_slice(&bytes[token[0]..token[0] + texts::LONGEST_TOKEN]);
            lengths[number] = u8::try_from(token[1] - token[0]).expect("tokens are short");
        }
        assert!(lengths.iter().all(|len| *len as usize <= texts::LONGEST_TOKEN), "a kernel doesn't look how long tokens are");
        Tokens { tokens, lengths, bits }
    }

    /// How many bytes so many of them take.
    pub fn size(count: usize) -> usize {
        count.next_power_of_two().max(1 << 12) * (texts::LONGEST_TOKEN + 1)
    }

    /// Writes the text of some codes, and returns how many bytes it has. For each code, there has to be room for [`texts::LONGEST_TOKEN`] of them.
    pub fn write(&self, codes: &[i32], out: &mut [u8]) -> usize {
        type Function = unsafe extern "C" fn(codes: *const i32, count: usize, tokens: *const u8, lengths: *const u8, out: *mut u8) -> usize;
        static KERNELS: SharedKernels<usize> = SharedKernels::new();
        assert!([self.tokens.len(), self.lengths.len()] == [1 << self.bits; 2] && out.len() / texts::LONGEST_TOKEN >= codes.len(), "a kernel needs room for everything");
        let start = out.as_mut_ptr();
        // Codes can be anything, because it only looks at as many bits as the table has entries for.
        unsafe {
            let kernel: Function = KERNELS.get(self.bits, texts::pairs);
            kernel(codes.as_ptr(), codes.len(), self.tokens.as_ptr().cast(), self.lengths.as_ptr(), start) - start as usize
        }
    }

    /// How many codes can have one.
    pub fn len(&self) -> usize {
        self.tokens.len()
    }

    /// The bytes of a code. Empty if it has none.
    pub fn get(&self, code: u16) -> &[u8] {
        self.tokens.get(code as usize).map_or(&[], |token| &token[..self.lengths[code as usize] as usize])
    }

    /// The same as a number with anything after its bytes, and how many there are.
    pub fn whole(&self, code: u16) -> (u128, usize) {
        self.tokens.get(code as usize).map_or((0, 0), |token| (u128::from_le_bytes(*token), self.lengths[code as usize] as usize))
    }

    /// The codes that have this byte, and possibly a few others.
    pub fn with(&self, byte: u8) -> impl Iterator<Item = u16> {
        self.tokens.iter().enumerate().filter(move |(_, token)| token.iter().fold(false, |any, other| any | (*other == byte))).map(|(code, _)| code as u16)
    }
}

/// Which codes to look for, see [`texts::search`].
pub struct SearchTables {
    /// Two for each four bits of a code.
    tables: [[u8; 16]; 8],
    parts: usize,
}

impl SearchTables {
    /// The codes are in order, and all are smaller than this.
    pub fn new(wanted: &[u16], codes: usize) -> Self {
        let parts = if codes <= 1 << 12 { 3 } else { 4 };
        let mut tables = [[0; 16]; 8];
        // Neighbors are in the same group, because they have the same highest bits.
        for (group, codes) in wanted.chunks(wanted.len().div_ceil(texts::GROUPS).max(1)).enumerate() {
            for code in codes {
                (0..parts).for_each(|part| tables[2 * part + group / 8][(code >> (4 * part) & 15) as usize] |= 1 << (group % 8));
            }
        }
        SearchTables { tables, parts }
    }

    /// Four bits for each code, which are set if it can be one of the wanted ones. After the last one, there can be more.
    pub fn search(&self, codes: &mut Vec<u16>, found: &mut Vec<u64>) {
        type Function = unsafe extern "C" fn(codes: *const u16, times: usize, tables: *const u8, out: *mut u64) -> usize;
        static KERNELS: SharedKernels<usize> = SharedKernels::new();
        let times = codes.len().div_ceil(texts::SEARCHED_AT_ONCE);
        found.resize(times, 0);
        if times == 0 {
            return;
        }
        // It only reads whole rounds.
        let count = codes.len();
        codes.resize(times * texts::SEARCHED_AT_ONCE, 0);
        unsafe {
            let kernel: Function = KERNELS.get(self.parts, texts::search);
            kernel(codes.as_ptr(), times, self.tables.as_ptr().cast(), found.as_mut_ptr());
        }
        codes.truncate(count);
    }
}

/// The symbols of a dictionary for FSST.
pub struct Symbols {
    /// One for each code, which is empty if there's no such symbol.
    symbols: [u64; 256],
    lengths: [u8; 256],
}

impl Symbols {
    /// Up to 255 of them.
    pub fn new<'a>(symbols: impl Iterator<Item = &'a [u8]>) -> Self {
        let mut all = Symbols { symbols: [0; 256], lengths: [0; 256] };
        for (number, symbol) in symbols.enumerate() {
            let mut bytes = [0; texts::LONGEST_SYMBOL];
            bytes[..symbol.len()].copy_from_slice(symbol);
            (all.symbols[number], all.lengths[number]) = (u64::from_le_bytes(bytes), symbol.len() as u8);
        }
        all
    }

    /// Writes the text of some codes, and returns how many bytes it has. [`texts::AFTER_LIMIT`] more are needed after them. `None` if there's too little room, or if the last code isn't complete.
    pub fn write(&self, codes: &[u8], out: &mut [u8]) -> Option<usize> {
        type Function = unsafe extern "C" fn(codes: *const u8, end: *const u8, symbols: *const u64, lengths: *const u8, out: *mut u8, limit: *mut u8) -> usize;
        static KERNELS: SharedKernels<()> = SharedKernels::new();
        let limit = out.len().checked_sub(texts::AFTER_LIMIT)?;
        if codes.is_empty() {
            // The kernel looks a few bytes before the end, and nothing can be before the address of a slice that never had any memory.
            return Some(0);
        }
        // No symbol is longer than 8 bytes, because they are copied into an array in `new`.
        unsafe {
            let kernel: Function = KERNELS.get((), |()| texts::codes());
            let (codes, start) = (codes.as_ptr_range(), out.as_mut_ptr());
            kernel(codes.start, codes.end, self.symbols.as_ptr(), self.lengths.as_ptr(), start, start.add(limit)).checked_sub(start as usize)
        }
    }
}

/// Finds texts that come right after each other, given how long each of them is. The bytes have to stay where they are for as long as somebody uses the results.
pub fn find_texts(lengths: &[i32], bytes: &[u8], out: &mut [Bytes]) {
    type Function = unsafe extern "C" fn(lengths: *const i32, count: usize, start: *const u8, out: *mut Bytes) -> u64;
    static KERNELS: SharedKernels<()> = SharedKernels::new();
    let all = lengths.iter().map(|len| *len as u32 as usize).sum::<usize>();
    assert!(all <= bytes.len() && out.len() >= lengths.len(), "a kernel needs room for everything");
    // It reads 16 bytes from the start of each text, so the last ones may be too close to the end.
    let (mut count, mut start) = (lengths.len(), all);
    while count > 0 && start - lengths[count - 1] as u32 as usize + 16 > bytes.len() {
        count -= 1;
        start -= lengths[count] as u32 as usize;
        out[count] = Bytes::new(&bytes[start..][..lengths[count] as u32 as usize]);
    }
    if count > 0 {
        unsafe {
            let kernel: Function = KERNELS.get((), |()| texts::find());
            kernel(lengths.as_ptr(), count, bytes.as_ptr(), out.as_mut_ptr());
        }
    }
}

/// How many numbers can come after the last one of [`Kernel::convert`].
pub const MORE: usize = 128;

/// Up to which number lists start that are made together, apart from the first one.
pub const TOGETHER: usize = 4096;

/// Where some lists are among numbers that are next to each other.
#[derive(Default)]
pub struct Ranges {
    from: Vec<u32>,
    to: Vec<u32>,
    levels: Vec<u8>,
}

impl Ranges {
    pub fn clear(&mut self) {
        self.from.clear();
        self.to.clear();
    }

    pub fn push(&mut self, place: Range<usize>) {
        self.from.push(place.start.try_into().expect("a list has fewer values"));
        self.to.push(place.end.try_into().expect("a list has fewer values"));
    }

    /// Makes them, and adds them to others. They refer to `strings`, unless they're very short. `valid` is only there if any number is null, with a bit for each one that isn't. Nulls are 0.
    pub fn make_lists<T: Stored>(&mut self, of: Type, numbers: &[T], valid: Option<&[u64]>, strings: &mut [u8], lists: &mut Vec<Bytes>) {
        /// In Parquet files, these say which lists are null. Here, all of them are there.
        static LEVELS: [u8; TOGETHER + 1] = [1; TOGETHER + 1];
        let Ranges { from, to, levels } = self;
        let count = from.len();
        let (mut values, mut end) = (0, 0);
        for (from, to) in from.iter().zip(&*to) {
            assert!(from <= to && *from as usize <= TOGETHER, "a list ends before it starts, or comes too late");
            (values, end) = (values + (to - from) as usize, end.max(*to as usize));
        }
        assert!(!of.is_text() && of.stored().width() == size_of::<T>() && end * size_of::<T>() + RANGES_SLACK <= size_of_val(numbers), "all of them have to be there");
        assert!(valid.is_none_or(|valid| valid.len() >= end / 64 + 2) && strings.len() >= ranges_size(of, count, values, 0), "there's too little room");
        levels.resize(count, 0);
        // One more is written after the last one.
        lists.reserve(count + 1);
        let kind = RangesKind::Lists { of: number_like(of), can_have_nulls: valid.is_some() };
        let mut state = RangesState {
            values: numbers.as_ptr().cast(),
            valid: valid.map_or(null(), |valid| valid.as_ptr().cast()),
            levels: LEVELS.as_ptr(),
            from: from.as_ptr(),
            to: to.as_ptr(),
            count,
            present: 1,
            filled: 1,
            lists: lists.spare_capacity_mut().as_mut_ptr().cast(),
            list_levels: levels.as_mut_ptr(),
            strings: strings.as_mut_ptr(),
        };
        unsafe {
            let written = make_lists(kind)(&mut state);
            lists.set_len(lists.len() + written);
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    /// Adding a number belongs to unpacking, and what comes after it is a kernel of its own, where the codes would come first. So this has to be noticed before the chain is split.
    #[test]
    fn packed_codes_cannot_be_changed_before_looking_up() {
        let table = || Some(Dictionary { table: Arc::new(Table::Int64(vec![0; 16])), first: 0 });
        let bytes = || Some(Dictionary { table: Arc::new(Table::Bytes { entries: 16, planes: vec![0; 16] }), first: 0 });
        let new = |steps: Vec<Step>, arguments: Vec<u64>, dictionary: Option<Dictionary>| std::panic::catch_unwind(|| Kernel::new(Chain { source: Source::Packed { word: 8, width: 4 }, steps }, arguments, dictionary)).is_ok();
        assert!(new(vec![Step::LookUp { to: 64 }], vec![0], table()));
        assert!(!new(vec![Step::Add, Step::LookUp { to: 64 }], vec![5, 0], table()));
        assert!(!new(vec![Step::Widen { to: 16, signed: false }, Step::LookUp { to: 64 }], vec![0], table()));
        assert!(!new(vec![Step::Add, Step::LookUpBytes { entries: 16, bytes: 1 }], vec![5, 0], bytes()));
        // The bits allow 32 codes, and there are only 16 entries.
        let too_many = Chain { source: Source::Packed { word: 8, width: 5 }, steps: vec![Step::LookUp { to: 64 }] };
        assert!(std::panic::catch_unwind(|| Kernel::new(too_many, vec![0], table())).is_err());
    }

    #[test]
    fn numbers_within_limits() {
        for len in [0, 1, 15, 16, 17, 40] {
            let numbers: Vec<i64> = (0..len as i64).map(|i| i * 3 - 20).collect();
            let small: Vec<i32> = numbers.iter().map(|number| *number as i32).collect();
            let last = numbers.last().copied().unwrap_or(-20);
            for (limits, expected) in [([-20, last], true), ([i64::MIN, i64::MAX], true), ([-19, last], len == 0), ([-20, last - 1], len == 0), ([0, -1], len == 0)] {
                assert_eq!((i32::are_within(&small, limits), i64::are_within(&numbers, limits)), (expected, expected), "{len} numbers within {limits:?}");
            }
        }
    }

    /// Texts from any codes, and from none at all, also if these never had any memory.
    #[test]
    fn symbols_with_any_codes() {
        let symbols = Symbols::new([&b"ab"[..], b"12345678", b""].into_iter());
        let mut out = vec![0; 100 + texts::AFTER_LIMIT];
        assert_eq!(symbols.write(&[], &mut out), Some(0));
        assert_eq!(symbols.write(&Vec::new(), &mut out), Some(0));
        let mut text = |codes: &[u8]| symbols.write(codes, &mut out).map(|len| out[..len].to_vec());
        assert_eq!(text(&[0, 1, 255, b'x', 0]).unwrap(), b"ab12345678xab");
        assert_eq!(text(&[0; 9]).unwrap(), b"ab".repeat(9));
        // An escape among the first eight, and codes without a symbol.
        assert_eq!(text(&[0, 0, 255, 255, 0, 2, 77, 0, 0, 1]).unwrap(), b"abab\xffababab12345678");
        // The last one isn't complete, or there's no room.
        assert_eq!((text(&[0, 255]), text(&[255]), text(&[1; 30])), (None, None, None));
        assert_eq!(symbols.write(&[0], &mut [0; 10]), None);
    }

    /// Nobody knows in which order these are in a broken file.
    #[test]
    fn runs_in_any_order() {
        let mut state = 1;
        let mut below = |n: u64| (random::next(&mut state) % n) as i64;
        for _ in 0..2000 {
            let (first, count) = (below(3000) as usize, 1 + below(300) as usize);
            let stop = (first + count) as i64;
            let mut ends: Vec<i64> = (0..1 + below(50)).map(|_| [below(5000), stop - below(20), i64::MIN, i64::MAX, -below(100)][below(5) as usize]).collect();
            ends.push(stop + below(3));
            let values: Vec<i64> = (0..ends.len() as i64).collect();
            let mut out = vec![-1i32; count + runs::AT_ONCE + 100];
            // A search in numbers without an order can end anywhere, so this can be an error as well.
            let ok = std::panic::catch_unwind(std::panic::AssertUnwindSafe(|| repeat_runs(&ends, &values, first..first + count, &mut out[..count + runs::AT_ONCE])));
            assert!(out[count + runs::AT_ONCE..].iter().all(|number| *number == -1), "nothing is written after its room");
            assert!(ok.is_err() || out[..count].iter().all(|number| *number >= 0), "every row has a value");
        }
    }
}
