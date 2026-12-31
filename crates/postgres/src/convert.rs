//! Makes values that are stored like texts and aren't sent like that: intervals, lists, large decimals and UUIDs. The kernel has already found their bytes.

use crate::{
    kernels::{Reader, Wrong, decimal, number},
    types::{Conversion, Reading, Sent},
};
use extension::{BATCH, Bytes, ColumnBatch, TEXT_SLACK, Type, calendar, float_order, from_float_order};

/// A month counts as 30 days if intervals are compared.
const MONTH: i64 = 30 * calendar::DAY;

/// The values of a column for a batch.
pub struct Converted {
    conversion: Conversion,
    /// One or two numbers for each row.
    values: Vec<u64>,
    /// The bytes of all of them, and where each one ends.
    bytes: Vec<u8>,
    ends: Vec<usize>,
}

impl Converted {
    pub fn new(conversion: Conversion) -> Converted {
        Converted { conversion, values: vec![0; 2 * BATCH], bytes: vec![], ends: vec![] }
    }

    fn has_numbers(&self) -> bool {
        matches!(self.conversion, Conversion::Decimal { is_large: false, .. })
    }

    /// Makes the values of a batch.
    pub fn convert(&mut self, reader: &Reader, column: usize) -> Result<(), Wrong> {
        self.bytes.clear();
        self.ends.clear();
        for row in 0..reader.count() {
            let is_null = reader.is_null(column, row);
            let bytes = reader.bytes(column, row);
            if self.has_numbers() {
                let Conversion::Decimal { digits, scale, .. } = self.conversion else { unreachable!("nothing else has numbers") };
                let value = if is_null { 0 } else { of_digits(decimal(bytes, scale)?, digits)? };
                self.values[row] = i64::try_from(value).map_err(|_| Wrong::TooManyDigits)? as u64;
                continue;
            }
            if !is_null {
                write(&self.conversion, bytes, &mut self.bytes)?;
            }
            self.ends.push(self.bytes.len());
        }
        // Only now they stay where they are.
        let len = self.bytes.len();
        self.bytes.resize(len + TEXT_SLACK, 0);
        let mut start = 0;
        for (row, end) in self.ends.iter().enumerate() {
            let Bytes { first, rest } = Bytes::new(&self.bytes[start..*end]);
            self.values[2 * row..2 * row + 2].copy_from_slice(&[first, rest]);
            start = *end;
        }
        Ok(())
    }

    /// For generated code, until the next batch. Whether a value is null is only known to the reader.
    pub fn batch(&self, valid: *const u8) -> ColumnBatch {
        ColumnBatch { values: self.values.as_ptr().cast(), valid }
    }

    /// For looking at them outside of generated code.
    pub fn number(&self, row: usize) -> i64 {
        assert!(self.has_numbers(), "it has bytes");
        self.values[row] as i64
    }

    pub fn bytes(&self, row: usize) -> &[u8] {
        &self.bytes[if row == 0 { 0 } else { self.ends[row - 1] }..self.ends[row]]
    }
}

/// Checks that it doesn't have more digits.
fn of_digits(value: i128, digits: u8) -> Result<i128, Wrong> {
    if value.unsigned_abs() >= 10u128.pow(digits as u32) { Err(Wrong::TooManyDigits) } else { Ok(value) }
}

/// Adds a value to `to`.
fn write(conversion: &Conversion, bytes: &[u8], to: &mut Vec<u8>) -> Result<(), Wrong> {
    match conversion {
        Conversion::Uuid => {
            let bytes: [u8; 16] = bytes.try_into().map_err(|_| Wrong::Broken)?;
            for (number, byte) in bytes.into_iter().enumerate() {
                if matches!(number, 4 | 6 | 8 | 10) {
                    to.push(b'-');
                }
                to.extend([byte >> 4, byte & 15].map(|digit| b"0123456789abcdef"[digit as usize]));
            }
        }
        Conversion::Interval => {
            let bytes: &[u8; 16] = bytes.try_into().map_err(|_| Wrong::Broken)?;
            let [time, days, months] = [&bytes[..8], &bytes[8..12], &bytes[12..]];
            let time = i64::from_be_bytes(time.try_into().expect("there are eight"));
            let [days, months] = [days, months].map(|part| i32::from_be_bytes(part.try_into().expect("there are four")));
            // Since version 17, there are infinite ones, where all three are the largest or the smallest number.
            if matches!((time, days, months), (i64::MAX, i32::MAX, i32::MAX) | (i64::MIN, i32::MIN, i32::MIN)) {
                return Err(Wrong::InfiniteInterval);
            }
            let length = months as i128 * MONTH as i128 + days as i128 * calendar::DAY as i128 + time as i128;
            let length = i64::try_from(length).map_err(|_| Wrong::LongInterval)?;
            // As `IntervalKind::Parts` says.
            to.extend((length as u64 ^ 1 << 63).to_be_bytes());
            match (i16::try_from(days), i16::try_from(months)) {
                (Ok(days), Ok(months)) => to.extend([days, months].map(i16::to_le_bytes).as_flattened()),
                _ => to.extend([days, months].map(i32::to_le_bytes).as_flattened()),
            }
        }
        Conversion::Decimal { digits, scale, .. } => {
            let value = of_digits(decimal(bytes, *scale)?, *digits)?;
            // As `Type::LargeDecimal` says.
            let short = &(value ^ 1 << 95).to_be_bytes()[4..];
            if (-1i128 << 95..1 << 95).contains(&value) && !matches!(short[0], 0 | 255) {
                to.extend(short);
            } else {
                to.push(if value < 0 { 0 } else { 255 });
                to.extend((value ^ 1 << 127).to_be_bytes());
            }
        }
        Conversion::List(of) => list(of, bytes, to)?,
    }
    Ok(())
}

/// An array as the server sends it, with 4 bytes for each of these: how many dimensions, whether there are nulls, the type, then for each dimension how many values and the number of the first one, and then
/// the values, each after its size. What it becomes is described at [`Type::List`].
fn list(of: &Reading, bytes: &[u8], to: &mut Vec<u8>) -> Result<(), Wrong> {
    let mut words = bytes.as_chunks::<4>().0.iter().map(|word| i32::from_be_bytes(*word));
    let (dimensions, _, _) = (words.next().ok_or(Wrong::Broken)?, words.next().ok_or(Wrong::Broken)?, words.next().ok_or(Wrong::Broken)?);
    let count = match dimensions {
        0 => 0,
        1 => words.next().and_then(|count| usize::try_from(count).ok()).ok_or(Wrong::Broken)?,
        2.. => return Err(Wrong::SeveralDimensions),
        _ => return Err(Wrong::Broken),
    };
    let mut rest = bytes.get(if count == 0 { bytes.len() } else { 20 }..).ok_or(Wrong::Broken)?;
    // Each value has a size, so there can't be more of them.
    if count > rest.len() / 4 {
        return Err(Wrong::Broken);
    }
    let mut values = Vec::with_capacity(count);
    for _ in 0..count {
        let (size, after) = rest.split_first_chunk::<4>().ok_or(Wrong::Broken)?;
        let size = i32::from_be_bytes(*size);
        if size == -1 {
            values.push(None);
            rest = after;
            continue;
        }
        let (value, after) = usize::try_from(size).ok().and_then(|size| after.split_at_checked(size)).ok_or(Wrong::Broken)?;
        values.push(Some(value));
        rest = after;
    }
    if !rest.is_empty() {
        return Err(Wrong::Broken);
    }

    let start = to.len();
    let has_nulls = values.contains(&None);
    to.extend((count as u32 | if has_nulls { 1 << 31 } else { 0 }).to_le_bytes());
    let bits: Vec<u8> = if has_nulls { values.chunks(8).map(|values| values.iter().rev().fold(0, |bits, value| bits << 1 | value.is_some() as u8)).collect() } else { vec![] };
    let stored = of.ty.stored_types()[0];
    match &of.sent {
        Sent::Value(kind) if !stored.is_text() => {
            for value in values {
                let value = value.map_or(Ok(0), |value| number(*kind, value))?;
                to.extend(&same_float(value, stored).to_le_bytes()[..kind.width()]);
            }
            to.extend(bits);
        }
        sent => {
            // The places of the ends come first, and they are only known later.
            let ends = to.len();
            to.resize(ends + 4 * count, 0);
            to.extend(bits);
            for (number, value) in values.into_iter().enumerate() {
                match (value, sent) {
                    (Some(value), Sent::Value(_)) => to.extend(value),
                    (Some(value), Sent::Other(conversion)) => write(conversion, value, to)?,
                    (None, _) => {}
                }
                let end = u32::try_from(to.len() - start).map_err(|_| Wrong::LongList)?;
                to[ends + 4 * number..][..4].copy_from_slice(&end.to_le_bytes());
            }
        }
    }
    Ok(())
}

/// There's only one way to write each list, so a float that's zero or `NaN` has no sign.
fn same_float(number: i64, ty: Type) -> i64 {
    if ty.is_float() { from_float_order(float_order(number, ty.stored()), ty.stored()) } else { number }
}
