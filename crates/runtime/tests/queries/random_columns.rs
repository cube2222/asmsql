//! Columns with random values, for random files.

use crate::common::{Random, TestColumn, limits};
use compiler::lists::{Item, list_of};
use runtime::{Type, Zone};
use std::ops::Range;

/// A column with lists.
#[derive(Clone)]
pub struct ListColumn {
    /// The values of all lists, one after the other. A list without values has one here as well, which is null.
    pub values: TestColumn,
    /// How many lists are around each value.
    pub depth: usize,
    /// For each value which list goes on, or 0 for a new row, as in the repetition levels of files. And how much there is around it: 0 if the outermost list is null,
    /// 1 if it's empty, 2 if the one inside of it is null, and so on. The last two are for a value that's null, and one that isn't.
    pub places: Vec<(u64, u64)>,
    /// Where each row starts, and the end.
    pub starts: Vec<usize>,
}

impl ListColumn {
    pub fn ty(&self) -> Type {
        (0..self.depth).fold(self.values.ty, |ty, _| Type::list(ty))
    }

    /// The values of some rows.
    pub fn entries(&self, rows: &Range<usize>) -> Range<usize> {
        self.starts[rows.start]..self.starts[rows.end]
    }

    /// The list of a row, as our engine stores it.
    pub fn list(&self, row: usize) -> Option<Vec<u8>> {
        self.list_at(0, self.entries(&(row..row + 1)))
    }

    /// `outside` is how many lists are around this one.
    fn list_at(&self, outside: usize, entries: Range<usize>) -> Option<Vec<u8>> {
        let of = (outside + 1..self.depth).fold(self.values.ty, |ty, _| Type::list(ty));
        let (null, empty) = (2 * outside as u64, 2 * outside as u64 + 1);
        match self.places[entries.start].1 {
            place if place == null => return None,
            place if place == empty => return Some(list_of(of, &[])),
            _ => {}
        }
        let starts = |entry: &usize| *entry == entries.start || self.places[*entry].0 <= outside as u64 + 1;
        let starts: Vec<usize> = entries.clone().filter(starts).chain([entries.end]).collect();
        let lists: Vec<Option<Vec<u8>>> = starts.windows(2).map(|ends| {
            if outside + 1 < self.depth {
                return self.list_at(outside + 1, ends[0]..ends[1]);
            }
            let value = self.values.values[ends[0]]?;
            Some(if of.is_text() { self.values.texts[value as usize].as_bytes().to_vec() } else { value.to_le_bytes().to_vec() })
        }).collect();
        let item = |bytes: &'_ Vec<u8>| if of.is_text() { None } else { Some(i64::from_le_bytes(bytes[..].try_into().unwrap())) };
        let items: Vec<Option<Item>> = lists.iter().map(|bytes| bytes.as_ref().map(|bytes| item(bytes).map_or(Item::Bytes(bytes), Item::Number))).collect();
        Some(list_of(of, &items))
    }
}

/// Lists whose lengths change along the way, and that can be in other lists.
pub fn random_lists(number: usize, rows: usize, random: &mut Random) -> ListColumn {
    let depth = *random.pick(&[1, 1, 1, 2, 2, 3]);
    let (mut places, mut starts) = (vec![], vec![]);
    while starts.len() < rows {
        // Files should stay small.
        let has_enough = places.len() > 50_000;
        let most = if has_enough { 2 } else { *random.pick(&[1, 2, 4, 10, 10, 50, 7000]) };
        let (nulls, empty, fixed) = (*random.pick(&[0, 0, 1, 9]), *random.pick(&[0, 0, 1, 9]), random.below(4) == 0);
        for _ in 0..1 + random.below(if most > 1000 { 3 } else { 3000 }) {
            if starts.len() < rows && (has_enough || places.len() <= 50_000) {
                starts.push(places.len());
                add_list(0, 0, depth, &|random| match random.below(10) {
                    number if number < nulls => None,
                    number if number < nulls + empty => Some(0),
                    _ if fixed => Some(most),
                    _ => Some(random.below(most) + 1),
                }, random, &mut places);
            }
        }
    }
    starts.push(places.len());
    let mut values = random_small_column(number, places.len(), random);
    let value = 2 * depth as u64;
    for (place, value_there) in places.iter_mut().zip(&mut values.values) {
        if place.1 == value {
            place.1 += value_there.is_some() as u64;
        } else {
            *value_there = None;
        }
    }
    values.name = format!("list{number}");
    ListColumn { values, depth, places, starts }
}

/// Vectors: lists of floats that nearly always have the same length, which is that of the first one, and no nulls in them.
pub fn random_vectors(rows: usize, random: &mut Random) -> ListColumn {
    // The levels of long lists are runs, and those of short ones are packed.
    let len = *random.pick(&[1, 2, 3, 4, 7, 16, 100, 768, 3000]);
    let (null_lists, others, nulls) = (random.below(3) == 0, random.below(6) == 0, random.below(6) == 0);
    let (mut places, mut starts) = (vec![], vec![]);
    for row in 0..rows.min(1 + 300_000 / len) {
        starts.push(places.len());
        let len = |random: &mut Random| match random.below(50) {
            0..5 if null_lists && row > 0 => None,
            0 if others && row > 0 => Some(random.below(2 * len)),
            _ => Some(len),
        };
        add_list(0, 0, 1, &len, random, &mut places);
    }
    starts.push(places.len());
    let ty = *random.pick(&[Type::Float32, Type::Float64]);
    let few = random.below(3) == 0;
    let mut values = vec![];
    for (_, place) in &mut places {
        let float = if few { random.below(20) as f64 / 4.0 - 2.0 } else { random.next() as i64 as f64 / i64::MAX as f64 };
        let is_there = *place == 2 && !(nulls && random.below(10_000) == 0);
        *place += is_there as u64;
        values.push(is_there.then_some(if ty == Type::Float32 { (float as f32).to_bits() as i32 as i64 } else { float.to_bits() as i64 }));
    }
    let nullable = values.iter().any(|value| value.is_none()) || random.below(2) == 0;
    ListColumn { values: TestColumn::new("v", ty, values, nullable), depth: 1, places, starts }
}

/// `goes_on` is which list the first value belongs to, and `len` chooses how many there are, or `None` for null.
fn add_list(outside: usize, goes_on: u64, depth: usize, len: &dyn Fn(&mut Random) -> Option<usize>, random: &mut Random, places: &mut Vec<(u64, u64)>) {
    let null = 2 * outside as u64;
    match len(random) {
        None => places.push((goes_on, null)),
        Some(0) => places.push((goes_on, null + 1)),
        Some(count) => {
            // Those inside of others would have far too many values.
            let count = if outside > 0 { count.min(20) } else if depth > 1 { count.min(300) } else { count };
            for number in 0..count {
                let goes_on = if number == 0 { goes_on } else { outside as u64 + 1 };
                if outside + 1 == depth { places.push((goes_on, null + 2)) } else { add_list(outside + 1, goes_on, depth, len, random, places) }
            }
        }
    }
}

/// One without decimals that have more than 18 digits, which aren't possible yet in lists and in tables in memory.
pub fn random_small_column(number: usize, rows: usize, random: &mut Random) -> TestColumn {
    std::iter::repeat_with(|| random_column(number, rows, random)).find(|column| !matches!(column.ty, Type::LargeDecimal { .. })).expect("there are many others")
}

/// A column whose values and nulls change their character along the way.
pub fn random_column(number: usize, rows: usize, random: &mut Random) -> TestColumn {
    let digits = 1 + random.below(18) as u8;
    let decimal = Type::Decimal { digits, scale: random.below(digits as usize + 1) as u8 };
    let digits = 19 + random.below(20) as u8;
    let long_decimal = Type::LargeDecimal { digits, scale: random.below(digits as usize + 1) as u8 };
    let ty = *random.pick(&[Type::Boolean, Type::Int32, Type::Int64, Type::Date, Type::Timestamp, Type::Timestamp, Type::TimestampNs, Type::TimestampTz(Zone::utc()), Type::TimestampTzNs(Zone::utc()), Type::Time, Type::TimeNs, decimal, decimal, long_decimal, long_decimal, Type::Text, Type::Text, Type::Json]);
    let is_text = ty.is_string();
    let mut texts = if is_text { random_texts(rows, random) } else { vec![] };
    if ty == Type::Json {
        texts.iter_mut().for_each(|text| *text = format!("\"{}\"", text.replace('"', "\\\"")));
    }
    let (min, max) = if is_text { (0, texts.len() as i64 - 1) } else { limits(ty) };
    let most_bits = 1 + random.below(ty.stored().width().min(8) * 8);
    let limits = [min, min + 1, -1, 0, 1, max - 1, max].map(|limit| limit.clamp(min, max));
    let has_limits = random.below(4) == 0;
    // So that timestamps can also be stored in milliseconds.
    let step_size = if matches!(ty.without_zone(), Type::Timestamp | Type::Time) && random.below(2) == 0 { 1000 } else { 1 };
    let mut values = vec![];
    while values.len() < rows {
        let bits = 1 + random.below(most_bits);
        let number = |random: &mut Random| {
            let number = random.next() as i64 >> (64 - bits);
            match ty {
                _ if is_text => number.rem_euclid(max + 1),
                _ if has_limits && random.below(3) == 0 => *random.pick(&limits),
                _ => number.clamp(min, max),
            }
        };
        let few = [(); 5].map(|()| number(random));
        let (kind, null_kind, step) = (random.below(4), random.below(8), random.below(1 << bits.min(if is_text { 2 } else { 20 })) as i64);
        let mut previous = few[0];
        let most = *random.pick(&[10, 300, 3000, 50_000]);
        for _ in 0..1 + random.below(most) {
            let value = match kind {
                0 => few[0],
                1 => *random.pick(&few),
                2 => {
                    previous = previous.saturating_add(random.below(step as usize + 1) as i64).min(max);
                    previous
                }
                _ => number(random),
            };
            let is_null = match null_kind {
                0 => true,
                1 => random.below(2) == 0,
                2 => random.below(20) == 0,
                // Kernels always decode 8 values, even if a whole batch has fewer.
                3 | 4 => random.below(500) > 0,
                _ => false,
            };
            values.push((!is_null).then_some(value / step_size * step_size));
        }
    }
    values.truncate(rows);
    let nullable = random.below(3) > 0;
    if !nullable {
        values.iter_mut().for_each(|v| *v = v.or(Some(max.min(7))));
    }
    // Queries leave out sums that could overflow where they can't be compared.
    let kind = if most_bits > 40 || has_limits { "random" } else { "small" };
    TestColumn { texts, ..TestColumn::new(format!("{kind}{number}"), ty, values, nullable) }
}

/// Strings for a column to choose from. Many start like the one before.
fn random_texts(rows: usize, random: &mut Random) -> Vec<String> {
    let count = *random.pick(&[1, 10, 300, 5000]);
    // Files should stay small.
    let longest = (*random.pick(&[5, 13, 30, 300, 5000])).min(2_000_000 / (rows + count));
    let shared = random.below(4);
    let mut texts: Vec<String> = vec![];
    for _ in 0..count {
        let len = random.below(longest + 1);
        let same = if random.below(4) < shared { random.below(len + 1) } else { 0 };
        let start: String = texts.last().map_or(String::new(), |text| text.chars().take(same).collect());
        let rest = len - start.chars().count();
        texts.push(start + &(0..rest).map(|_| *random.pick(&['a', 'b', 'c', '0', ' ', '"', ',', 'ß', '😀'])).collect::<String>());
    }
    if random.below(2) == 0 {
        texts.sort();
    }
    texts
}
