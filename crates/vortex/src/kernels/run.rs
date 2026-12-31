//! Calls kernels. This is the only place of the crate with unsafe code, so everything that kernels rely on is checked here: where they read and write, and that each code is in its dictionary.

#![allow(unsafe_code)]

use super::{Chain, Source, Step, generate::generate, runs};
use crate::packed::BLOCK;
use extension::{SharedKernels, require};
use std::{ops::Range, sync::Arc};

type Function = unsafe extern "C" fn(input: *const u8, times: usize, arguments: *const u64, out: *mut u8) -> u64;

static KERNELS: SharedKernels<Chain> = SharedKernels::new();

/// A chain with everything that it needs.
#[derive(Clone)]
pub struct Kernel {
    chain: Chain,
    function: Function,
    /// Those of all steps.
    arguments: Vec<u64>,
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
pub trait Stored: Copy + Default + 'static {
    /// It has to fit.
    fn from_i64(number: i64) -> Self;

    fn to_i64(self) -> i64;
}

impl Stored for i32 {
    fn from_i64(number: i64) -> Self {
        number as i32
    }

    fn to_i64(self) -> i64 {
        self as i64
    }
}

impl Stored for i64 {
    fn from_i64(number: i64) -> Self {
        number
    }

    fn to_i64(self) -> i64 {
        self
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
        let mut next = 0;
        for (number, step) in chain.steps.iter().enumerate() {
            if let Step::LookUp { .. } | Step::LookUpBytes { .. } = step {
                let Some(Dictionary { table, first }) = &dictionary else { panic!("a chain with codes needs a dictionary") };
                arguments[next] = match (&**table, *step) {
                    (Table::Int32(values), Step::LookUp { to: 32 }) => values[*first..].as_ptr() as u64,
                    (Table::Int64(values), Step::LookUp { to: 64 }) => values[*first..].as_ptr() as u64,
                    // The kernel gives 0 for all codes that are too large, and that includes the ones from here on.
                    (Table::Bytes { entries, planes }, Step::LookUpBytes { entries: expected, bytes }) if *entries == expected && planes.len() == entries * bytes && *first == 0 => planes.as_ptr() as u64,
                    _ => panic!("the dictionary doesn't fit to its chain"),
                };
                assert!(number == 0, "nothing can change codes before they are looked up");
                if let (Source::Packed { width, .. }, Step::LookUp { .. }) = (chain.source, step) {
                    assert!(first + (1 << width) <= table.len(), "all codes that the bits allow need an entry");
                }
            }
            next += step.arguments();
        }
        assert_eq!(next, arguments.len(), "each step has its arguments");
        // The type is the one that all of them are generated for.
        let function = unsafe { KERNELS.get(chain.clone(), generate) };
        Kernel { chain, function, arguments, dictionary }
    }

    /// How many bits each number has in the file.
    pub fn word(&self) -> usize {
        self.chain.source.word()
    }

    /// Writes all numbers of some blocks, given the bytes of all of them.
    pub fn unpack<T: Stored>(&self, bytes: &[u8], blocks: Range<usize>, out: &mut [T]) {
        let Source::Packed { width, .. } = self.chain.source else { panic!("it's for other numbers") };
        if blocks.is_empty() {
            return;
        }
        let bytes = &bytes[blocks.start * BLOCK / 8 * width..blocks.end * BLOCK / 8 * width];
        self.write(bytes, blocks.len(), &mut out[..blocks.len() * BLOCK]);
    }

    /// Writes as many numbers as there are bytes for. Up to [`MORE`] more can follow, with anything in them.
    pub fn convert<T: Stored>(&self, bytes: &[u8], out: &mut [T]) {
        let Source::Plain { word } = self.chain.source else { panic!("it's for other numbers") };
        self.check_codes(word, bytes);
        // How many bytes go through the steps together.
        let group = 16 * self.chain.vectors();
        let (whole, rest) = bytes.split_at(bytes.len() / group * group);
        let numbers = whole.len() / (word / 8);
        if !whole.is_empty() {
            self.write(whole, whole.len() / group, &mut out[..numbers]);
        }
        if !rest.is_empty() {
            let mut last = [0; 128];
            last[..rest.len()].copy_from_slice(rest);
            self.write(&last[..group], 1, &mut out[numbers..][..group / (word / 8)]);
        }
    }

    /// Codes that aren't packed can be anything.
    fn check_codes(&self, word: usize, bytes: &[u8]) {
        let (Some(Dictionary { table, first }), Some(Step::LookUp { .. })) = (&self.dictionary, self.chain.steps.first()) else { return };
        let known = (table.len() - first) as u64;
        let is_fine = match word {
            8 => known > u8::MAX as u64 || bytes.iter().max().is_none_or(|code| (*code as u64) < known),
            16 => bytes.as_chunks().0.iter().map(|code| u16::from_le_bytes(*code)).max().is_none_or(|code| (code as u64) < known),
            32 => bytes.as_chunks().0.iter().map(|code| u32::from_le_bytes(*code)).max().is_none_or(|code| (code as u64) < known),
            _ => bytes.as_chunks().0.iter().map(|code| u64::from_le_bytes(*code)).max().is_none_or(|code| code < known),
        };
        require(is_fine, "a code in it isn't in its dictionary");
    }

    /// `input` and `out` are exactly what the kernel reads and writes.
    fn write<T: Stored>(&self, input: &[u8], times: usize, out: &mut [T]) {
        assert_eq!(8 * size_of::<T>(), self.chain.result(), "the results have another size");
        let read = match self.chain.source {
            Source::Packed { width, .. } => (BLOCK / 8 * width, BLOCK),
            Source::Plain { word } => (16 * self.chain.vectors(), 128 / word * self.chain.vectors()),
        };
        assert!(times > 0 && input.len() == times * read.0 && out.len() == times * read.1, "a kernel needs room for everything");
        // It only reads and writes what's in these, and whatever is in a dictionary: all codes were checked, or can't be larger than that. Any bits are a number.
        unsafe { (self.function)(input.as_ptr(), times, self.arguments.as_ptr(), out.as_mut_ptr().cast()) };
    }
}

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

/// How many numbers can come after the last one of [`Kernel::convert`].
pub const MORE: usize = 128;
