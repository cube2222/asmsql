//! Values that the kernel leaves out, one by one. That's slower, but knows everything that a server could send, and says what's wrong with it.

use super::{DAYS, Kind, MICROSECONDS, Reader};
use extension::calendar;
use std::fmt;

/// Why a value can't be read. It continues a sentence such as "the column `x` ...".
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Wrong {
    /// It doesn't have the form of its type.
    Broken,
    NotANumber,
    Infinite,
    TooManyDigits,
    /// After the point.
    TooPrecise,
    TooLate,
    InfiniteInterval,
    /// Its length doesn't fit in 64 bits.
    LongInterval,
    SeveralDimensions,
    LongList,
}

impl fmt::Display for Wrong {
    fn fmt(&self, f: &mut fmt::Formatter) -> fmt::Result {
        f.write_str(match self {
            Wrong::Broken => "has a value that isn't sent as it should be",
            Wrong::NotANumber => "has `NaN`, which our decimals can't be. As a float, it can: `x::float8`",
            Wrong::Infinite => "has an infinite value, which our decimals can't be. As a float, it can: `x::float8`",
            Wrong::TooManyDigits => "has a value with more digits than its type has",
            Wrong::TooPrecise => "has a value with more digits after the point than its type has",
            Wrong::TooLate => "has a timestamp after the year 294246, which is too late for us",
            Wrong::InfiniteInterval => "has an infinite interval, and ours can't be infinite",
            Wrong::LongInterval => "has an interval above 292,000 years, which is too long for us",
            Wrong::SeveralDimensions => "has an array with several dimensions, and our lists only have one",
            Wrong::LongList => "has an array with more than 4 GB",
        })
    }
}

impl Reader {
    /// Replaces everything that's [unusual](Reader::unusual) in the batch. Otherwise, returns the column with a value that can't be read.
    pub fn finish(&mut self) -> Result<(), (usize, Wrong)> {
        for place in 0..self.unusual().len() {
            let unusual = self.unusual()[place];
            let kind = self.shape().fields[unusual.column].kind;
            // The kernel has checked that they are there.
            let bytes = &self.rest(unusual.start)[..self.size(unusual.start)];
            let value = number(kind, bytes).map_err(|wrong| (unusual.column, wrong))?;
            self.set_number(unusual.column, unusual.row, value);
        }
        Ok(())
    }

    /// How many bytes a value has. That's right before it.
    fn size(&self, start: usize) -> usize {
        u32::from_be_bytes(self.rest(start - 4)[..4].try_into().expect("there are four")) as usize
    }
}

/// A single value as it's stored in a column.
pub fn number(kind: Kind, bytes: &[u8]) -> Result<i64, Wrong> {
    let whole = || bytes.try_into().map(i64::from_be_bytes).map_err(|_| Wrong::Broken);
    match kind {
        Kind::Date => match bytes.try_into().map(i32::from_be_bytes).map_err(|_| Wrong::Broken)? {
            i32::MAX => Ok(i32::MAX as i64),
            i32::MIN => Ok(-i32::MAX as i64),
            days => Some(days as i64 + DAYS).filter(|days| *days < i32::MAX as i64).ok_or(Wrong::Broken),
        },
        Kind::Timestamp => match whole()? {
            i64::MAX => Ok(i64::MAX),
            i64::MIN => Ok(-i64::MAX),
            time => time.checked_add(MICROSECONDS).ok_or(Wrong::TooLate),
        },
        Kind::Decimal { digits, scale } => {
            let value = decimal(bytes, scale)?;
            if value.unsigned_abs() >= 10u128.pow(digits as u32) { Err(Wrong::TooManyDigits) } else { Ok(value as i64) }
        }
        Kind::Time => whole().and_then(|time| if (0..=calendar::DAY).contains(&time) { Ok(time) } else { Err(Wrong::Broken) }),
        Kind::Boolean => if let [byte] = bytes { Ok((*byte != 0) as i64) } else { Err(Wrong::Broken) },
        Kind::Number { bytes: 2 } => bytes.try_into().map(|bytes| i16::from_be_bytes(bytes) as i64).map_err(|_| Wrong::Broken),
        Kind::Number { bytes: 4 } => bytes.try_into().map(|bytes| i32::from_be_bytes(bytes) as i64).map_err(|_| Wrong::Broken),
        Kind::Number { .. } => whole(),
        Kind::Bytes => unreachable!("it's no number"),
    }
}

/// The number without its point, which has `scale` digits after it.
pub fn decimal(bytes: &[u8], scale: u8) -> Result<i128, Wrong> {
    let (parts, []) = bytes.as_chunks::<2>() else { return Err(Wrong::Broken) };
    let [count, first, sign, _, groups @ ..] = parts else { return Err(Wrong::Broken) };
    let (count, first) = (u16::from_be_bytes(*count) as usize, i16::from_be_bytes(*first) as i32);
    let is_negative = match u16::from_be_bytes(*sign) {
        0 => false,
        0x4000 => true,
        0xc000 => return Err(Wrong::NotANumber),
        0xd000 | 0xf000 => return Err(Wrong::Infinite),
        _ => return Err(Wrong::Broken),
    };
    if groups.len() != count {
        return Err(Wrong::Broken);
    }
    let mut value = 0i128;
    for (number, group) in groups.iter().enumerate() {
        let group = u16::from_be_bytes(*group) as i128;
        if group > 9999 {
            return Err(Wrong::Broken);
        }
        if group == 0 {
            continue;
        }
        // How many zeros belong after it.
        let zeros = 4 * (first - number as i32) + scale as i32;
        let part = match zeros {
            0..=38 => 10i128.checked_pow(zeros as u32).and_then(|by| group.checked_mul(by)).ok_or(Wrong::TooManyDigits)?,
            39.. => return Err(Wrong::TooManyDigits),
            -3..0 if group % 10i128.pow(-zeros as u32) == 0 => group / 10i128.pow(-zeros as u32),
            _ => return Err(Wrong::TooPrecise),
        };
        value = value.checked_add(part).ok_or(Wrong::TooManyDigits)?;
    }
    if value > extension::LARGEST { Err(Wrong::TooManyDigits) } else { Ok(if is_negative { -value } else { value }) }
}
