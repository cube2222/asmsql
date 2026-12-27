//! Columns with random values, for random files.

use crate::common::{Random, TestColumn, limits};
use runtime::Type;

/// A column whose values and nulls change their character along the way.
pub fn random_column(number: usize, rows: usize, random: &mut Random) -> TestColumn {
    let digits = 1 + random.below(18) as u8;
    let decimal = Type::Decimal { digits, scale: random.below(digits as usize + 1) as u8 };
    let ty = *random.pick(&[Type::Boolean, Type::Int32, Type::Int64, Type::Date, Type::Timestamp, Type::Timestamp, Type::TimestampNs, decimal, decimal, Type::Text, Type::Text, Type::Json]);
    let mut texts = if ty.is_text() { random_texts(rows, random) } else { vec![] };
    if ty == Type::Json {
        texts.iter_mut().for_each(|text| *text = format!("\"{}\"", text.replace('"', "\\\"")));
    }
    let (min, max) = if ty.is_text() { (0, texts.len() as i64 - 1) } else { limits(ty) };
    let most_bits = 1 + random.below(ty.stored().width().min(8) * 8);
    let limits = [min, min + 1, -1, 0, 1, max - 1, max].map(|limit| limit.clamp(min, max));
    let has_limits = random.below(4) == 0;
    // So that timestamps can also be stored in milliseconds.
    let step_size = if ty == Type::Timestamp && random.below(2) == 0 { 1000 } else { 1 };
    let mut values = vec![];
    while values.len() < rows {
        let bits = 1 + random.below(most_bits);
        let number = |random: &mut Random| {
            let number = random.next() as i64 >> (64 - bits);
            match ty {
                _ if ty.is_text() => number.rem_euclid(max + 1),
                _ if has_limits && random.below(3) == 0 => *random.pick(&limits),
                _ => number.clamp(min, max),
            }
        };
        let few = [(); 5].map(|()| number(random));
        let (kind, null_kind, step) = (random.below(4), random.below(8), random.below(1 << bits.min(if ty.is_text() { 2 } else { 20 })) as i64);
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
