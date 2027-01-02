//! The smallest and the largest value of a column, or of a page of it, and how a file says them.

use super::{super::texts::Texts, columns::Values, schema::Physical};
use compiler::{Type, unsigned};
use std::ops::Range;

/// The smallest and the largest value.
#[derive(Clone, Copy)]
pub enum Bounds<'a> {
    Numbers { min: i64, max: i64 },
    Floats { min: f64, max: f64 },
    Large { min: i128, max: i128 },
    Texts { min: &'a [u8], max: &'a [u8] },
}

pub struct Bound {
    pub bytes: Vec<u8>,
    pub is_exact: bool,
}

/// How a file has them.
pub struct Written {
    pub min: Option<Bound>,
    pub max: Option<Bound>,
}

pub fn range<T: Copy + PartialOrd>(mut values: impl Iterator<Item = T>) -> Option<(T, T)> {
    let first = values.next()?;
    Some(values.fold((first, first), |(min, max), value| (if value < min { value } else { min }, if value > max { value } else { max })))
}

impl<'a> Bounds<'a> {
    /// Of some of the values. There are none if nothing is known about the order, such as for `NaN` and intervals.
    pub fn of(values: &'a Values, some: Range<usize>, ty: Type, physical: Physical) -> Option<Bounds<'a>> {
        let of_floats = |floats: &mut dyn Iterator<Item = f64>| {
            let mut has_nan = false;
            let (min, max) = range(floats.inspect(|float| has_nan |= float.is_nan()))?;
            // Both zeros are the same, so there may be another one than the one that was found.
            (!has_nan).then_some(Bounds::Floats { min: if min == 0.0 { -0.0 } else { min }, max: if max == 0.0 { 0.0 } else { max } })
        };
        let of_numbers = |(min, max): (i64, i64)| Bounds::Numbers { min, max };
        match (values, physical) {
            (Values::Small(numbers), Physical::Float) => of_floats(&mut numbers[some].iter().map(|bits| f32::from_bits(*bits as u32) as f64)),
            (Values::Long(numbers), Physical::Double) => of_floats(&mut numbers[some].iter().map(|bits| f64::from_bits(*bits as u64))),
            (Values::Small(numbers), _) => range(numbers[some].iter().copied()).map(|(min, max)| of_numbers((min as i64, max as i64))),
            (Values::Long(numbers), _) => range(numbers[some].iter().copied()).map(of_numbers),
            (Values::Bytes(texts), _) if physical == Physical::Bytes || ty == Type::Uuid => range(some.map(|number| texts.get(number))).map(|(min, max)| Bounds::Texts { min, max }),
            (Values::Bytes(texts), Physical::Fixed(len)) if matches!(ty, Type::Decimal { .. } | Type::LargeDecimal { .. }) => {
                let number = |bytes: &[u8]| bytes.iter().fold(0i128, |number, byte| number << 8 | *byte as i128) << (128 - 8 * len) >> (128 - 8 * len);
                range(some.map(|at| number(texts.get(at)))).map(|(min, max)| Bounds::Large { min, max })
            }
            _ => None,
        }
    }

    /// Of some texts that come from a dictionary, for each of these ranges of codes.
    pub fn of_codes(texts: &'a Texts, codes: &[u32], ranges: impl Iterator<Item = Range<usize>>) -> Vec<Option<Bounds<'a>>> {
        // So that no two rows have to compare their texts.
        let mut in_order: Vec<u32> = (0..texts.len() as u32).collect();
        in_order.sort_unstable_by_key(|code| texts.get(*code as usize));
        let mut places = vec![0u32; texts.len()];
        in_order.iter().enumerate().for_each(|(place, code)| places[*code as usize] = place as u32);
        let text = |place: u32| texts.get(in_order[place as usize] as usize);
        ranges.map(|some| range(codes[some].iter().map(|code| places[*code as usize])).map(|(min, max)| Bounds::Texts { min: text(min), max: text(max) })).collect()
    }

    /// Texts can have so many bytes, and longer ones are cut. If all of them are valid, they still are afterwards.
    pub fn written(self, physical: Physical, longest: usize, are_valid: bool) -> Written {
        let of_number = |number: i64| match physical {
            Physical::Boolean => vec![number as u8],
            Physical::Int32 => (number as i32).to_le_bytes().to_vec(),
            Physical::UInt32 => (number as u32).to_le_bytes().to_vec(),
            Physical::UInt64 => unsigned(number).to_le_bytes().to_vec(),
            _ => number.to_le_bytes().to_vec(),
        };
        let of_float = |float: f64| if physical == Physical::Float { (float as f32).to_le_bytes().to_vec() } else { float.to_le_bytes().to_vec() };
        let of_large = |number: i128| if let Physical::Fixed(len) = physical { number.to_be_bytes()[16 - len..].to_vec() } else { unreachable!("they all have as many bytes") };
        let (min, max) = match self {
            Bounds::Numbers { min, max } => (of_number(min), of_number(max)),
            Bounds::Floats { min, max } => (of_float(min), of_float(max)),
            Bounds::Large { min, max } => (of_large(min), of_large(max)),
            Bounds::Texts { min, max } => return Written { min: Some(below(min, longest, are_valid)), max: above(max, longest, are_valid) },
        };
        let exact = |bytes: Vec<u8>| Some(Bound { bytes, is_exact: true });
        Written { min: exact(min), max: exact(max) }
    }
}

/// The text itself, or the start of it.
fn below(text: &[u8], longest: usize, is_valid: bool) -> Bound {
    if text.len() <= longest {
        return Bound { bytes: text.to_vec(), is_exact: true };
    }
    let is_end = |at: &usize| !is_valid || text[*at] & 0xc0 != 0x80;
    Bound { bytes: (1..=longest).rev().find(is_end).map_or(vec![], |at| text[..at].to_vec()), is_exact: false }
}

/// The text itself, or the start of one that comes later. There isn't always one.
fn above(text: &[u8], longest: usize, is_valid: bool) -> Option<Bound> {
    let Bound { mut bytes, is_exact } = below(text, longest, is_valid);
    if is_exact {
        return Some(Bound { bytes, is_exact });
    }
    while bytes.last().is_some_and(|byte| *byte >= 0x7f) {
        bytes.pop();
    }
    bytes.last_mut().map(|last| *last += 1).map(|()| Bound { bytes, is_exact: false })
}
