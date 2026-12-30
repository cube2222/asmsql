//! Ranges of numbers: what's known about a value, and about the result of a calculation.

use crate::{ColumnType, LARGEST, Type};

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
