//! Decodes numbers with [kernels].
//!
//! An [`Array`] says how a piece of a column is encoded. If it's about numbers, it becomes a [`Column`] here, whose chain runs in a single loop, for as many rows as somebody wants. What's rare
//! has no fast way, and then the array itself decodes its values.
//!
//! A column doesn't refer to the file, but only says where its bytes are in the segment. Whatever isn't about single rows is decoded once, when it's made: dictionaries, runs, and values that don't
//! fit into their encoding.

use crate::{
    array::{Array, Ascending, Encoding},
    batch::{OUTSIDE, fitting},
    bits::Bits,
    kernels::{Chain, Dictionary, Kernel, MORE, Source, Step, Stored, Table, put_moments_together, repeat_runs},
    packed::{BLOCK, Packed, Patches, pick},
    types::{DType, Kind, Meaning, Number, Unit},
    values::Room,
};
use extension::{NumberDictionary, BATCH, ColumnType, Type, broken, require};
use std::{
    ops::Range,
    sync::{
        Arc, OnceLock,
        atomic::{AtomicU64, Ordering::Relaxed},
    },
};

/// A piece of a column, from a single segment.
pub struct Column {
    pub len: usize,
    /// How many bits its numbers have where they are written to.
    bits: usize,
    numbers: Numbers,
    /// Values that take the place of others, one group after the other.
    others: Vec<Others>,
    /// What all other numbers are multiplied with before that.
    times: i64,
    /// What no number that isn't null can be outside of, if that has to be checked.
    limits: Option<[i64; 2]>,
    pub valid: Bits,
    /// What's known about numbers that are unpacked.
    known: Known,
    /// The dictionary that its numbers are from, and the codes with 32 bits. Those of nulls have an entry as well, which means nothing.
    dictionary: Option<(Arc<Entries>, Box<Column>)>,
}

/// About numbers that nobody has looked at yet, apart from the [others](Others).
enum Known {
    Nothing,
    /// The bits of packed numbers say how large they can be.
    Between([i64; 2]),
    Among(Arc<Entries>),
}

enum Numbers {
    Same(i64),
    /// The first one, and how much larger each one is than the one before.
    Sequence(i64, i64),
    /// `offset` numbers of the first block aren't part of it.
    Packed { kernel: Kernel, few: Few, place: Range<usize>, offset: usize },
    Plain { kernel: Kernel, place: Range<usize> },
    /// What another column has, taken through more steps.
    Through { kernel: Kernel, of: Box<Column> },
    /// See [`Bits::Runs`].
    Runs { ends: Arc<Vec<i64>>, offset: usize, values: Vec<i64> },
    /// As 0 and 1.
    Booleans(Bits),
    /// Codes that aren't just packed, and a kernel for looking up those that another column has.
    Codes { codes: Box<Column>, values: Arc<Entries>, kernel: Kernel },
    /// Several ones, given where each of them starts, and where the last one ends.
    Pieces { starts: Vec<usize>, pieces: Vec<Column> },
    /// Days in our unit, seconds, and the rest of a second, and how many of our units the last two have.
    Moments { parts: Box<[Column; 3]>, units: [i64; 2] },
    /// The first bits of floats and the others. There are only a few different first ones, which are in the right place here. Codes without one have a 0, up to a power of two. Then come those that
    /// don't have a code.
    Halves { codes: Box<Column>, first: Vec<i64>, others: Others, rest: Box<Column> },
    /// The same if kernels can look up the first bits, and both have as many bits as the result. The first ones aren't moved up yet.
    PackedHalves { first: Box<Column>, rest: Box<Column>, rest_bits: usize },
    /// Codes for values that each block of 1,024 numbers has for itself, given where they start for each block, and where the last ones end. `offset` codes come before the first row.
    BlockCodes { codes: Box<Column>, starts: Vec<usize>, offset: usize, values: Vec<i64> },
}

/// For a few packed numbers that are unpacked on their own. What happens to them after that needs another kernel, but only if somebody wants this.
struct Few {
    word: usize,
    width: usize,
    steps: Vec<Step>,
    arguments: Vec<u64>,
    dictionary: Option<Dictionary>,
    kernel: OnceLock<Kernel>,
}

struct Others {
    places: Arc<Vec<i64>>,
    values: Vec<i64>,
}

/// What numbers are for.
#[derive(Clone, Copy)]
pub enum Target<'t> {
    /// Values of a batch, given what they are in the file.
    Batch(&'t DType, Type),
    /// Codes or places, which are never negative.
    Places,
    /// How long texts are. These have 32 bits.
    Lengths,
    /// Codes for so many entries, with 32 bits.
    Codes(usize),
    /// The 64 bits of any whole number, for something else that's made of it.
    Whole,
    /// Numbers that are multiplied with another one, such as days that become microseconds.
    Times(i64),
    /// Whole numbers that are multiplied with both of these to get a float, which has 32 bits if it's short.
    Scaled { by: [f64; 2], is_short: bool },
}

/// Room for the numbers of a batch, and for a block before them.
pub struct Space<T> {
    numbers: Vec<T>,
    /// For pieces that start in the middle of a block, after the end of others.
    spare: Vec<T>,
    /// For numbers between two kernels.
    buffer: Vec<u64>,
    /// For those that were unpacked on their own.
    bytes: Vec<u8>,
    /// For numbers that others are made of.
    parts: Vec<Space<i64>>,
    rest: Option<Box<Space<T>>>,
}

/// How many numbers there's room for before the first one.
const BEFORE: usize = BLOCK;

impl<T: Stored> Default for Space<T> {
    fn default() -> Self {
        Space { numbers: vec![T::default(); BEFORE + BATCH.next_multiple_of(BLOCK) + BLOCK + MORE], spare: vec![], buffer: vec![], bytes: vec![], parts: vec![], rest: None }
    }
}

impl Others {
    /// Writes those of some rows, given the first of these.
    fn write<T: Stored>(&self, out: &mut [T], first: usize) {
        let (first, end) = (first as i64, (first + out.len()) as i64);
        let start = self.places.partition_point(|place| *place < first);
        for (place, value) in self.places[start..].iter().zip(&self.values[start..]).take_while(|(place, _)| **place < end) {
            out[(*place - first) as usize] = T::from_i64(*value);
        }
    }
}

impl<T: Stored> Space<T> {
    /// The same rows of several columns. Whoever gets these puts them back, so that they can be used again.
    fn parts<const N: usize>(&mut self, segment: &[u8], columns: [&Column; N], rows: Range<usize>) -> Vec<Space<i64>> {
        let mut parts = std::mem::take(&mut self.parts);
        parts.resize_with(parts.len().max(N), Space::default);
        columns.iter().zip(&mut parts).for_each(|(column, space)| column.write(segment, rows.clone(), space, 0));
        parts
    }

    /// For more numbers than a batch has.
    pub fn make_room(&mut self, count: usize) {
        let len = BEFORE + count.next_multiple_of(BLOCK) + BLOCK + MORE;
        if self.numbers.len() < len {
            self.numbers.resize(len, T::default());
        }
    }

    /// How many numbers can be written.
    fn room(&self) -> usize {
        self.numbers.len() - BEFORE - BLOCK - MORE
    }

    /// From the first number on.
    pub fn numbers(&self) -> &[T] {
        &self.numbers[BEFORE..]
    }

    pub fn numbers_mut(&mut self) -> &mut [T] {
        &mut self.numbers[BEFORE..]
    }
}

/// The values of a dictionary.
pub struct Entries {
    /// No others have the same one.
    number: u64,
    /// As in a batch.
    values: Vec<i64>,
    valid: Option<Arc<Vec<bool>>>,
    /// The same for a kernel, with zeros for codes that don't exist.
    table: Arc<Table>,
    /// If a [small table](Step::LookUpBytes) is enough: how many entries it has, how many bytes each one has, and what's added to them.
    small: Option<(usize, usize, i64)>,
    bits: usize,
}

/// Where some bytes are in their segment.
pub fn place(bytes: &[u8], segment: &[u8]) -> Range<usize> {
    let start = (bytes.as_ptr() as usize).wrapping_sub(segment.as_ptr() as usize);
    if bytes.is_empty() { 0..0 } else { start..start + bytes.len() }
}

impl Target<'_> {
    /// How many bits each number has.
    fn bits(self) -> usize {
        match self {
            Target::Batch(_, as_type) if as_type.stored() == ColumnType::Int32 => 32,
            Target::Lengths | Target::Codes(_) | Target::Scaled { is_short: true, .. } => 32,
            _ => 64,
        }
    }

    fn of(self, value: i128) -> i64 {
        self.fitting(value).unwrap_or_else(|| broken(OUTSIDE))
    }

    fn fitting(self, value: i128) -> Option<i64> {
        match self {
            Target::Batch(ty, as_type) => fitting(value, ty, as_type),
            Target::Places | Target::Lengths | Target::Codes(_) => i64::try_from(value).ok().filter(|value| (0..=self.limits()[1]).contains(value)),
            Target::Whole => Some(value as i64),
            Target::Times(by) => i64::try_from(value * by as i128).ok(),
            Target::Scaled { by: [up, down], is_short: true } => Some((value as f32 * up as f32 * down as f32).to_bits() as i32 as i64),
            Target::Scaled { by: [up, down], is_short: false } => Some((value as f64 * up * down).to_bits() as i64),
        }
    }

    /// The number of all rows that don't have another one. If it doesn't fit, that's only an error if there are any, so then it's one that's outside of these limits, which have to be checked later.
    fn of_most(self, value: i128) -> (i64, Option<[i64; 2]>) {
        if let Some(value) = self.fitting(value) {
            return (value, None);
        }
        let [least, most] = if self.change().is_some_and(|(_, times)| times != 1) { self.limits_of_product() } else { self.limits() };
        let is_below_all = most == i64::MAX || self.bits() == 32 && most == i32::MAX as i64;
        (if is_below_all { least - 1 } else { most + 1 }, Some([least, most]))
    }

    /// What has to be added to the numbers of a file, and what they are multiplied with after that. `None` if it's something else that has to happen to them.
    fn change(self) -> Option<(i128, i64)> {
        let ty = match self {
            Target::Batch(ty, _) => ty,
            Target::Times(by) => return Some((0, by)),
            Target::Places | Target::Lengths | Target::Codes(_) | Target::Whole | Target::Scaled { .. } => return Some((0, 1)),
        };
        Some(match &ty.kind {
            Kind::Number(Number::F16) => return None,
            Kind::Number(Number::U64) => (i64::MIN as i128, 1),
            Kind::Extension(of) => match of.meaning {
                Meaning::Date(Unit::Days) => (0, 1),
                Meaning::Time(unit) | Meaning::Timestamp { unit, .. } => match unit {
                    Unit::Nanoseconds | Unit::Microseconds => (0, 1),
                    Unit::Milliseconds => (0, 1000),
                    Unit::Seconds => (0, 1_000_000),
                    Unit::Days => return None,
                },
                _ => return None,
            },
            _ => (0, 1),
        })
    }

    fn limits(self) -> [i64; 2] {
        match self {
            Target::Batch(_, as_type) => {
                let limits = if matches!(as_type, Type::Boolean | Type::Time | Type::TimeNs | Type::Decimal { .. }) { as_type.limits() } else { extension::Bounds::new(as_type.stored().min(), as_type.stored().max()) };
                [limits.min, limits.max]
            }
            Target::Places => [0, i64::MAX],
            Target::Lengths => [0, i32::MAX as i64],
            Target::Codes(entries) => [0, entries as i64 - 1],
            Target::Whole | Target::Times(_) | Target::Scaled { .. } => [i64::MIN, i64::MAX],
        }
    }

    /// What's too large after multiplying becomes the largest number, and then it's outside.
    fn limits_of_product(self) -> [i64; 2] {
        let [least, most] = self.limits();
        [least.max(i64::MIN + 1), most.min(i64::MAX - 1)]
    }

    fn is_float(self) -> bool {
        matches!(self, Target::Batch(DType { kind: Kind::Number(number), .. }, _) if number.is_float())
    }
}

// ---- From arrays ----

impl Column {
    /// 1 for each struct that's there, and null for the others.
    pub fn of_structs(array: &Array, segment: &[u8], room: &Room) -> Option<Self> {
        let Encoding::Struct { field: None, valid } = &array.encoding else { return None };
        let valid = Bits::of_valid(valid, segment, room)?;
        Some(Column { len: array.len, bits: 32, numbers: Numbers::Same(1), others: vec![], times: 1, limits: None, valid, known: Known::Nothing, dictionary: None })
    }

    /// `None` if there's no fast way.
    pub fn of(array: &Array, target: Target, segment: &[u8], room: &Room) -> Option<Self> {
        let simple = |numbers: Numbers, valid: Bits| Column { len: array.len, bits: target.bits(), numbers, others: vec![], times: 1, limits: None, valid, known: Known::Nothing, dictionary: None };
        let valid = |valid| Bits::of_valid(valid, segment, room);
        Some(match &array.encoding {
            Encoding::Nulls => simple(Numbers::Same(0), Bits::All(false)),
            Encoding::Constant(value) if value.valid.is_some() => simple(Numbers::Same(0), Bits::All(false)),
            Encoding::Constant(value) => simple(Numbers::Same(target.of(value.as_numbers()[0])), Bits::All(true)),
            Encoding::Same(of) => Column::of(of, target, segment, room)?,
            Encoding::Masked { values, valid: of_all } => Column::of(values, target, segment, room)?.and_valid(valid(of_all)?),
            Encoding::Struct { field: Some(field), valid: of_all } => Column::of(field, target, segment, room)?.and_valid(valid(of_all)?),
            Encoding::Bits { bytes, offset, valid: of_all } => simple(Numbers::Booleans(Bits::InFile { place: place(bytes, segment), offset: *offset }), valid(of_all)?),
            // As floats, they aren't at the same distance anymore.
            Encoding::Sequence { first, step } if !matches!(target, Target::Scaled { .. }) => {
                let last = first + step * array.len.saturating_sub(1) as i128;
                array.ty.number().checked(last);
                let (first, last) = (target.of(*first), target.of(last));
                // Both ends can be shown, so everything between them can be as well.
                let (_, times) = target.change()?;
                simple(Numbers::Sequence(first, if first == last { 0 } else { i64::try_from(*step).ok()?.checked_mul(times)? }), Bits::All(true))
            }
            Encoding::Sparse { fill, patches } => {
                let has_fill = fill.valid.is_none();
                let (most, limits) = if has_fill { target.of_most(fill.as_numbers()[0]) } else { (0, None) };
                let mut column = Column { limits, ..simple(Numbers::Same(most), Bits::All(has_fill)) };
                let values = Column::of(&patches.values, target, segment, room)?;
                let places = Arc::new(Column::places(patches, segment, room)?);
                if !has_fill || !values.valid.is_all() {
                    let each = values.all_valid(segment, room);
                    column.valid = Bits::Except { of: Box::new(column.valid), places: places.clone(), each };
                }
                column.others.push(Others { places, values: values.all(segment, room) });
                column
            }
            Encoding::Runs { ends, offset, values } => {
                let values = Column::of(values, target, segment, room)?;
                let ends = Column::ends(ends, segment, room)?;
                let valid = if values.valid.is_all() { Bits::All(true) } else { Bits::Runs { ends: ends.clone(), offset: *offset, each: values.all_valid(segment, room) } };
                simple(Numbers::Runs { ends, offset: *offset, values: values.all(segment, room) }, valid)
            }
            Encoding::Dictionary { codes, values } => {
                Entries::are_worth_it(values.len, codes.len).then_some(())?;
                let values = Column::of(values, target, segment, room)?;
                Column::of_codes(codes, Arc::new(Entries::new(&values, target, segment, room)), segment, room)?
            }
            Encoding::Chunked { starts, chunks } => {
                let pieces: Vec<Column> = chunks.iter().map(|chunk| Column::of(chunk, target, segment, room)).collect::<Option<_>>()?;
                let valid = if pieces.iter().all(|piece| piece.valid.is_all()) { Bits::All(true) } else { Bits::Pieces { starts: starts.clone(), pieces: pieces.iter().map(|piece| piece.valid.clone()).collect() } };
                simple(Numbers::Pieces { starts: starts.clone(), pieces }, valid)
            }
            Encoding::Moments { in_a_second, parts } => {
                let (_, times) = target.change()?;
                let second = *in_a_second as i64 * times;
                // The other two only have a day together. If a writer has more in them, that's cut off.
                let days = Column::of(&parts[0], Target::Times(86_400 * second), segment, room)?;
                let [seconds, rest] = [1, 2].map(|part| Column::of(&parts[part], Target::Whole, segment, room));
                let valid = days.valid.clone();
                simple(Numbers::Moments { parts: Box::new([days, seconds?, rest?]), units: [second, times] }, valid)
            }
            Encoding::Halves { first, codes, rest, rest_bits, patches } => {
                if let Some(column) = Column::of_packed_halves((first, codes), (rest, *rest_bits), patches.as_ref(), target, segment, room) {
                    return Some(column);
                }
                let codes = Column::of(codes, Target::Places, segment, room)?;
                let rest = Column::of(rest, Target::Places, segment, room)?;
                let shifted = |first: i64| first << rest_bits;
                let others = match patches {
                    Some(patches) => {
                        let values = Column::of(&patches.values, Target::Places, segment, room)?.all(segment, room);
                        Others { places: Arc::new(Column::places(patches, segment, room)?), values: values.into_iter().map(shifted).collect() }
                    }
                    None => Others { places: Arc::default(), values: vec![] },
                };
                let valid = codes.valid.clone();
                let first = first.iter().map(|first| shifted(*first as i64)).chain(std::iter::repeat(0)).take(first.len().next_power_of_two()).collect();
                simple(Numbers::Halves { codes: Box::new(codes), first, others, rest: Box::new(rest) }, valid)
            }
            Encoding::BlockRuns { starts, offset, indices, values } => {
                let values = Column::of(values, target, segment, room)?;
                values.valid.is_all().then_some(())?;
                let codes = Column::of(indices, Target::Places, segment, room)?;
                let valid = if codes.valid.is_all() { Bits::All(true) } else { Bits::After { of: Box::new(codes.valid.clone()), skipped: *offset } };
                let count = values.len;
                let starts = starts.iter().map(|start| start - starts[0]).chain([count]).map(|start| start.min(count)).collect();
                simple(Numbers::BlockCodes { codes: Box::new(codes), starts, offset: *offset, values: values.all(segment, room) }, valid)
            }
            // Whatever stores the same number only once also does this once for it, such as a dictionary.
            Encoding::Scaled { by, numbers, patches } if target.is_float() => {
                let mut column = Column::of(numbers, Target::Scaled { by: *by, is_short: array.ty.number() == Number::F32 }, segment, room)?;
                if let Some(patches) = patches {
                    let values = Column::of(&patches.values, target, segment, room)?;
                    values.valid.is_all().then_some(())?;
                    column.others.push(Others { places: Arc::new(Column::places(patches, segment, room)?), values: values.all(segment, room) });
                    // They don't have a code.
                    column.dictionary = None;
                }
                column
            }
            _ => Building::of(array, segment, room)?.finish(target, array.len)?,
        })
    }

    /// The entries that its numbers are from, if they are from a dictionary.
    pub fn entries(&self) -> Option<&Arc<Entries>> {
        self.dictionary.as_ref().map(|(entries, _)| entries)
    }

    /// Floats in two halves, if that's stored as the official writer does it: with at most 16 different first halves.
    fn of_packed_halves((first, codes): (&[i128], &Array), (rest, rest_bits): (&Array, usize), patches: Option<&Patches>, target: Target, segment: &[u8], room: &Room) -> Option<Self> {
        const MOST: usize = 16;
        (first.len() <= MOST).then_some(())?;
        // Patches can have any code, so there has to be something for all of them.
        let entries = Entries::of(first.iter().map(|first| *first as i64).chain(std::iter::repeat(0)).take(MOST).collect(), None, target.bits(), room);
        let mut first = Column::of_codes(codes, Arc::new(entries), segment, room).filter(|column| matches!(&column.numbers, Numbers::Packed { few, .. } if 1 << few.width <= MOST))?;
        let rest = Column::of(rest, if target.bits() == 32 { Target::Lengths } else { Target::Places }, segment, room)?;
        if let Some(patches) = patches {
            let values = Column::of(&patches.values, Target::Places, segment, room)?.all(segment, room);
            first.others.push(Others { places: Arc::new(Column::places(patches, segment, room)?), values });
        }
        let (len, bits, valid) = (codes.len, target.bits(), first.valid.clone());
        Some(Column { len, bits, numbers: Numbers::PackedHalves { first: Box::new(first), rest: Box::new(rest), rest_bits }, others: vec![], times: 1, limits: None, valid, known: Known::Nothing, dictionary: None })
    }

    /// Numbers that belong to the entries of a dictionary.
    pub fn of_codes(codes: &Array, entries: Arc<Entries>, segment: &[u8], room: &Room) -> Option<Self> {
        let (len, count) = (codes.len, entries.values.len());
        let building = Building::of(codes, segment, room);
        // Codes that aren't the same everywhere, and that nothing but a number was added to.
        let fast = building.filter(|building| building.steps.is_empty() && building.same.is_none() && building.from.is_none()).and_then(|mut building| {
            let first = usize::try_from(building.pending).ok()?;
            // How many entries there have to be at least, so that no code needs a check.
            let needed = match building.source {
                Source::Packed { width, .. } => first.checked_add(1usize.checked_shl(width as u32)?)?,
                Source::Plain { .. } => 1,
            };
            let (steps, arguments, table) = match entries.small {
                Some((entries_of_table, bytes, added)) if first == 0 => {
                    let widen = Step::Widen { to: entries.bits, signed: false };
                    let mut steps = vec![Step::LookUpBytes { entries: entries_of_table, bytes }, widen];
                    let mut arguments = vec![0];
                    if added != 0 {
                        steps.push(Step::Add);
                        arguments.push(added as u64);
                    }
                    (steps, arguments, entries.small_table(entries_of_table, bytes, added))
                }
                _ if needed > entries.padded() => {
                    // Usually, there's an entry for more than half of all codes.
                    (needed <= (4 * count).max(BLOCK)).then_some(())?;
                    room.take(needed, entries.bits / 8);
                    (vec![Step::LookUp { to: entries.bits }], vec![0], Arc::new(entries.table_with(needed)))
                }
                _ => (vec![Step::LookUp { to: entries.bits }], vec![0], entries.table.clone()),
            };
            let others = building.others.iter().map(|(places, codes)| {
                let value = |code: &i128| usize::try_from(*code).ok().and_then(|code| entries.values.get(code)).copied().unwrap_or_else(|| broken("a code in it isn't in its dictionary"));
                Others { places: places.clone(), values: codes.iter().map(value).collect() }
            });
            let others = others.collect();
            let numbers = building.numbers(steps, arguments, Some(Dictionary { table, first }));
            Some(Column { len, bits: entries.bits, numbers, others, times: 1, limits: None, valid: building.valid, known: Known::Among(entries.clone()), dictionary: None })
        });
        let of_entries = |codes: Column| Bits::OfEntries { codes: Arc::new(codes), each: entries.valid.clone().expect("only if there are nulls") };
        if let Some(mut column) = fast {
            if entries.valid.is_some() {
                column = column.and_valid(of_entries(Column::of(codes, Target::Places, segment, room)?));
            }
            let codes = Column::of(codes, Target::Codes(count), segment, room);
            return Some(Column { dictionary: codes.map(|codes| (entries, Box::new(codes))), ..column });
        }
        let codes_of = || Column::of(codes, Target::Places, segment, room);
        let codes = codes_of()?;
        let column = |numbers: Numbers, valid: Bits, dictionary| Column { len, bits: entries.bits, numbers, others: vec![], times: 1, limits: None, valid, known: Known::Nothing, dictionary };
        // Every run has a single value.
        if let Column { numbers: Numbers::Runs { ends, offset, values: codes_of_runs }, others, valid, .. } = &codes
            && others.is_empty()
            && let Some(values) = codes_of_runs.iter().map(|code| entries.values.get(*code as usize).copied()).collect()
        {
            let (ends, offset, mut valid) = (ends.clone(), *offset, valid.clone());
            if let Some(each) = &entries.valid {
                valid = valid.and(Bits::Runs { ends: ends.clone(), offset, each: codes_of_runs.iter().map(|code| each[*code as usize]).collect() });
            }
            let only_codes = Column::codes(Numbers::Runs { ends: ends.clone(), offset, values: codes_of_runs.clone() }, vec![], len);
            return Some(column(Numbers::Runs { ends, offset, values }, valid, Some((entries.clone(), Box::new(only_codes)))));
        }
        let mut valid = codes.valid.clone();
        if entries.valid.is_some() {
            valid = valid.and(of_entries(codes_of()?));
        }
        let chain = Chain { source: Source::Plain { word: 64 }, steps: vec![Step::LookUp { to: entries.bits }] };
        let kernel = Kernel::new(chain, vec![0], Some(Dictionary { table: entries.table.clone(), first: 0 }));
        Some(column(Numbers::Codes { codes: Box::new(codes), values: entries.clone(), kernel }, valid, None))
    }

    /// Only these rows aren't null, and that's the same for its codes.
    fn and_valid(self, valid: Bits) -> Self {
        let dictionary = self.dictionary.map(|(entries, codes)| (entries, Box::new(codes.and_valid(valid.clone()))));
        Column { valid: self.valid.and(valid), dictionary, ..self }
    }

    /// Which run each row belongs to, as a code.
    pub fn numbers_of_runs(ends: Arc<Vec<i64>>, offset: usize, len: usize) -> Self {
        let values = (0..ends.len() as i64).collect();
        Column::codes(Numbers::Runs { ends, offset, values }, vec![], len)
    }

    /// The codes 1, 2, 3 and so on for the rows at these places, and 0 for all others.
    pub fn numbers_of_places(places: Arc<Vec<i64>>, len: usize) -> Self {
        let values = (1..=places.len() as i64).collect();
        Column::codes(Numbers::Same(0), vec![Others { places, values }], len)
    }

    fn codes(numbers: Numbers, others: Vec<Others>, len: usize) -> Self {
        Column { len, bits: 32, numbers, others, times: 1, limits: None, valid: Bits::All(true), known: Known::Nothing, dictionary: None }
    }

    /// Where runs end, all of them at once.
    pub fn ends(ends: &Ascending, segment: &[u8], room: &Room) -> Option<Arc<Vec<i64>>> {
        let all: Vec<i64> = Column::of(&ends.array, Target::Places, segment, room)?.all(segment, room);
        require(all.is_sorted(), "places in it aren't in order");
        require(ends.least_end == 0 || all.last().is_some_and(|end| *end as usize >= ends.least_end), "the runs in it end before the last row");
        Some(Arc::new(all))
    }

    /// Which rows have another value, counted from the first one. Those before it are negative.
    pub fn places(patches: &Patches, segment: &[u8], room: &Room) -> Option<Vec<i64>> {
        let offset = i64::try_from(patches.offset).ok()?;
        let mut all: Vec<i64> = Column::of(&patches.positions.array, Target::Places, segment, room)?.all(segment, room);
        require(all.is_sorted(), "places in it aren't in order");
        all.iter_mut().for_each(|place| *place -= offset);
        Some(all)
    }
}

impl Entries {
    /// Whether to decode all entries of a dictionary at once. If there are far more than rows, most of them aren't needed, and there may not even be enough memory. The official writer starts another
    /// dictionary after 65,535 of them.
    pub fn are_worth_it(entries: usize, rows: usize) -> bool {
        entries / 4 <= rows.max(BATCH) && entries <= 1 << 24
    }

    pub fn new(values: &Column, target: Target, segment: &[u8], room: &Room) -> Self {
        let bits = target.bits();
        let valid = (!values.valid.is_all()).then(|| Arc::new(values.all_valid(segment, room)));
        Entries::of(values.all(segment, room), valid, bits, room)
    }

    fn of(values: Vec<i64>, valid: Option<Arc<Vec<bool>>>, bits: usize, room: &Room) -> Self {
        room.take(values.len().next_power_of_two(), bits / 8);
        let (least, most) = (values.iter().min().copied().unwrap_or(0), values.iter().max().copied().unwrap_or(0));
        let bytes = match most.wrapping_sub(least) as u64 {
            0..0x100 => 1,
            0x100..0x1_0000 => 2,
            0x1_0000..0x1_0000_0000 => 4,
            _ => 8,
        };
        // Nothing has to be added if they are small enough without that.
        let added = if least >= 0 && most >> (8 * bytes).min(63) == 0 { 0 } else { least };
        let small = match values.len() {
            ..=16 if bytes < bits / 8 => Some((16, bytes, added)),
            ..=64 if bytes <= 2 => Some((64, bytes, added)),
            _ => None,
        };
        static NUMBER: AtomicU64 = AtomicU64::new(1);
        let mut entries = Entries { number: NUMBER.fetch_add(1, Relaxed), values, valid, table: Arc::new(Table::Int32(vec![])), small, bits };
        entries.table = Arc::new(entries.table_with(entries.values.len().next_power_of_two()));
        entries
    }

    #[cfg(test)]
    pub fn get(&self, code: usize) -> i64 {
        match &*self.table {
            Table::Int32(values) => values[code] as i64,
            Table::Int64(values) => values[code],
            Table::Bytes { .. } => unreachable!("that's only for a kernel"),
        }
    }

    /// For the engine. `None` if there are no entries.
    pub fn dictionary(&self) -> Option<NumberDictionary> {
        let entries = match &*self.table {
            Table::Int32(values) => values.as_ptr().cast(),
            Table::Int64(values) => values.as_ptr().cast(),
            Table::Bytes { .. } => unreachable!("that's only for a kernel"),
        };
        let count = self.values.len();
        // Each code is compared with the number of entries.
        (count > 0).then_some(NumberDictionary { entries, count, number: self.number, codes: count })
    }

    /// Up to which code the table has an entry.
    fn padded(&self) -> usize {
        self.values.len().next_power_of_two()
    }

    fn table_with(&self, len: usize) -> Table {
        let padded = self.values.iter().copied().chain(std::iter::repeat(0)).take(len);
        if self.bits == 32 { Table::Int32(padded.map(|value| value as i32).collect()) } else { Table::Int64(padded.collect()) }
    }

    fn small_table(&self, entries: usize, bytes: usize, added: i64) -> Arc<Table> {
        let mut planes = vec![0; entries * bytes];
        for (number, value) in self.values.iter().enumerate() {
            let value = value.wrapping_sub(added).to_le_bytes();
            (0..bytes).for_each(|byte| planes[byte * entries + number] = value[byte]);
        }
        Arc::new(Table::Bytes { entries, planes })
    }
}

/// The most steps of a chain. Kernels stay in memory, so nobody should be able to make a file that needs any number of different ones. No writer needs more than these.
const MOST_STEPS: usize = 6;

/// A chain that isn't finished yet.
struct Building {
    source: Source,
    place: Range<usize>,
    offset: usize,
    /// Where the numbers come from if they aren't in the file like that.
    from: Option<Box<Column>>,
    steps: Vec<Step>,
    arguments: Vec<u64>,
    /// What isn't added yet, but certainly fits.
    pending: i128,
    /// How large and how small the numbers can be before that, given their type and their number of bits.
    range: [i128; 2],
    /// If all numbers are the same, that's the one.
    same: Option<i128>,
    is_float: bool,
    /// Values that take the place of others, with everything that has happened so far. The bits of floats are numbers as well.
    others: Vec<(Arc<Vec<i64>>, Vec<i128>)>,
    valid: Bits,
}

impl Building {
    fn of(array: &Array, segment: &[u8], room: &Room) -> Option<Self> {
        let number = array.ty.number_or_none();
        let source = |source: Source, bytes: &[u8], offset: usize, range: [i128; 2], is_float: bool, valid: &Option<Box<Array>>| {
            let valid = Bits::of_valid(valid, segment, room)?;
            Some(Building { source, place: place(bytes, segment), offset, from: None, steps: vec![], arguments: vec![], pending: 0, range, same: None, is_float, others: vec![], valid })
        };
        Some(match &array.encoding {
            Encoding::Plain { number, bytes, valid } => {
                (*number != Number::F16).then_some(())?;
                source(Source::Plain { word: number.bits() }, bytes, 0, full(*number), number.is_float(), valid)?
            }
            Encoding::Decimals { size, bytes, valid } if *size <= 8 => {
                let most = 1i128 << (8 * size - 1);
                source(Source::Plain { word: 8 * size }, bytes, 0, [-most, most - 1], false, valid)?
            }
            Encoding::Packed { packed: Packed { bytes, width, word, offset }, patches, valid } => {
                // Numbers with fewer bits than their type are never negative.
                let range = if width == word { full(number?) } else { [0, (1 << width) - 1] };
                let mut building = source(Source::Packed { word: *word, width: *width }, bytes, *offset, range, false, valid)?;
                building.same = (*width == 0).then_some(0);
                building.with_others(patches, segment, room)?
            }
            Encoding::Added { number: added, to } => {
                let mut building = Building::of(to, segment, room)?;
                let ([least, most], [low, high]) = (full(number?), building.range);
                if low + building.pending + added < least || high + building.pending + added > most {
                    // Some would have more bits than their type.
                    building.add_pending();
                    building.push(Step::Add, &[*added as u64], [least, most]);
                } else {
                    building.pending += added;
                }
                building.change(|value| number.expect("it was there above").wrapped(value + added));
                building
            }
            Encoding::ZigZag(of) => {
                let mut building = Building::of(of, segment, room)?;
                building.add_pending();
                let [low, high] = building.range;
                (low >= 0).then_some(())?;
                building.push(Step::ZigZag, &[], [-(high + 1) / 2, high / 2]);
                building.change(|value| value >> 1 ^ -(value & 1));
                building
            }
            Encoding::Same(of) => Building::of(of, segment, room)?,
            Encoding::Dictionary { .. } | Encoding::Runs { .. } | Encoding::Sparse { .. } | Encoding::Chunked { .. } | Encoding::BlockRuns { .. } | Encoding::Sequence { .. } if matches!(number, Some(Number::I64 | Number::U64)) => {
                let column = Column::of(array, Target::Whole, segment, room)?;
                let mut building = source(Source::Plain { word: 64 }, &[], 0, full(number?), false, &None)?;
                building.valid = column.valid.clone();
                building.from = Some(Box::new(column));
                building
            }
            _ => return None,
        })
    }

    fn with_others(mut self, patches: &Option<Patches>, segment: &[u8], room: &Room) -> Option<Self> {
        if let Some(patches) = patches {
            let number = patches.values.ty.number_or_none()?;
            let values = match (number.is_float(), number) {
                (true, _) => Column::of(&patches.values, Target::Batch(&patches.values.ty, if number == Number::F32 { Type::Float32 } else { Type::Float64 }), segment, room)?,
                // The bits of those that are above all numbers with a sign.
                (false, Number::U64) => Column::of(&patches.values, Target::Batch(&patches.values.ty, Type::UInt64), segment, room)?,
                (false, _) => Column::of(&patches.values, Target::Batch(&patches.values.ty, Type::Int64), segment, room)?,
            };
            values.valid.is_all().then_some(())?;
            let places = Arc::new(Column::places(patches, segment, room)?);
            room.take(places.len(), 16);
            let numbers: Vec<i64> = values.all(segment, room);
            let value = |value: &i64| if number == Number::U64 { *value as i128 - i64::MIN as i128 } else if number.is_float() { number.wrapped(*value as i128) } else { *value as i128 };
            self.others.push((places, numbers.iter().map(value).collect()));
        }
        Some(self)
    }

    /// What happens to single values.
    fn change(&mut self, change: impl Fn(i128) -> i128) {
        self.same = self.same.map(&change);
        self.others.iter_mut().flat_map(|(_, values)| values).for_each(|value| *value = change(*value));
    }

    fn push(&mut self, step: Step, arguments: &[u64], range: [i128; 2]) {
        self.steps.push(step);
        self.arguments.extend(arguments);
        self.range = range;
    }

    fn add_pending(&mut self) {
        let pending = std::mem::take(&mut self.pending);
        if pending != 0 {
            self.push(Step::Add, &[pending as u64], self.range.map(|end| end + pending));
        }
    }

    fn numbers(&mut self, steps: Vec<Step>, arguments: Vec<u64>, dictionary: Option<Dictionary>) -> Numbers {
        let kernel = Kernel::new(Chain { source: self.source, steps: steps.clone() }, arguments.clone(), dictionary.clone());
        let place = self.place.clone();
        if let Some(of) = self.from.take() {
            return Numbers::Through { kernel, of };
        }
        match self.source {
            Source::Packed { word, width } => Numbers::Packed { kernel, few: Few { word, width, steps, arguments, dictionary, kernel: OnceLock::new() }, place, offset: self.offset },
            Source::Plain { .. } => Numbers::Plain { kernel, place },
        }
    }

    fn finish(mut self, target: Target, len: usize) -> Option<Column> {
        let ((added, times), bits, word) = (target.change()?, target.bits(), self.source.word());
        (word <= bits && self.is_float == target.is_float()).then_some(())?;
        let others = std::mem::take(&mut self.others);
        let others = others.into_iter().map(|(places, values)| Others { places, values: values.into_iter().map(|value| target.of(value)).collect() }).collect();
        let valid = std::mem::replace(&mut self.valid, Bits::All(true));
        if let Some(value) = self.same {
            let (value, limits) = target.of_most(value);
            return Some(Column { len, bits, numbers: Numbers::Same(value), others, times: 1, limits, valid, known: Known::Nothing, dictionary: None });
        }
        let [low, high] = self.range;
        self.pending += added;
        if word < bits {
            self.push(Step::Widen { to: bits, signed: low < 0 }, &[], [low, high]);
        }
        self.add_pending();
        if let Target::Scaled { by, is_short } = target {
            let by = by.map(|by| if is_short { (by as f32).to_bits() as u64 } else { by.to_bits() });
            self.push(Step::Scale, &by, [0, 0]);
            self.is_float = true;
        }
        let ([low, high], [least, most]) = (self.range, target.limits());
        let [least, most] = if times == 1 { [least, most] } else { target.limits_of_product() };
        let is_inside = low * times as i128 >= least as i128 && high * times as i128 <= most as i128;
        let limits = (!self.is_float && !is_inside && !matches!(target, Target::Whole)).then_some([least, most]);
        (self.steps.len() <= MOST_STEPS).then_some(())?;
        let numbers = self.numbers(self.steps.clone(), self.arguments.clone(), None);
        let known = if self.is_float || !is_inside { Known::Nothing } else { Known::Between([(low * times as i128) as i64, (high * times as i128) as i64]) };
        Some(Column { len, bits, numbers, others, times, limits, valid, known, dictionary: None })
    }
}

/// All numbers of a type.
fn full(number: Number) -> [i128; 2] {
    match (number.is_float(), number.is_signed()) {
        (true, _) => [0, 0],
        (_, true) => [-(1i128 << (number.bits() - 1)), (1i128 << (number.bits() - 1)) - 1],
        _ => [0, (1i128 << number.bits()) - 1],
    }
}

// ---- To rows ----

impl Column {
    /// Whether any of the numbers can match, given whether any one between two others can, and whether any of some can. That only looks at what's there once for many rows.
    pub fn can_match(&self, can_match: &dyn Fn(i64, i64) -> bool, any: &dyn Fn(&[i64]) -> bool) -> bool {
        if let Bits::All(false) = self.valid {
            return false;
        }
        let can_match_mostly = match &self.numbers {
            Numbers::Same(value) => can_match(*value, *value),
            Numbers::Sequence(first, step) => {
                let last = first.wrapping_add(step.wrapping_mul(self.len.saturating_sub(1) as i64));
                can_match(*first.min(&last), *first.max(&last))
            }
            // With short ones, it's better to look at the rows right away.
            Numbers::Runs { values, .. } => values.len() * 8 > self.len || any(values),
            Numbers::Codes { values, .. } => any(&values.values),
            Numbers::Pieces { pieces, .. } => pieces.iter().any(|piece| piece.can_match(can_match, any)),
            _ => match &self.known {
                Known::Nothing => true,
                Known::Between([least, most]) => can_match(*least, *most),
                Known::Among(entries) => any(&entries.values),
            },
        };
        can_match_mostly || self.others.iter().any(|others| any(&others.values))
    }

    /// Writes the numbers of some rows from this place on. Those before it stay as they are, and there can be anything after them. At most [`BATCH`] can be there after that, unless somebody has
    /// [made more room](Space::make_room), and one more, for where the last text ends.
    pub fn write<T: Stored>(&self, segment: &[u8], rows: Range<usize>, space: &mut Space<T>, at: usize) {
        assert!(rows.end <= self.len && rows.len() <= BATCH + 1 && at + rows.len() <= space.room() + 1 && 8 * size_of::<T>() == self.bits, "a piece only has its own rows");
        if rows.is_empty() {
            return;
        }
        match &self.numbers {
            Numbers::Same(value) => space.numbers_mut()[at..at + rows.len()].fill(T::from_i64(*value)),
            Numbers::Sequence(first, step) => {
                let first = first.wrapping_add(step.wrapping_mul(rows.start as i64));
                space.numbers_mut()[at..at + rows.len()].iter_mut().enumerate().for_each(|(i, number)| *number = T::from_i64(first.wrapping_add(step.wrapping_mul(i as i64))));
            }
            Numbers::Packed { kernel, place, offset, .. } => {
                let (start, end) = (rows.start + offset, rows.end + offset);
                let (blocks, skipped) = (start / BLOCK..end.div_ceil(BLOCK), start % BLOCK);
                let bytes = &segment[place.clone()];
                if at == 0 || skipped == 0 {
                    kernel.unpack(bytes, blocks, &mut space.numbers[BEFORE + at - skipped..], &mut space.buffer);
                } else {
                    // That would overwrite the numbers before it.
                    space.spare.resize(BATCH.next_multiple_of(BLOCK) + BLOCK, T::default());
                    kernel.unpack(bytes, blocks, &mut space.spare, &mut space.buffer);
                    space.numbers[BEFORE + at..][..rows.len()].copy_from_slice(&space.spare[skipped..][..rows.len()]);
                }
            }
            Numbers::Plain { kernel, place } => {
                let size = kernel.word() / 8;
                kernel.convert(&segment[place.clone()][rows.start * size..rows.end * size], &mut space.numbers_mut()[at..]);
            }
            Numbers::Through { kernel, of } => {
                let parts = space.parts(segment, [&**of], rows.clone());
                kernel.convert_numbers(&parts[0].numbers()[..rows.len()], &mut space.numbers_mut()[at..]);
                space.parts = parts;
            }
            Numbers::Runs { ends, offset, values } => {
                let run = ends.partition_point(|end| *end as usize <= rows.start + offset);
                repeat_runs(&ends[run..], &values[run..], rows.start + offset..rows.end + offset, &mut space.numbers_mut()[at..]);
            }
            Numbers::Booleans(bits) => {
                let mut words = [0; BATCH / 64 + 1];
                bits.write(segment, rows.clone(), &mut words, 0);
                space.numbers_mut()[at..at + rows.len()].iter_mut().enumerate().for_each(|(i, number)| *number = T::from_i64((words[i / 64] >> (i % 64) & 1) as i64));
            }
            Numbers::Codes { codes, values, kernel } => {
                let mut parts = space.parts(segment, [&**codes], rows.clone());
                let codes = &mut parts[0].numbers_mut()[..rows.len()];
                let known = values.values.len() as i64;
                if codes.iter().fold(false, |any, code| any | (*code >= known)) {
                    // There can be any code in place of nulls. Tables always have an entry for 0, also if the dictionary is empty.
                    for (i, code) in codes.iter_mut().enumerate().filter(|(_, code)| **code >= known) {
                        require(!self.valid.is_set(segment, rows.start + i), "a code in it isn't in its dictionary");
                        *code = 0;
                    }
                }
                kernel.convert_numbers(codes, &mut space.numbers_mut()[at..]);
                space.parts = parts;
            }
            Numbers::BlockCodes { codes, starts, offset, values } => {
                let parts = space.parts(segment, [&**codes], rows.start + offset..rows.end + offset);
                let codes = &parts[0].numbers()[..rows.len()];
                let value = |(i, code): (usize, &i64)| {
                    let block = (rows.start + i + offset) / BLOCK;
                    let values = &values[starts[block]..starts[block + 1]];
                    values.get(*code as usize).copied().unwrap_or_else(|| {
                        require(!self.valid.is_set(segment, rows.start + i), "a code in it isn't in its dictionary");
                        0
                    })
                };
                space.numbers_mut()[at..].iter_mut().zip(codes.iter().enumerate()).for_each(|(number, code)| *number = T::from_i64(value(code)));
                space.parts = parts;
            }
            Numbers::Moments { parts: of, units } => {
                let [days, seconds, rest] = &**of;
                let parts = space.parts(segment, [days, seconds, rest], rows.clone());
                let out = T::as_i64(&mut space.numbers_mut()[at..]).expect("a moment has 64 bits");
                put_moments_together([0, 1, 2].map(|part| parts[part].numbers()), *units, rows.len(), out);
                space.parts = parts;
            }
            Numbers::Halves { codes, first, others, rest } => {
                let mut parts = space.parts(segment, [&**codes, rest], rows.clone());
                let [codes, rest] = &mut parts[..2] else { unreachable!("there are two") };
                let codes = &mut codes.numbers_mut()[..rows.len()];
                codes.iter_mut().for_each(|code| *code = first[*code as usize & (first.len() - 1)]);
                others.write(codes, rows.start);
                space.numbers_mut()[at..].iter_mut().zip(codes.iter().zip(rest.numbers())).for_each(|(number, (first, rest))| *number = T::from_i64(first | rest));
                space.parts = parts;
            }
            Numbers::PackedHalves { first, rest, rest_bits } => {
                first.write(segment, rows.clone(), space, at);
                let mut of_rest = space.rest.take().unwrap_or_default();
                rest.write(segment, rows.clone(), &mut of_rest, 0);
                let out = &mut space.numbers_mut()[at..at + rows.len()];
                out.iter_mut().zip(&of_rest.numbers()[..rows.len()]).for_each(|(number, rest)| *number = number.above(*rest_bits, *rest));
                space.rest = Some(of_rest);
            }
            Numbers::Pieces { starts, pieces } => {
                let mut number = starts.partition_point(|start| *start <= rows.start) - 1;
                let mut row = rows.start;
                while row < rows.end {
                    let end = starts[number + 1].min(rows.end);
                    pieces[number].write(segment, row - starts[number]..end - starts[number], space, at + row - rows.start);
                    (row, number) = (end, number + 1);
                }
            }
        }
        let out = &mut space.numbers_mut()[at..at + rows.len()];
        self.multiply(out);
        self.others.iter().for_each(|others| others.write(out, rows.start));
        self.check(out, |i| self.valid.is_set(segment, rows.start + i));
    }

    /// A single number.
    pub fn one<T: Stored>(&self, segment: &[u8], row: usize, space: &mut Space<T>) -> i64 {
        require(row < self.len, "it refers to something that isn't there");
        if !self.write_some(segment, row, &[0], space) {
            self.write(segment, row..row + 1, space, 0);
        }
        space.numbers()[0].to_i64()
    }

    /// The codes of a column with a [dictionary](Self::entries). Those of nulls mean nothing.
    pub fn write_codes(&self, segment: &[u8], rows: Range<usize>, space: &mut Space<i32>, at: usize) {
        self.dictionary.as_ref().expect("it has one").1.write(segment, rows, space, at);
    }

    /// The same with one of these numbers in place of each code, and 0 for nulls.
    pub fn write_as(&self, segment: &[u8], rows: Range<usize>, numbers: &[u32], space: &mut Space<i32>, at: usize) {
        let (entries, codes) = self.dictionary.as_ref().expect("it has one");
        if rows.is_empty() {
            return;
        }
        let number = |code: usize| if entries.valid.as_ref().is_none_or(|valid| valid[code]) { numbers[code] as i32 } else { 0 };
        if let Numbers::Runs { ends, offset, values } = &codes.numbers {
            // Once for each run.
            let rows = rows.start + offset..rows.end + offset;
            let [first, last] = [rows.start + 1, rows.end].map(|end| ends.partition_point(|other| *other < end as i64));
            let values: Vec<i64> = values[first..(last + 1).min(values.len())].iter().map(|code| number(*code as usize) as i64).collect();
            repeat_runs(&ends[first..first + values.len()], &values, rows, &mut space.numbers_mut()[at..]);
        } else {
            codes.write(segment, rows.clone(), space, at);
            space.numbers_mut()[at..at + rows.len()].iter_mut().for_each(|code| *code = number(*code as usize));
        }
        if !codes.valid.is_all() {
            let mut words = [0; BATCH / 64 + 1];
            codes.valid.write(segment, rows.clone(), &mut words, 0);
            space.numbers_mut()[at..].iter_mut().zip(0..rows.len()).filter(|(_, i)| words[i / 64] >> (i % 64) & 1 == 0).for_each(|(number, _)| *number = 0);
        }
    }

    /// Writes the numbers of a few rows that are in order, counted from this one, but only if that's faster than going through all of them. Returns whether it did that.
    pub fn write_some<T: Stored>(&self, segment: &[u8], start: usize, rows: &[u32], space: &mut Space<T>) -> bool {
        let Numbers::Packed { few, place, offset, .. } = &self.numbers else { return false };
        if !rows.is_sorted() {
            return false;
        }
        let mut bytes = std::mem::take(&mut space.bytes);
        bytes.clear();
        pick(&segment[place.clone()], few.word, few.width, rows.iter().map(|row| start + offset + *row as usize), &mut bytes);
        let kernel = few.kernel.get_or_init(|| Kernel::new(Chain { source: Source::Plain { word: few.word }, steps: few.steps.clone() }, few.arguments.clone(), few.dictionary.clone()));
        kernel.convert(&bytes, space.numbers_mut());
        space.bytes = bytes;
        let out = &mut space.numbers_mut()[..rows.len()];
        self.multiply(out);
        let (Some(first), Some(last)) = (rows.first(), rows.last()) else { return true };
        let (first, last) = ((start + *first as usize) as i64, (start + *last as usize) as i64);
        for Others { places, values } in &self.others {
            let from = places.partition_point(|place| *place < first);
            for (place, value) in places[from..].iter().zip(&values[from..]).take_while(|(place, _)| **place <= last) {
                if let Ok(i) = rows.binary_search(&((*place - start as i64) as u32)) {
                    out[i] = T::from_i64(*value);
                }
            }
        }
        self.check(out, |i| self.valid.is_set(segment, start + rows[i] as usize));
        true
    }

    fn multiply<T: Stored>(&self, out: &mut [T]) {
        if self.times == 1 {
            return;
        }
        let most = (i64::MAX / self.times) as u64;
        if out.iter().fold(true, |all, number| all & (number.to_i64().unsigned_abs() <= most)) {
            out.iter_mut().for_each(|number| *number = T::from_i64(number.to_i64().wrapping_mul(self.times)));
        } else {
            out.iter_mut().for_each(|number| *number = T::from_i64(number.to_i64().saturating_mul(self.times)));
        }
    }

    /// Whether all numbers that aren't null are inside of what their type allows.
    fn check<T: Stored>(&self, out: &mut [T], is_valid: impl Fn(usize) -> bool) {
        let Some([least, most]) = self.limits.filter(|limits| !T::are_within(out, *limits)) else { return };
        for (i, number) in out.iter_mut().enumerate().filter(|(_, number)| !(least..=most).contains(&number.to_i64())) {
            require(!is_valid(i), OUTSIDE);
            *number = T::default();
        }
    }

    /// The numbers of some rows, however many these are.
    pub fn some(&self, segment: &[u8], rows: Range<usize>) -> Vec<i64> {
        if self.bits == 32 { self.some_as::<i32>(segment, rows) } else { self.some_as::<i64>(segment, rows) }
    }

    fn some_as<T: Stored>(&self, segment: &[u8], rows: Range<usize>) -> Vec<i64> {
        let (mut all, mut space) = (Vec::with_capacity(rows.len()), Space::<T>::default());
        for start in rows.clone().step_by(BATCH) {
            let count = (rows.end - start).min(BATCH);
            self.write(segment, start..start + count, &mut space, 0);
            all.extend(space.numbers()[..count].iter().map(|number| number.to_i64()));
        }
        all
    }

    /// All of its numbers, and counts memory for them.
    pub fn all(&self, segment: &[u8], room: &Room) -> Vec<i64> {
        room.take(self.len, size_of::<i64>());
        self.some(segment, 0..self.len)
    }

    fn all_valid(&self, segment: &[u8], room: &Room) -> Vec<bool> {
        self.valid.all(segment, self.len, room)
    }
}
