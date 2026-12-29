//! Calculations and comparisons with numbers, and the ranges of their results.

use super::{ColumnType, Type};
use crate::{TextRange, large::LARGEST, math};
use backend::floats::{narrowed, or_nan32, or_nan64, remainder, widened};
use std::sync::Arc;

#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash)]
pub enum Arithmetic {
    Add,
    Subtract,
    Multiply,
    /// For whole numbers, this is without the digits after the point.
    Divide,
    /// What's left if the result is a whole number, with the sign of the left side.
    Remainder,
    /// The same two, but the result is rounded down instead, so that nothing negative is left. Only for whole numbers, and only
    /// if the right side is a constant that's larger than 0.
    Floor,
    Modulo,
    /// The left side to the power of the right one. Only for floats.
    Power,
    /// The angle of a point: `atan2(y, x)`. Only for floats.
    Angle,
    /// Of each bit of two whole numbers. Negative ones have a 1 in front of their bits, as often as needed.
    And,
    Or,
    Xor,
    /// Moves the bits of the left side by the right one, which is the same as multiplying with a power of two. Fails if that doesn't fit, and if they would be moved by a
    /// negative number.
    ShiftLeft,
    /// The other way around, which is rounded down. If all bits are gone, or for a negative number, it's 0, or -1 if the left side is negative.
    ShiftRight,
}

/// In place of the result of dividing by 0. It doesn't fit in any type, so that fails.
pub const NO_RESULT: i128 = i128::MAX;

/// The same where the bits of a number don't fit in anything.
pub const TOO_LARGE: i128 = i128::MAX - 1;

/// After that many, nothing is left of a number with 64 bits but its sign.
const MOST_SHIFTED: i128 = 63;

impl Arithmetic {
    /// The exact result.
    pub fn apply(self, left: i64, right: i64) -> i128 {
        self.apply_to_large(left as i128, right as i128)
    }

    /// The same for larger numbers. If the result doesn't fit, it's the last one in that direction.
    pub fn apply_to_large(self, left: i128, right: i128) -> i128 {
        match self {
            Arithmetic::Add => left.saturating_add(right),
            Arithmetic::Subtract => left.saturating_sub(right),
            Arithmetic::Multiply => left.saturating_mul(right),
            Arithmetic::Divide => left.checked_div(right).unwrap_or(NO_RESULT),
            Arithmetic::Remainder => left.checked_rem(right).unwrap_or(NO_RESULT),
            Arithmetic::Floor => left.div_euclid(right),
            Arithmetic::Modulo => left.rem_euclid(right),
            Arithmetic::Power | Arithmetic::Angle => unreachable!("these are for floats"),
            Arithmetic::And => left & right,
            Arithmetic::Or => left | right,
            Arithmetic::Xor => left ^ right,
            Arithmetic::ShiftLeft if left == 0 => 0,
            Arithmetic::ShiftLeft => if (0..=MOST_SHIFTED).contains(&right) { left.saturating_mul(1 << right) } else { TOO_LARGE },
            Arithmetic::ShiftRight => left >> if (0..=MOST_SHIFTED).contains(&right) { right } else { MOST_SHIFTED },
        }
    }

    /// The bits of the result for two floats that are stored like this.
    pub fn apply_to_floats(self, left: i64, right: i64, ty: ColumnType) -> i64 {
        let is_narrow = ty == ColumnType::Int32;
        let bits = [left, right].map(|side| if is_narrow { widened(side as u32) } else { side as u64 });
        let [left_float, right_float] = bits.map(f64::from_bits);
        // Rounding this again to 32 bits gives the same as if it was only rounded once.
        let result = match self {
            Arithmetic::Add => left_float + right_float,
            Arithmetic::Subtract => left_float - right_float,
            Arithmetic::Multiply => left_float * right_float,
            Arithmetic::Divide => left_float / right_float,
            Arithmetic::Remainder => {
                let rest = remainder(bits[0], bits[1]);
                return if is_narrow { narrowed(rest) as i32 as i64 } else { rest as i64 };
            }
            Arithmetic::Power | Arithmetic::Angle => {
                let function = if self == Arithmetic::Power { math::power } else { math::angle_of_point };
                let result = function(&mut math::Simple, bits[0], bits[1]);
                return if is_narrow { narrowed(result) as i32 as i64 } else { result as i64 };
            }
            Arithmetic::Floor | Arithmetic::Modulo | Arithmetic::And | Arithmetic::Or | Arithmetic::Xor | Arithmetic::ShiftLeft | Arithmetic::ShiftRight => unreachable!("these are for whole numbers"),
        };
        if is_narrow { or_nan32(result as f32, &[left as u32, right as u32]) as i32 as i64 } else { or_nan64(result, &bits) as i64 }
    }

    pub fn divides(self) -> bool {
        matches!(self, Arithmetic::Divide | Arithmetic::Remainder | Arithmetic::Floor | Arithmetic::Modulo)
    }

    pub fn is_about_bits(self) -> bool {
        matches!(self, Arithmetic::And | Arithmetic::Or | Arithmetic::Xor | Arithmetic::ShiftLeft | Arithmetic::ShiftRight)
    }

    /// All results, including [`NO_RESULT`] if the right side can be 0.
    pub fn range(self, left: impl Into<Exact>, right: impl Into<Exact>) -> Exact {
        let (left, right) = (left.into(), right.into());
        let results = self.results(left, right);
        if self.divides() && right.contains(0) { Exact { max: NO_RESULT, ..results } } else { results }
    }

    /// The same without that.
    pub fn results(self, left: impl Into<Exact>, right: impl Into<Exact>) -> Exact {
        let (left, right): (Exact, Exact) = (left.into(), right.into());
        if let Arithmetic::And | Arithmetic::Or | Arithmetic::Xor = self {
            return self.results_of_bits(left, right);
        }
        if let Arithmetic::ShiftLeft | Arithmetic::ShiftRight = self {
            return self.results_of_shift(left, right);
        }
        if self == Arithmetic::Remainder {
            let largest = right.min.unsigned_abs().max(right.max.unsigned_abs()).saturating_sub(1) as i128;
            return Exact { min: left.min.clamp(-largest, 0), max: left.max.clamp(0, largest) };
        }
        if self == Arithmetic::Modulo && Arithmetic::Floor.apply_to_large(left.min, right.min) != Arithmetic::Floor.apply_to_large(left.max, right.min) {
            return Exact { min: 0, max: right.min - 1 };
        }
        // The largest results of a division come from the divisors that are the closest to 0.
        let smallest = [-1, 1].into_iter().filter(|_| self == Arithmetic::Divide);
        let is_possible = |side: &i128| right.contains(*side) && !(self == Arithmetic::Divide && *side == 0);
        let ends = [right.min, right.max].into_iter().chain(smallest).filter(is_possible);
        let results = ends.flat_map(|right| [left.min, left.max].map(|left| self.apply_to_large(left, right)));
        let range = results.fold(None, |range: Option<Exact>, result| {
            let Exact { min, max } = range.unwrap_or(Exact { min: result, max: result });
            Some(Exact { min: min.min(result), max: max.max(result) })
        });
        range.unwrap_or(Exact { min: 0, max: 0 })
    }

    fn results_of_bits(self, left: Exact, right: Exact) -> Exact {
        // Bits before the first one that differs from the sign stay the same.
        let bits = [left.min, left.max, right.min, right.max].map(|number| 128 - (number ^ number >> 127).leading_zeros()).into_iter().max().expect("there are four");
        let largest = i128::MAX >> (127 - bits);
        let smallest = if left.min < 0 || right.min < 0 { -1 - largest } else { 0 };
        match self {
            // No larger than either side that can't be negative.
            Arithmetic::And => match (left.min >= 0, right.min >= 0) {
                (true, true) => Exact { min: 0, max: left.max.min(right.max) },
                (true, false) => Exact { min: 0, max: left.max },
                (false, true) => Exact { min: 0, max: right.max },
                (false, false) => Exact { min: smallest, max: left.max.max(right.max) },
            },
            Arithmetic::Or if smallest == 0 => Exact { min: left.min.max(right.min), max: largest },
            Arithmetic::Or => Exact { min: left.min.min(right.min), max: largest },
            _ => Exact { min: smallest, max: largest },
        }
    }

    fn results_of_shift(self, left: Exact, right: Exact) -> Exact {
        let is_possible = Exact { min: 0, max: MOST_SHIFTED };
        let is_always = is_possible.contains(right.min) && is_possible.contains(right.max);
        if self == Arithmetic::ShiftLeft && !is_always && [left.min, left.max] != [0; 2] {
            return Exact { min: self.apply_to_large(left.min.min(0), MOST_SHIFTED), max: TOO_LARGE };
        }
        // The last one stands for all that are too large or negative.
        let ends = [right.min.clamp(0, MOST_SHIFTED), if is_always { right.max } else { MOST_SHIFTED }];
        let results = ends.map(|by| [left.min, left.max].map(|left| self.apply_to_large(left, by)));
        let all = || results.as_flattened().iter().copied();
        Exact { min: all().min().expect("there are four"), max: all().max().expect("there are four") }
    }
}

/// The range of a result, before anything makes sure that it fits.
#[derive(Clone, Copy, Debug, PartialEq)]
pub struct Exact {
    pub min: i128,
    pub max: i128,
}

impl From<Bounds> for Exact {
    fn from(Bounds { min, max, .. }: Bounds) -> Self {
        Exact { min: min as i128, max: max as i128 }
    }
}

impl Exact {
    pub fn contains(self, value: i128) -> bool {
        (self.min..=self.max).contains(&value)
    }

    pub fn fits(self, limits: Bounds) -> bool {
        limits.contains(self.min) && limits.contains(self.max)
    }

    /// The same numbers without their signs.
    pub fn abs(self) -> Exact {
        let [a, b] = [self.min.abs(), self.max.abs()];
        Exact { min: if self.min <= 0 && self.max >= 0 { 0 } else { a.min(b) }, max: a.max(b) }
    }

    /// What's left once everything outside of the limits has failed.
    pub fn within(self, limits: Bounds) -> Bounds {
        let clamp = |value: i128| value.clamp(limits.min as i128, limits.max as i128) as i64;
        Bounds::new(clamp(self.min), clamp(self.max))
    }
}

/// What's known about a value: it's between `min` and `max`, unless it's null. If it's a decimal that [can become large](Type::can_be_large), the first and the last number with 64
/// bits also stand for everything beyond them, see [`Bounds::of`].
#[derive(Clone, Copy, Debug, PartialEq)]
pub struct Bounds {
    pub min: i64,
    pub max: i64,
    pub nullable: bool,
}

impl Bounds {
    /// Nothing, apart from that it isn't null.
    pub const ANY: Bounds = Bounds { min: i64::MIN, max: i64::MAX, nullable: false };
    /// Nothing at all, also not whether it's null.
    pub const UNKNOWN: Bounds = Bounds { min: i64::MIN, max: i64::MAX, nullable: true };
    /// Of the constant that is always null.
    pub const NULL: Bounds = Bounds { min: 0, max: 0, nullable: true };

    pub fn new(min: i64, max: i64) -> Bounds {
        Bounds { min, max, nullable: false }
    }

    pub fn constant(value: i64) -> Bounds {
        Bounds::new(value, value)
    }

    /// All numbers that a value of this type can have.
    pub fn of(self, ty: Type) -> Exact {
        let Exact { min, max } = self.into();
        if !ty.can_be_large() {
            return Exact { min, max };
        }
        Exact { min: if self.min == i64::MIN { -LARGEST } else { min }, max: if self.max == i64::MAX { LARGEST } else { max } }
    }

    pub fn contains(self, value: i128) -> bool {
        (self.min as i128..=self.max as i128).contains(&value)
    }

    /// Whether 32 bits are enough.
    pub fn is_narrow(self) -> bool {
        ColumnType::Int32.min() <= self.min && self.max <= ColumnType::Int32.max()
    }

    /// Of something that is always true if it's `certain`, and never if it isn't `possible`.
    pub(super) fn boolean(certain: bool, possible: bool) -> Bounds {
        Bounds::new(certain as i64, possible as i64)
    }
}

#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash)]
pub enum Comparison {
    Eq,
    Ne,
    Lt,
    Le,
    Gt,
    Ge,
}

impl Comparison {
    pub fn holds(self, left: i64, right: i64) -> bool {
        match self {
            Comparison::Eq => left == right,
            Comparison::Ne => left != right,
            Comparison::Lt => left < right,
            Comparison::Le => left <= right,
            Comparison::Gt => left > right,
            Comparison::Ge => left >= right,
        }
    }

    pub(super) fn bounds(self, left: Exact, right: Exact) -> Bounds {
        match self {
            Comparison::Eq => Bounds::boolean(left.min == right.max && left.max == right.min, left.min <= right.max && right.min <= left.max),
            Comparison::Lt => Bounds::boolean(left.max < right.min, left.min < right.max),
            Comparison::Le => Bounds::boolean(left.max <= right.min, left.min <= right.max),
            Comparison::Gt | Comparison::Ge => self.swapped().bounds(right, left),
            Comparison::Ne => {
                let equal = Comparison::Eq.bounds(left, right);
                Bounds::new(1 - equal.max, 1 - equal.min)
            }
        }
    }

    /// The one that is true whenever this isn't.
    pub fn negated(self) -> Self {
        match self {
            Comparison::Eq => Comparison::Ne,
            Comparison::Ne => Comparison::Eq,
            Comparison::Lt => Comparison::Ge,
            Comparison::Le => Comparison::Gt,
            Comparison::Gt => Comparison::Le,
            Comparison::Ge => Comparison::Lt,
        }
    }

    /// The same comparison with its sides swapped.
    pub fn swapped(self) -> Self {
        match self {
            Comparison::Lt => Comparison::Gt,
            Comparison::Le => Comparison::Ge,
            Comparison::Gt => Comparison::Lt,
            Comparison::Ge => Comparison::Le,
            same => same,
        }
    }
}

/// A comparison between a column and a constant.
#[derive(Clone, Copy, Debug, PartialEq)]
pub struct Condition {
    /// By its number in the scanned table.
    pub column: usize,
    pub op: Comparison,
    pub constant: i64,
}

impl Condition {
    /// Whether it's true for all values from `min` to `max`.
    pub fn always_holds(&self, min: i64, max: i64) -> bool {
        match self.op {
            Comparison::Eq => min == self.constant && max == self.constant,
            Comparison::Ne => !(min..=max).contains(&self.constant),
            Comparison::Lt | Comparison::Le => self.op.holds(max, self.constant),
            Comparison::Gt | Comparison::Ge => self.op.holds(min, self.constant),
        }
    }

    /// Whether it can be true for any value from `min` to `max`.
    pub fn can_hold(&self, min: i64, max: i64) -> bool {
        match self.op {
            Comparison::Eq => (min..=max).contains(&self.constant),
            Comparison::Ne => min != self.constant || max != self.constant,
            Comparison::Lt | Comparison::Le => self.op.holds(min, self.constant),
            Comparison::Gt | Comparison::Ge => self.op.holds(max, self.constant),
        }
    }
}

/// Whether the value of a column is one of these numbers, which are sorted. They are the keys of a table that was stored.
#[derive(Clone, Debug, PartialEq)]
pub struct KeyCondition {
    pub column: usize,
    pub numbers: Arc<[i64]>,
}

impl KeyCondition {
    /// Whether it can be true for any value from `min` to `max`.
    pub fn can_hold(&self, min: i64, max: i64) -> bool {
        self.numbers.get(self.numbers.partition_point(|number| *number < min)).is_some_and(|next| *next <= max)
    }
}

/// The same for texts.
#[derive(Clone, Debug, PartialEq)]
pub struct TextKeyCondition {
    pub column: usize,
    pub texts: Arc<[Arc<[u8]>]>,
}

impl TextKeyCondition {
    /// Whether it can be true for any value from `min` to `max`, if these are known.
    pub fn can_hold(&self, min: Option<&[u8]>, max: Option<&[u8]>) -> bool {
        let first = min.map_or(0, |min| self.texts.partition_point(|text| **text < *min));
        self.texts.get(first).is_some_and(|next| max.is_none_or(|max| **next <= *max))
    }
}

/// The same for a column with text: whether its value is in a range, or that it isn't.
#[derive(Clone, Debug, PartialEq)]
pub struct TextCondition {
    pub column: usize,
    pub range: TextRange,
    pub negated: bool,
}

impl TextCondition {
    /// Whether it can be true for any value from `min` to `max`, if these are known.
    pub fn can_hold(&self, min: Option<&[u8]>, max: Option<&[u8]>) -> bool {
        if self.negated {
            return ![min, max].iter().all(|end| end.is_some_and(|end| self.range.contains(end)));
        }
        self.range.overlaps(min, max)
    }
}
