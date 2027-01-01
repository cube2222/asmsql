//! Numbers in random encodings, each of which could be from a writer. The kernels and the simple decoder have to return them again.

use crate::{
    array::{Array, Ascending, Encoding},
    batch::in_batch,
    bits::Bits,
    numbers::{Column, Space, Target},
    packed::{BLOCK, Packed, Patches, first_of_row},
    types::{DType, Extension, Kind, Meaning, Number, Unit},
    values::{Content, Room, Values},
};
use extension::{BATCH, Bounds, ColumnType, Memory, Type, Zone, reading};
use std::{ops::Range, sync::Arc};

pub struct Unlimited;

impl Memory for Unlimited {
    fn take(&self, _: usize) -> extension::Result<()> {
        Ok(())
    }

    fn give_back(&self, _: usize) {}
}

/// Makes arrays whose bytes are in a segment. For that, everything is made twice, with the same random numbers: the first time, the segment is empty, and `bytes` becomes what has to be in there.
pub struct Writer<'a> {
    random: u64,
    segment: &'a [u8],
    pub bytes: Vec<u8>,
    /// Which encodings there are, for a test that all of them were tried.
    pub names: Vec<&'static str>,
}

impl<'a> Writer<'a> {
    pub fn new(random: u64, segment: &'a [u8]) -> Self {
        Writer { random, segment, bytes: vec![], names: vec![] }
    }

    pub fn below(&mut self, n: usize) -> usize {
        random::next(&mut self.random) as usize % n
    }

    pub fn one_in(&mut self, n: usize) -> bool {
        self.below(n) == 0
    }

    pub fn buffer(&mut self, bytes: &[u8]) -> &'a [u8] {
        // Something else can be before it, and nothing is aligned.
        let gap = self.below(5);
        self.bytes.resize(self.bytes.len() + gap, 0xaa);
        let start = self.bytes.len();
        self.bytes.extend(bytes);
        self.segment.get(start..start + bytes.len()).unwrap_or(&[])
    }

    fn array(&self, len: usize, ty: &DType, encoding: Encoding<'a>) -> Array<'a> {
        Array::new(len, ty.clone(), encoding)
    }

    fn plain(&mut self, number: Number, values: &[i128]) -> Array<'a> {
        let bytes: Vec<u8> = values.iter().flat_map(|value| value.to_le_bytes().into_iter().take(number.bytes())).collect();
        let encoding = Encoding::Plain { number, bytes: self.buffer(&bytes), valid: None };
        self.array(values.len(), &number.ty(), encoding)
    }

    /// Whole numbers, in up to `depth` encodings.
    pub fn numbers(&mut self, number: Number, values: &[i128], depth: usize) -> Array<'a> {
        let (len, ty) = (values.len(), number.ty());
        if depth == 0 || len == 0 {
            return self.plain(number, values);
        }
        let (least, most) = (*values.iter().min().unwrap(), *values.iter().max().unwrap());
        loop {
            // Only the last few levels can be anything, because some have several children.
            return match if depth > 4 { 4 } else { self.below(13) } {
                0..=3 => {
                    self.names.push("packed");
                    self.packed(number, values, depth)
                }
                4 | 5 => {
                    self.names.push("added");
                    // Usually, that's the smallest one. But any one is fine, also if numbers are cut off then.
                    let added = if self.one_in(5) { number.wrapped(self.any_number(number)) } else { least };
                    let rest: Vec<i128> = values.iter().map(|value| number.wrapped(value - added)).collect();
                    // Something that's packed has no negative numbers, unless it has all bits.
                    let to = Box::new(self.numbers(number, &rest, depth - 1));
                    self.array(len, &ty, Encoding::Added { number: added, to })
                }
                6 if number.is_signed() => {
                    self.names.push("zigzag");
                    let unsigned = [Number::U8, Number::U16, Number::U32, Number::U64][number.bytes().ilog2() as usize];
                    let of: Vec<i128> = values.iter().map(|value| if *value < 0 { -2 * value - 1 } else { 2 * value }).collect();
                    let of = Box::new(self.numbers(unsigned, &of, depth - 1));
                    self.array(len, &ty, Encoding::ZigZag(of))
                }
                7 => {
                    let mut different = values.to_vec();
                    different.sort_unstable();
                    different.dedup();
                    if different.len() > 5000 {
                        continue;
                    }
                    self.names.push("dictionary");
                    // Entries can be in any order, and some that nobody needs.
                    for i in (1..different.len()).rev() {
                        let other = self.below(i + 1);
                        different.swap(i, other);
                    }
                    let codes: Vec<i128> = values.iter().map(|value| different.iter().position(|other| other == value).unwrap() as i128).collect();
                    let code = [Number::U8, Number::U16, Number::U32, Number::U64][self.below(4)];
                    let code = if different.len() > 256 && code == Number::U8 { Number::U16 } else { code };
                    let codes = Box::new(self.numbers(code, &codes, depth - 1));
                    let entries = Box::new(self.numbers(number, &different, depth - 1));
                    self.array(len, &ty, Encoding::Dictionary { codes, values: entries })
                }
                8 => {
                    self.names.push("runs");
                    let offset = if self.one_in(3) { self.below(3000) } else { 0 };
                    let ends: Vec<usize> = (1..len).filter(|i| values[*i] != values[i - 1]).chain([len]).collect();
                    let each: Vec<i128> = ends.iter().map(|end| values[end - 1]).collect();
                    // Runs before the first row and after the last one.
                    let mut ends: Vec<i128> = ends.iter().map(|end| (end + offset) as i128).collect();
                    let mut each = each;
                    if offset > 0 && self.one_in(2) {
                        ends.insert(0, offset as i128);
                        each.insert(0, 0);
                    }
                    if self.one_in(4) {
                        *ends.last_mut().unwrap() += 100;
                    }
                    let ends = self.places(&ends, depth - 1, len + offset);
                    let values = Box::new(self.numbers(number, &each, depth - 1));
                    self.array(len, &ty, Encoding::Runs { ends, offset, values })
                }
                9 => {
                    self.names.push("sparse");
                    let fill = values[self.below(len)];
                    let patches = self.others(number, values, |value| value != fill, depth - 1);
                    self.array(len, &ty, Encoding::Sparse { fill: Values::numbers(vec![fill]), patches })
                }
                10 if least == most => {
                    self.names.push("constant");
                    self.array(len, &ty, Encoding::Constant(Values::numbers(vec![least])))
                }
                11 => {
                    self.names.push("chunked");
                    let mut starts = vec![0];
                    while *starts.last().unwrap() < len {
                        let end = starts.last().unwrap() + self.below(1500);
                        starts.push(end.min(len));
                    }
                    let chunks = starts.windows(2).map(|ends| self.numbers(number, &values[ends[0]..ends[1]], depth - 1)).collect();
                    self.array(len, &ty, Encoding::Chunked { starts, chunks })
                }
                12 => {
                    self.names.push("block codes");
                    let offset = if self.one_in(3) { self.below(BLOCK) } else { 0 };
                    let mut all = vec![values[0]; offset];
                    all.extend(values);
                    // Something else can come before the values of the first block.
                    let first = self.below(9);
                    let (mut starts, mut each, mut codes) = (vec![], vec![], vec![]);
                    for block in all.chunks(BLOCK) {
                        starts.push(first + each.len());
                        let mut different = block.to_vec();
                        different.dedup();
                        codes.extend(block.iter().map(|value| different.iter().position(|other| other == value).unwrap() as i128));
                        each.extend(different);
                    }
                    let indices = Box::new(self.numbers(Number::U16, &codes, depth - 1));
                    let values = Box::new(self.numbers(number, &each, depth - 1));
                    self.array(len, &ty, Encoding::BlockRuns { starts, offset, indices, values })
                }
                _ => continue,
            };
        }
    }

    /// Floats, and their bits.
    pub fn floats(&mut self, number: Number, len: usize, depth: usize) -> (Array<'a>, Vec<i128>) {
        let is_short = number == Number::F32;
        let (whole, unsigned, bits) = if is_short { (Number::I32, Number::U32, 32) } else { (Number::I64, Number::U64, 64) };
        let any = |writer: &mut Self| (random::next(&mut writer.random) & (u64::MAX >> (64 - bits))) as i128;
        match self.below(4) {
            0 => {
                self.names.push("scaled");
                let (up, down) = (10f64.powi(self.below(6) as i32), [1.0, 1e-1, 1e-2, 1e-5][self.below(4)]);
                let sequence = self.one_in(6).then(|| [self.below(1000) as i128 - 500, self.below(5) as i128]);
                let numbers = match sequence {
                    Some([first, step]) => (0..len as i128).map(|i| first + step * i).collect(),
                    None => values(self, len, Bounds::new(-(1 << 30), 1 << 30)),
                };
                let bits = |value: i128| if is_short { (value as f32 * up as f32 * down as f32).to_bits() as i128 } else { (value as f64 * up * down).to_bits() as i128 };
                let mut all: Vec<i128> = numbers.iter().map(|value| bits(*value)).collect();
                let is_other: Vec<bool> = (0..len).map(|_| self.one_in(30)).collect();
                let numbers = Box::new(match sequence {
                    Some([first, step]) => {
                        self.names.push("sequence");
                        self.array(len, &whole.ty(), Encoding::Sequence { first, step })
                    }
                    None => self.numbers(whole, &numbers, depth),
                });
                (0..len).filter(|i| is_other[*i]).for_each(|i| all[i] = any(self));
                let patches = Some(self.others_at(number, &all, &is_other, depth));
                (self.array(len, &number.ty(), Encoding::Scaled { by: [up, down], numbers, patches }), all)
            }
            1 => {
                self.names.push("halves");
                let rest_bits = bits - 1 - self.below(16);
                let high = |writer: &mut Self| any(writer) >> rest_bits;
                let first: Vec<i128> = (0..1 + self.below(8)).map(|_| high(self)).collect();
                let codes: Vec<i128> = (0..len).map(|_| self.below(first.len()) as i128).collect();
                let rest: Vec<i128> = (0..len).map(|_| any(self) & ((1 << rest_bits) - 1)).collect();
                let is_other: Vec<bool> = (0..len).map(|_| self.one_in(30)).collect();
                let highs: Vec<i128> = (0..len).map(|i| if is_other[i] { high(self) } else { first[codes[i] as usize] }).collect();
                let all = (0..len).map(|i| highs[i] << rest_bits | rest[i]).collect();
                let patches = Some(self.others_at(Number::U16, &highs, &is_other, depth));
                let codes = Box::new(self.numbers(Number::U16, &codes, depth));
                let rest = Box::new(self.numbers(unsigned, &rest, depth));
                (self.array(len, &number.ty(), Encoding::Halves { first, codes, rest, rest_bits, patches }), all)
            }
            2 => {
                self.names.push("entries that are floats");
                let entries: Vec<i128> = (0..1 + self.below(300)).map(|_| any(self)).collect();
                let codes: Vec<i128> = (0..len).map(|_| self.below(entries.len()) as i128).collect();
                let all = codes.iter().map(|code| entries[*code as usize]).collect();
                let codes = Box::new(self.numbers(Number::U16, &codes, depth));
                let values = Box::new(self.plain(number, &entries));
                (self.array(len, &number.ty(), Encoding::Dictionary { codes, values }), all)
            }
            _ => {
                let all: Vec<i128> = (0..len).map(|_| any(self)).collect();
                (self.plain(number, &all), all)
            }
        }
    }

    /// Moments in three parts, and what they are in this unit.
    fn moments(&mut self, unit: Unit, len: usize, depth: usize) -> (Array<'a>, Vec<i128>) {
        self.names.push("moments");
        let in_a_second = unit.in_a_second();
        let whole = |writer: &mut Self| [Number::I32, Number::I64][writer.below(2)];
        let part = |writer: &mut Self, limits: Bounds| {
            let (numbers, number) = (values(writer, len, limits), whole(writer));
            (writer.numbers(number, &numbers, depth), numbers)
        };
        // The official writer cuts towards 0. So before 1970, all of them are negative.
        let most = [40_000, 86_399, in_a_second as i64 - 1];
        let [days, seconds, rest] = if self.one_in(3) { most.map(|most| Bounds::new(-most, 0)) } else { most.map(|most| Bounds::new(0, most)) };
        let (days, all_days) = part(self, days);
        let (seconds, all_seconds) = part(self, seconds);
        let (rest, all_rest) = part(self, rest);
        let all = (0..len).map(|i| (all_days[i] * 86_400 + all_seconds[i]) * in_a_second + all_rest[i]).collect();
        let ty = moment(Meaning::Timestamp { unit, has_zone: false }, Number::I64);
        (self.array(len, &ty, Encoding::Moments { in_a_second, parts: Box::new([days, seconds, rest]) }), all)
    }

    /// Values that belong to these places.
    fn others_at(&mut self, number: Number, values: &[i128], is_other: &[bool], depth: usize) -> Patches<'a> {
        let places: Vec<i128> = (0..values.len()).filter(|i| is_other[*i]).map(|i| i as i128).collect();
        let others: Vec<i128> = places.iter().map(|place| values[*place as usize]).collect();
        Patches { positions: self.places(&places, depth, 0), offset: 0, values: Box::new(self.plain(number, &others)) }
    }

    pub fn places(&mut self, places: &[i128], depth: usize, least_end: usize) -> Ascending<'a> {
        let most = places.last().copied().unwrap_or(0);
        let number = [Number::U16, Number::U32, Number::U64][self.below(3)];
        let number = if most > u16::MAX as i128 && number == Number::U16 { Number::U32 } else { number };
        let array = Box::new(self.numbers(number, places, depth));
        Ascending::new(array, least_end, Room::new(&Unlimited))
    }

    /// The values that are different, with their places.
    fn others(&mut self, number: Number, values: &[i128], is_other: impl Fn(i128) -> bool, depth: usize) -> Patches<'a> {
        let offset = if self.one_in(3) { self.below(5000) } else { 0 };
        let places: Vec<usize> = (0..values.len()).filter(|i| is_other(values[*i])).collect();
        let others: Vec<i128> = places.iter().map(|i| values[*i]).collect();
        let places: Vec<i128> = places.iter().map(|place| (place + offset) as i128).collect();
        Patches { positions: self.places(&places, depth, 0), offset, values: Box::new(self.numbers(number, &others, depth)) }
    }

    fn packed(&mut self, number: Number, values: &[i128], depth: usize) -> Array<'a> {
        let word = number.bits();
        let bits = |value: i128| number.unsigned_bits(value);
        // As many bits as the largest one needs, or fewer or more.
        let needed = values.iter().map(|value| 64 - bits(*value).leading_zeros() as usize).max().unwrap_or(0);
        let width = match self.below(4) {
            0 => self.below(word + 1),
            1 => needed.saturating_sub(self.below(3)),
            _ => needed,
        };
        let fits = |value: i128| width == 64 || bits(value) >> width == 0;
        let patches = (values.iter().any(|value| !fits(*value)) || self.one_in(8)).then(|| self.others(number, values, |value| !fits(value), depth - 1));
        let offset = if self.one_in(3) { self.below(BLOCK) } else { 0 };
        let mut all = vec![0; offset];
        all.extend(values.iter().map(|value| bits(*value)));
        let bytes = pack(&all, word, width);
        let packed = Packed { bytes: self.buffer(&bytes), width, word, offset };
        self.array(values.len(), &number.ty(), Encoding::Packed { packed, patches, valid: None })
    }

    /// Any number of a type, often a small one.
    fn any_number(&mut self, number: Number) -> i128 {
        let bits = self.below(number.bits() + 1);
        let value = random::next(&mut self.random) as i128 & ((1 << bits) - 1);
        number.wrapped(if self.one_in(2) { -value } else { value })
    }

    /// Which rows aren't null.
    pub fn valid(&mut self, len: usize) -> (Option<Box<Array<'a>>>, Vec<bool>) {
        let ty = DType::new(Kind::Boolean);
        match self.below(6) {
            0 => {
                let step = 1 + self.below(9);
                let valid: Vec<bool> = (0..len).map(|_| !self.one_in(step)).collect();
                let offset = self.below(8);
                let mut bytes = vec![0; (len + offset).div_ceil(8)];
                valid.iter().enumerate().for_each(|(i, valid)| bytes[(i + offset) / 8] |= (*valid as u8) << ((i + offset) % 8));
                let encoding = Encoding::Bits { bytes: self.buffer(&bytes), offset, valid: None };
                (Some(Box::new(self.array(len, &ty, encoding))), valid)
            }
            1 => {
                let places: Vec<i128> = (0..len as i128).filter(|_| self.one_in(20)).collect();
                let valid: Vec<bool> = (0..len).map(|i| places.binary_search(&(i as i128)).is_ok()).collect();
                let (positions, count) = (self.places(&places, 1, 0), places.len());
                let values = Box::new(self.array(count, &ty, Encoding::Constant(Values::numbers(vec![1]))));
                let encoding = Encoding::Sparse { fill: Values::numbers(vec![0]), patches: Patches { positions, offset: 0, values } };
                (Some(Box::new(self.array(len, &ty, encoding))), valid)
            }
            _ => (None, vec![true; len]),
        }
    }
}

/// The other way around than [`Packed::value`].
fn pack(values: &[u64], word: usize, width: usize) -> Vec<u8> {
    let blocks = values.len().div_ceil(BLOCK);
    let (size, lanes) = (BLOCK / 8 * width, BLOCK / word);
    let mut bytes = vec![0; blocks * size];
    for (block, values) in values.chunks(BLOCK).enumerate() {
        for row in 0..word {
            for lane in 0..lanes {
                let value = values.get(first_of_row(row) + lane).copied().unwrap_or(0);
                for bit in 0..width {
                    // The bits of a lane are in the same place of words that are a row apart.
                    let place = row * width + bit;
                    let at = (place / word * lanes + lane) * word + place % word;
                    bytes[block * size + at / 8] |= ((value >> bit & 1) as u8) << (at % 8);
                }
            }
        }
    }
    bytes
}

impl Number {
    fn unsigned_bits(self, value: i128) -> u64 {
        (value as u64) & (u64::MAX >> (64 - self.bits()))
    }
}

fn moment(meaning: Meaning, storage: Number) -> DType {
    DType::new(Kind::Extension(Arc::new(Extension { name: String::new(), meaning, storage: storage.ty() })))
}

/// What a column could be in a file, and what it is for us.
fn types() -> Vec<(DType, Number, Type)> {
    let number = |number: Number, ty: Type| (number.ty(), number, ty);
    let with_unit = moment;
    let ty = |ty: &DType| ty.ty(Zone::utc()).unwrap();
    let mut all: Vec<_> = [Number::I8, Number::I16, Number::I32, Number::I64, Number::U8, Number::U16, Number::U32, Number::U64].map(|of| number(of, ty(&of.ty()))).into();
    let date = with_unit(Meaning::Date(Unit::Days), Number::I32);
    let milliseconds = with_unit(Meaning::Timestamp { unit: Unit::Milliseconds, has_zone: false }, Number::I64);
    let time = with_unit(Meaning::Time(Unit::Microseconds), Number::I64);
    all.extend([(date.clone(), Number::I32, ty(&date)), (milliseconds.clone(), Number::I64, ty(&milliseconds)), (time.clone(), Number::I64, ty(&time))]);
    let decimal = DType::new(Kind::Decimal { digits: 7, scale: 2 });
    all.push((decimal.clone(), Number::I32, ty(&decimal)));
    all
}

/// Numbers as they could be in a column: from a small range, only a few different ones, in runs, or with some that are far away.
pub fn values(writer: &mut Writer, len: usize, limits: Bounds) -> Vec<i128> {
    let clamp = |value: i128| value.clamp(limits.min as i128, limits.max as i128);
    let bits = writer.below(65);
    let start = random::next(&mut writer.random) as i64 as i128 >> writer.below(64);
    let few = if writer.one_in(2) { 1 + writer.below(100) } else { usize::MAX };
    let run = if writer.one_in(3) { 1 + writer.below(40) } else { 1 };
    let far = if writer.one_in(3) { 1 + writer.below(100) } else { usize::MAX };
    let mut last = 0;
    (0..len).map(|i| {
        if i == 0 || writer.one_in(run) {
            let value = random::next(&mut writer.random) % few as u64;
            last = start + (value & (u64::MAX.checked_shr(64 - bits as u32).unwrap_or(0))) as i128;
        }
        clamp(if writer.below(far) == 1 { random::next(&mut writer.random) as i64 as i128 } else { last })
    }).collect()
}

fn check(seed: u64) -> Vec<&'static str> {
    let make = |segment| {
        let mut writer = Writer::new(seed, segment);
        let all = types();
        let (ty, number, as_type) = all[writer.below(all.len())].clone();
        let len = [writer.below(100), 1 + writer.below(9000)][writer.below(2)];
        // In the unit of the file.
        let limits = if let Kind::Extension(_) = ty.kind { Bounds::new(0, 80_000_000_000 * (number == Number::I64) as i64 + 100_000) } else { as_type.limits() };
        let limits = if number == Number::U64 { Bounds::new(0, i64::MAX) } else { limits };
        // As in the facts of a file.
        let as_type = as_type.without_small();
        let mut numbers = values(&mut writer, len, limits);
        // Sometimes far more than any writer would need, and then a chain has too many steps for a kernel.
        let depth = if writer.one_in(20) { 12 } else { writer.below(5) };
        let (mut ty, mut number, mut as_type) = (ty, number, as_type);
        let mut array;
        match writer.below(6) {
            0 => {
                number = [Number::F32, Number::F64][writer.below(2)];
                (ty, as_type) = (number.ty(), number.ty().ty(Zone::utc()).unwrap());
                (array, numbers) = writer.floats(number, len, depth.min(4));
            }
            1 => {
                let unit = [Unit::Nanoseconds, Unit::Microseconds, Unit::Milliseconds, Unit::Seconds][writer.below(4)];
                ty = moment(Meaning::Timestamp { unit, has_zone: false }, Number::I64);
                as_type = ty.ty(Zone::utc()).unwrap();
                (array, numbers) = writer.moments(unit, len, depth.min(4));
                // It has its meaning already.
                number = Number::I64;
            }
            _ => array = writer.numbers(number, &numbers, depth),
        }
        let is_done = array.ty == ty;
        let (valid, is_valid) = writer.valid(len);
        if !is_done && ty != number.ty() {
            array = Array::new(len, ty.clone(), Encoding::Same(Box::new(array)));
        }
        if valid.is_some() {
            array = Array::new(len, ty.clone(), Encoding::Masked { values: Box::new(array), valid });
        }
        (writer, array, ty, as_type, numbers, is_valid)
    };
    let mut segment = make(&[]).0.bytes;
    segment.resize(segment.len() + 1, 0);
    let (mut writer, array, ty, as_type, numbers, is_valid) = make(&segment);
    let (len, target, room) = (array.len, Target::Batch(&ty, as_type), Room::new(&Unlimited));
    let expected: Vec<Option<i64>> = numbers.iter().zip(&is_valid).map(|(value, valid)| valid.then(|| in_batch(*value, &ty, as_type))).collect();

    // The simple decoder, for any rows.
    let some: Vec<usize> = (0..len.min(300)).map(|_| writer.below(len)).collect();
    let simple = array.decode(&some, &room);
    let Content::Numbers(simple_numbers) = &simple.content else { unreachable!("these are numbers") };
    for (i, row) in some.iter().enumerate() {
        assert_eq!(simple.is_valid(i).then(|| in_batch(simple_numbers[i], &ty, as_type)), expected[*row], "seed {seed}, the simple decoder, row {row}");
    }

    let Some(column) = Column::of(&array, target, &segment, &room) else {
        writer.names.push("no fast way");
        return writer.names;
    };
    // A batch that starts anywhere, and has some of these rows in the middle of it.
    for _ in 0..3 {
        let start = [0, BATCH * writer.below(len / BATCH + 1), writer.below(len + 1)][writer.below(3)];
        let count = [BATCH, writer.below(BATCH)][writer.below(2)].min(len - start);
        let at = if count < BATCH { writer.below(BATCH - count) } else { 0 };
        let found = if as_type.stored() == ColumnType::Int32 { read::<i32>(&column, &segment, start..start + count, at) } else { read::<i64>(&column, &segment, start..start + count, at) };
        for (i, (found, expected)) in found.into_iter().zip(&expected[start..]).enumerate() {
            assert_eq!(found, *expected, "seed {seed}, row {} of {len} in a batch from {start}, {:?}", start + i, writer.names);
        }
    }
    // The codes of its dictionary, and other numbers in place of its entries.
    if let Some(dictionary) = column.entries().and_then(|entries| entries.dictionary()) {
        writer.names.push("codes");
        let numbers: Vec<u32> = (0..dictionary.codes as u32).map(|code| 3 * code + 1).collect();
        for _ in 0..3 {
            let start = writer.below(len + 1);
            let count = [BATCH, writer.below(BATCH)][writer.below(2)].min(len - start);
            let at = if count < BATCH { writer.below(BATCH - count) } else { 0 };
            let (mut codes, mut others) = (Space::<i32>::default(), Space::<i32>::default());
            column.write_codes(&segment, start..start + count, &mut codes, at);
            column.write_as(&segment, start..start + count, &numbers, &mut others, at);
            for (i, row) in (at..).zip(start..start + count) {
                let (code, other) = (codes.numbers()[i], others.numbers()[i]);
                assert!((code as usize) < dictionary.count, "seed {seed}, row {row} has code {code} of {}, {:?}", dictionary.count, writer.names);
                assert_eq!(other, if is_valid[row] { 3 * code + 1 } else { 0 }, "seed {seed}, another number in row {row}, {:?}", writer.names);
                // The entries have the address that the engine gets.
                let entry = column.entries().expect("it has a dictionary").get(code as usize);
                assert!(!is_valid[row] || Some(entry) == expected[row], "seed {seed}, row {row} is {entry} by its code, {:?}", writer.names);
            }
        }
    }
    // A few rows on their own, if there's a way.
    for _ in 0..3 {
        let start = writer.below(len + 1);
        let some: Vec<u32> = (0..BATCH.min(len - start) as u32).filter(|_| writer.one_in(40)).collect();
        let found = if as_type.stored() == ColumnType::Int32 { read_some::<i32>(&column, &segment, start, &some) } else { read_some::<i64>(&column, &segment, start, &some) };
        if let Some(found) = found {
            writer.names.push("a few");
            for (row, found) in some.iter().map(|row| start + *row as usize).zip(found).filter(|(row, _)| is_valid[*row]) {
                assert_eq!(Some(found), expected[row], "seed {seed}, row {row} on its own, {:?}", writer.names);
            }
        }
    }
    writer.names
}

fn read_some<T: crate::kernels::Stored>(column: &Column, segment: &[u8], start: usize, rows: &[u32]) -> Option<Vec<i64>> {
    let mut space = Space::<T>::default();
    column.write_some(segment, start, rows, &mut space).then(|| space.numbers()[..rows.len()].iter().map(|number| number.to_i64()).collect())
}

fn read<T: crate::kernels::Stored>(column: &Column, segment: &[u8], rows: Range<usize>, at: usize) -> Vec<Option<i64>> {
    let (mut space, mut words) = (Space::<T>::default(), vec![0xaaaa_aaaa_aaaa_aaaa_u64; BATCH / 64 + 1]);
    space.numbers_mut().fill(T::from_i64(77));
    column.write(segment, rows.clone(), &mut space, at);
    assert!(space.numbers()[..at].iter().all(|number| number.to_i64() == 77), "what's before it stays");
    column.valid.write(segment, rows.clone(), &mut words, at);
    assert!((0..at).all(|i| words[i / 64] >> (i % 64) & 1 == i as u64 % 2), "the bits before it stay");
    (at..at + rows.len()).map(|i| (words[i / 64] >> (i % 64) & 1 == 1).then(|| space.numbers()[i].to_i64())).collect()
}

#[test]
fn random_chains() {
    // An error about a file doesn't print anything on its own.
    let check = |seed| reading(|| format!("seed {seed}"), || Ok(check(seed))).unwrap_or_else(|error| panic!("{error}"));
    let mut names: Vec<&str> = random::seeds("CHAIN_SEED", "CHAINS", 3000).flat_map(check).collect();
    let count = |name: &str| names.iter().filter(|other| **other == name).count();
    println!("{} have no fast way", count("no fast way"));
    names.sort_unstable();
    names.dedup();
    let expected = ["a few", "added", "block codes", "chunked", "codes", "constant", "dictionary", "entries that are floats", "halves", "moments", "no fast way", "packed", "runs", "scaled", "sequence", "sparse", "zigzag"];
    assert_eq!(names, expected);
}

/// Each number of bits for each size, with and without values that don't fit.
#[test]
fn all_widths() {
    for number in [Number::U8, Number::U16, Number::U32, Number::U64, Number::I8, Number::I16, Number::I32, Number::I64] {
        for width in 0..=number.bits() {
            let make = |segment| {
                let mut writer = Writer::new(width as u64 + 1, segment);
                let numbers: Vec<u64> = (0..2500).map(|_| random::next(&mut writer.random) & (u64::MAX.checked_shr(64 - width as u32).unwrap_or(0))).collect();
                let bytes = pack(&numbers, number.bits(), width);
                let packed = Packed { bytes: writer.buffer(&bytes), width, word: number.bits(), offset: 0 };
                (writer.bytes, Array::new(2500, number.ty(), Encoding::Packed { packed, patches: None, valid: None }), numbers)
            };
            let segment = make(&[]).0;
            let (_, array, numbers) = make(&segment);
            let (ty, room) = (number.ty(), Room::new(&Unlimited));
            let as_type = ty.ty(Zone::utc()).unwrap().without_small();
            let column = Column::of(&array, Target::Batch(&ty, as_type), &segment, &room).unwrap();
            let expected: Vec<Option<i64>> = numbers.iter().map(|value| Some(in_batch(number.wrapped(*value as i128), &ty, as_type))).collect();
            for start in [0, BATCH] {
                let rows = start..(start + BATCH).min(2500);
                let found = if as_type.stored() == ColumnType::Int32 { read::<i32>(&column, &segment, rows.clone(), 0) } else { read::<i64>(&column, &segment, rows.clone(), 0) };
                assert_eq!(found, expected[rows], "{number:?} with {width} bits");
            }
        }
    }
}

/// What most rows have can be outside of what the type allows, as long as no row really has it.
#[test]
fn a_number_that_no_row_has() {
    let (ty, as_type) = (DType::new(Kind::Decimal { digits: 3, scale: 0 }), Type::Decimal { digits: 3, scale: 0 });
    let read_with = |others: usize| {
        let make = |segment| {
            let mut writer = Writer::new(1, segment);
            let places: Vec<i128> = (0..others as i128).collect();
            let patches = Patches { positions: writer.places(&places, 0, 0), offset: 0, values: Box::new(writer.plain(Number::I32, &places)) };
            let sparse = Array::new(3, Number::I32.ty(), Encoding::Sparse { fill: Values::numbers(vec![5000]), patches });
            (writer.bytes, Array::new(3, ty.clone(), Encoding::Same(Box::new(sparse))))
        };
        let segment = make(&[]).0;
        let array = make(&segment).1;
        reading(String::new, || Ok(read::<i32>(&Column::of(&array, Target::Batch(&ty, as_type), &segment, &Room::new(&Unlimited)).unwrap(), &segment, 0..3, 0)))
    };
    assert_eq!(read_with(3).unwrap(), [Some(0), Some(1), Some(2)]);
    assert!(read_with(2).is_err());
}

/// Bits from the middle of a byte to the middle of a word.
#[test]
fn bits() {
    let bytes: Vec<u8> = (0..100u8).map(|byte| byte.wrapping_mul(37)).collect();
    let bits = Bits::InFile { place: 0..100, offset: 3 };
    for (start, count, at) in [(0, 64, 0), (1, 700, 5), (100, 1, 63), (790, 7, 60)] {
        let mut words = vec![u64::MAX; 20];
        bits.write(&bytes, start..start + count, &mut words, at);
        assert!((0..at).all(|i| words[i / 64] >> (i % 64) & 1 == 1));
        assert!((0..count).all(|i| words[(at + i) / 64] >> ((at + i) % 64) & 1 == (bytes[(start + i + 3) / 8] >> ((start + i + 3) % 8) & 1) as u64));
    }
}
