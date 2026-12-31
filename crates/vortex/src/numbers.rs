//! Decodes numbers with [kernels].
//!
//! An [`Array`] says how a piece of a column is encoded. If it's about numbers, it becomes a [`Column`] here, whose chain runs in a single loop, for as many rows as somebody wants. What's rare
//! has no fast way, and then the array itself decodes its values.
//!
//! A column doesn't refer to the file, but only says where its bytes are in the segment. Whatever isn't about single rows is decoded once, when it's made: dictionaries, runs, and values that don't
//! fit into their encoding.

use crate::{
    array::{Array, Ascending, Encoding},
    batch::in_batch,
    bits::Bits,
    kernels::{Chain, Dictionary, Kernel, MORE, Source, Step, Stored, Table, repeat_runs},
    packed::{BLOCK, Packed, Patches, pick},
    types::{DType, Kind, Meaning, Number, Unit},
    values::Room,
};
use extension::{BATCH, ColumnType, Type, broken, require};
use std::{
    ops::Range,
    sync::{Arc, OnceLock},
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
}

enum Numbers {
    Same(i64),
    /// The first one, and how much larger each one is than the one before.
    Sequence(i64, i64),
    /// `offset` numbers of the first block aren't part of it.
    Packed { kernel: Kernel, few: Few, place: Range<usize>, offset: usize },
    Plain { kernel: Kernel, place: Range<usize> },
    /// See [`Bits::Runs`].
    Runs { ends: Arc<Vec<i64>>, offset: usize, values: Vec<i64> },
    /// As 0 and 1.
    Booleans(Bits),
    /// Codes that don't fit to a kernel for looking them up.
    Codes { codes: Box<Column>, values: Arc<Entries> },
    /// Several ones, given where each of them starts, and where the last one ends.
    Pieces { starts: Vec<usize>, pieces: Vec<Column> },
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
}

/// How many numbers there's room for before the first one.
const BEFORE: usize = BLOCK;

impl<T: Stored> Default for Space<T> {
    fn default() -> Self {
        Space { numbers: vec![T::default(); BEFORE + BATCH.next_multiple_of(BLOCK) + BLOCK + MORE], spare: vec![], buffer: vec![], bytes: vec![] }
    }
}

impl<T: Stored> Space<T> {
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
            _ => 64,
        }
    }

    fn of(self, value: i128) -> i64 {
        match self {
            Target::Batch(ty, as_type) => in_batch(value, ty, as_type),
            Target::Places => i64::try_from(value).ok().filter(|value| *value >= 0).unwrap_or_else(|| broken("a size in it is negative")),
        }
    }

    /// What has to be added to the numbers of a file, and what they are multiplied with after that. `None` if it's something else that has to happen to them.
    fn change(self) -> Option<(i128, i64)> {
        let Target::Batch(ty, _) = self else { return Some((0, 1)) };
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
        }
    }

    fn is_float(self) -> bool {
        matches!(self, Target::Batch(DType { kind: Kind::Number(number), .. }, _) if number.is_float())
    }
}

// ---- From arrays ----

impl Column {
    /// `None` if there's no fast way.
    pub fn of(array: &Array, target: Target, segment: &[u8], room: &Room) -> Option<Self> {
        let simple = |numbers: Numbers, valid: Bits| Column { len: array.len, bits: target.bits(), numbers, others: vec![], times: 1, limits: None, valid };
        let valid = |valid| Bits::of_valid(valid, segment, room);
        Some(match &array.encoding {
            Encoding::Nulls => simple(Numbers::Same(0), Bits::All(false)),
            Encoding::Constant(value) if value.valid.is_some() => simple(Numbers::Same(0), Bits::All(false)),
            Encoding::Constant(value) => simple(Numbers::Same(target.of(value.as_numbers()[0])), Bits::All(true)),
            Encoding::Same(of) => Column::of(of, target, segment, room)?,
            Encoding::Masked { values, valid: of_all } => Column::of(values, target, segment, room)?.and_valid(valid(of_all)?),
            Encoding::Struct { field: Some(field), valid: of_all } => Column::of(field, target, segment, room)?.and_valid(valid(of_all)?),
            Encoding::Bits { bytes, offset, valid: of_all } => simple(Numbers::Booleans(Bits::InFile { place: place(bytes, segment), offset: *offset }), valid(of_all)?),
            Encoding::Sequence { first, step } => {
                let last = first + step * array.len.saturating_sub(1) as i128;
                array.ty.number().checked(last);
                let (first, last) = (target.of(*first), target.of(last));
                // Both ends can be shown, so everything between them can be as well.
                let (_, times) = target.change()?;
                simple(Numbers::Sequence(first, if first == last { 0 } else { i64::try_from(*step).ok()?.checked_mul(times)? }), Bits::All(true))
            }
            Encoding::Sparse { fill, patches } => {
                let has_fill = fill.valid.is_none();
                let mut column = simple(Numbers::Same(if has_fill { target.of(fill.as_numbers()[0]) } else { 0 }), Bits::All(has_fill));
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
                let values = Column::of(values, target, segment, room)?;
                Column::of_codes(codes, Arc::new(Entries::new(&values, target, segment, room)), segment, room)?
            }
            Encoding::Chunked { starts, chunks } => {
                let pieces: Vec<Column> = chunks.iter().map(|chunk| Column::of(chunk, target, segment, room)).collect::<Option<_>>()?;
                // Only the rare case with nulls would need more here.
                pieces.iter().all(|piece| piece.valid.is_all()).then_some(())?;
                simple(Numbers::Pieces { starts: starts.clone(), pieces }, Bits::All(true))
            }
            _ => Building::of(array, segment, room)?.finish(target, array.len)?,
        })
    }

    /// Numbers that belong to the entries of a dictionary.
    pub fn of_codes(codes: &Array, entries: Arc<Entries>, segment: &[u8], room: &Room) -> Option<Self> {
        let (len, count) = (codes.len, entries.values.len());
        let building = Building::of(codes, segment, room);
        // Codes that aren't the same everywhere, and that nothing but a number was added to.
        let fast = building.filter(|building| building.steps.is_empty() && building.same.is_none()).and_then(|building| {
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
            Some(Column { len, bits: entries.bits, numbers, others, times: 1, limits: None, valid: building.valid })
        });
        let of_entries = |codes: Column| Bits::OfEntries { codes: Arc::new(codes), each: entries.valid.clone().expect("only if there are nulls") };
        Some(match fast {
            Some(column) if entries.valid.is_none() => column,
            Some(column) => column.and_valid(of_entries(Column::of(codes, Target::Places, segment, room)?)),
            None => {
                let codes_of = || Column::of(codes, Target::Places, segment, room);
                let codes = codes_of()?;
                let mut valid = codes.valid.clone();
                if entries.valid.is_some() {
                    valid = valid.and(of_entries(codes_of()?));
                }
                Column { len, bits: entries.bits, numbers: Numbers::Codes { codes: Box::new(codes), values: entries }, others: vec![], times: 1, limits: None, valid }
            }
        })
    }

    fn and_valid(self, valid: Bits) -> Self {
        Column { valid: self.valid.and(valid), ..self }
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
    pub fn new(values: &Column, target: Target, segment: &[u8], room: &Room) -> Self {
        let bits = target.bits();
        let valid = (!values.valid.is_all()).then(|| Arc::new(values.all_valid(segment, room)));
        let values: Vec<i64> = values.all(segment, room);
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
        let mut entries = Entries { values, valid, table: Arc::new(Table::Int32(vec![])), small, bits };
        entries.table = Arc::new(entries.table_with(entries.values.len().next_power_of_two()));
        entries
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

/// A chain that isn't finished yet.
struct Building {
    source: Source,
    place: Range<usize>,
    offset: usize,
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
            Some(Building { source, place: place(bytes, segment), offset, steps: vec![], arguments: vec![], pending: 0, range, same: None, is_float, others: vec![], valid })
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
            Encoding::Scaled { by: [up, down], numbers, patches } => {
                let mut building = Building::of(numbers, segment, room)?;
                building.add_pending();
                let is_short = number? == Number::F32;
                let bits = |float: f64| if is_short { (float as f32).to_bits() as u64 } else { float.to_bits() };
                building.push(Step::Scale, &[bits(*up), bits(*down)], [0, 0]);
                building.is_float = true;
                building.change(|value| if is_short { (value as f32 * *up as f32 * *down as f32).to_bits() as i128 } else { (value as f64 * up * down).to_bits() as i128 });
                building.with_others(patches, segment, room)?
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

    fn numbers(&self, steps: Vec<Step>, arguments: Vec<u64>, dictionary: Option<Dictionary>) -> Numbers {
        let kernel = Kernel::new(Chain { source: self.source, steps: steps.clone() }, arguments.clone(), dictionary.clone());
        let place = self.place.clone();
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
            return Some(Column { len, bits, numbers: Numbers::Same(target.of(value)), others, times: 1, limits: None, valid });
        }
        let [low, high] = self.range;
        self.pending += added;
        if word < bits {
            self.push(Step::Widen { to: bits, signed: low < 0 }, &[], [low, high]);
        }
        self.add_pending();
        let ([low, high], [least, most]) = (self.range, target.limits());
        // What's too large after multiplying becomes the largest number, and then it's outside.
        let [least, most] = if times == 1 { [least, most] } else { [least.max(i64::MIN + 1), most.min(i64::MAX - 1)] };
        let is_inside = low * times as i128 >= least as i128 && high * times as i128 <= most as i128;
        let limits = (!self.is_float && !is_inside).then_some([least, most]);
        let numbers = self.numbers(self.steps.clone(), self.arguments.clone(), None);
        Some(Column { len, bits, numbers, others, times, limits, valid })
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
    /// Writes the numbers of some rows from this place on. Those before it stay as they are, and there can be anything after them. At most [`BATCH`] can be there after that.
    pub fn write<T: Stored>(&self, segment: &[u8], rows: Range<usize>, space: &mut Space<T>, at: usize) {
        assert!(rows.end <= self.len && at + rows.len() <= BATCH && 8 * size_of::<T>() == self.bits, "a piece only has its own rows");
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
            Numbers::Runs { ends, offset, values } => {
                let run = ends.partition_point(|end| *end as usize <= rows.start + offset);
                repeat_runs(&ends[run..], &values[run..], rows.start + offset..rows.end + offset, &mut space.numbers_mut()[at..]);
            }
            Numbers::Booleans(bits) => {
                let mut words = [0; BATCH / 64 + 1];
                bits.write(segment, rows.clone(), &mut words, 0);
                space.numbers_mut()[at..at + rows.len()].iter_mut().enumerate().for_each(|(i, number)| *number = T::from_i64((words[i / 64] >> (i % 64) & 1) as i64));
            }
            Numbers::Codes { codes, values } => {
                let codes: Vec<i64> = codes.some(segment, rows.clone());
                let mut words = [0; BATCH / 64 + 1];
                // There can be any code in place of nulls.
                self.valid.write(segment, rows.clone(), &mut words, 0);
                let value = |(i, code): (usize, i64)| match values.values.get(code as usize) {
                    Some(value) => *value,
                    None => {
                        require(words[i / 64] >> (i % 64) & 1 == 0, "a code in it isn't in its dictionary");
                        0
                    }
                };
                space.numbers_mut()[at..].iter_mut().zip(codes.into_iter().enumerate()).for_each(|(number, code)| *number = T::from_i64(value(code)));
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
        for Others { places, values } in &self.others {
            let start = places.partition_point(|place| *place < rows.start as i64);
            for (place, value) in places[start..].iter().zip(&values[start..]).take_while(|(place, _)| **place < rows.end as i64) {
                out[*place as usize - rows.start] = T::from_i64(*value);
            }
        }
        self.check(out, |i| {
            let mut word = [0; 2];
            self.valid.write(segment, rows.start + i..rows.start + i + 1, &mut word, 0);
            word[0] & 1 == 1
        });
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
        self.check(out, |i| {
            let mut word = [0; 2];
            self.valid.write(segment, start + rows[i] as usize..start + rows[i] as usize + 1, &mut word, 0);
            word[0] & 1 == 1
        });
        true
    }

    fn multiply<T: Stored>(&self, out: &mut [T]) {
        if self.times != 1 {
            out.iter_mut().for_each(|number| *number = T::from_i64(number.to_i64().saturating_mul(self.times)));
        }
    }

    /// Whether all numbers that aren't null are inside of what their type allows.
    fn check<T: Stored>(&self, out: &mut [T], is_valid: impl Fn(usize) -> bool) {
        let Some([least, most]) = self.limits else { return };
        let is_outside = |number: &T| !(least..=most).contains(&number.to_i64());
        if out.iter().fold(false, |any, number| any | is_outside(number)) {
            for (i, number) in out.iter_mut().enumerate().filter(|(_, number)| is_outside(number)) {
                require(!is_valid(i), "a value in it is outside of what its type allows");
                *number = T::default();
            }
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
