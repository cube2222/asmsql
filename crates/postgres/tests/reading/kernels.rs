//! Random rows, also broken ones, compared with a simple reader.

use extension::{BATCH, calendar};
use postgres::{Rows, kernels::{DAYS, Field, Found, Kind, MICROSECONDS, Reader, Shape, Wrong}};

struct Random(u64);

impl Random {
    fn next(&mut self) -> u64 {
        random::next(&mut self.0)
    }

    fn below(&mut self, count: usize) -> usize {
        (self.next() % count as u64) as usize
    }

    fn one_of<T: Copy>(&mut self, values: &[T]) -> T {
        values[self.below(values.len())]
    }
}

/// What a value is in its column: a number, a text, or nothing.
#[derive(Clone, Debug, PartialEq)]
enum Value {
    Null,
    Number(i64),
    Text(Vec<u8>),
}

/// As [`extension::Type::LargeDecimal`] says.
fn large(number: i128) -> Vec<u8> {
    const SIGN: i128 = 1 << 95;
    if (SIGN - (1 << 88)..=SIGN).contains(&number.abs()) || number.abs() > SIGN {
        // Those close to the limit are a bit different on both sides, and there are none in the tests.
        return [&[if number < 0 { 0 } else { 255 }][..], &(number as u128 ^ 1 << 127).to_be_bytes()].concat();
    }
    (number + SIGN).to_be_bytes()[4..].to_vec()
}

/// What the server sends for a number that has `scale` digits after its point, in groups of four digits, without zeros at both ends.
fn decimal(number: i128, scale: u8) -> Vec<u8> {
    let too_few = (4 - scale % 4) % 4;
    // With zeros at the end, it can have more than 38 digits.
    let digits = if number == 0 { String::new() } else { number.unsigned_abs().to_string() + &"0".repeat(too_few as usize) };
    let mut groups: Vec<u16> = digits.as_bytes().rchunks(4).map(|group| str::from_utf8(group).unwrap().parse().unwrap()).collect();
    let first = if groups.is_empty() { 0 } else { groups.len() as i16 - 1 - ((scale + too_few) / 4) as i16 };
    while groups.first() == Some(&0) {
        groups.remove(0);
    }
    groups.reverse();
    let head = [groups.len() as u16, first as u16, if number < 0 { 0x4000 } else { 0 }, scale as u16];
    head.into_iter().chain(groups).flat_map(u16::to_be_bytes).collect()
}

/// A value, and what the server sends for it.
fn value(random: &mut Random, kind: Kind) -> (Value, Vec<u8>) {
    let any = random.next() as i64 >> random.below(64);
    let any = random.one_of(&[any, any, 0, i64::MAX, i64::MIN, i64::MAX - 1, i64::MIN + 1]);
    match kind {
        Kind::Number { bytes: 2 } => (Value::Number(any as i16 as i64), (any as i16).to_be_bytes().to_vec()),
        Kind::Number { bytes: 4 } => (Value::Number(any as i32 as i64), (any as i32).to_be_bytes().to_vec()),
        Kind::Number { .. } => (Value::Number(any), any.to_be_bytes().to_vec()),
        Kind::Boolean => (Value::Number(any & 1), vec![any as u8 & 1]),
        Kind::Date => {
            let days = any as i32;
            let expected = match days {
                i32::MAX => i32::MAX as i64,
                i32::MIN => -i32::MAX as i64,
                days => (days as i64).min(i32::MAX as i64 - 1 - DAYS) + DAYS,
            };
            let sent = if matches!(days, i32::MAX | i32::MIN) { days } else { (expected - DAYS) as i32 };
            (Value::Number(expected), sent.to_be_bytes().to_vec())
        }
        Kind::Timestamp => {
            let (expected, sent) = match any {
                i64::MAX => (i64::MAX, i64::MAX),
                i64::MIN => (-i64::MAX, i64::MIN),
                time => (time.min(i64::MAX - MICROSECONDS) + MICROSECONDS, time.min(i64::MAX - MICROSECONDS)),
            };
            (Value::Number(expected), sent.to_be_bytes().to_vec())
        }
        Kind::Time => {
            let time = any.unsigned_abs() as i64 & i64::MAX;
            let time = random.one_of(&[time % calendar::DAY, 0, calendar::DAY]);
            (Value::Number(time), time.to_be_bytes().to_vec())
        }
        Kind::Uuid => {
            let bytes: Vec<u8> = (0..16).map(|_| random.next() as u8).collect();
            let hex: Vec<String> = [&bytes[..4], &bytes[4..6], &bytes[6..8], &bytes[8..10], &bytes[10..]].map(|part| part.iter().map(|byte| format!("{byte:02x}")).collect()).into();
            (Value::Text(hex.join("-").into_bytes()), bytes)
        }
        Kind::Decimal { digits, scale, is_large: true } => {
            // Many of them have fewer digits.
            let number = random.next() as i64 as i128 * random.next() as i64 as i128 % 10i128.pow(1 + random.below(digits as usize) as u32);
            let number = random.one_of(&[number, number, -number, number / 1_000_000 * 1_000_000, 10i128.pow(digits as u32) - 1, 0]);
            (Value::Text(large(number)), decimal(number, scale))
        }
        Kind::Decimal { digits: digits @ 19.., scale, .. } => {
            let number = random.one_of(&[any, any / 1_000_000 * 1_000_000, any % 1000]) as i128 % 10i128.pow(digits as u32);
            (Value::Number(number as i64), decimal(number, scale))
        }
        Kind::Decimal { digits, scale, .. } => {
            let limit = 10i64.pow(digits as u32);
            let number = any % limit;
            let shorter = number / 10i64.pow(random.below(digits as usize) as u32);
            let number = random.one_of(&[number, number, shorter, limit - 1, 1 - limit, number / 100 * 100]);
            (Value::Number(number), decimal(number as i128, scale))
        }
        Kind::Bytes => {
            let len = random.one_of(&[0, 1, 3, 4, 5, 11, 12, 13, 14, 50]) + random.below(4);
            let text: Vec<u8> = (0..len).map(|_| random.next() as u8).collect();
            (Value::Text(text.clone()), text)
        }
    }
}

fn kind(random: &mut Random) -> Kind {
    let digits = 1 + random.below(18) as u8;
    let scale = random.below(digits as usize + 1) as u8;
    let decimal = Kind::Decimal { digits, scale, is_large: false };
    let digits = 19 + random.below(20) as u8;
    let scale = random.below(digits as usize + 1) as u8;
    let [wide, large] = [false, true].map(|is_large| Kind::Decimal { digits, scale, is_large });
    random.one_of(&[wide, large, Kind::Uuid, Kind::Number { bytes: 2 }, Kind::Number { bytes: 4 }, Kind::Number { bytes: 8 }, Kind::Boolean, Kind::Date, Kind::Timestamp, Kind::Time, decimal, decimal, Kind::Bytes, Kind::Bytes])
}

fn message(values: &[Option<Vec<u8>>]) -> Vec<u8> {
    let content: Vec<u8> = values.iter().flat_map(|value| value.as_ref().map_or((-1i32).to_be_bytes().to_vec(), |value| [&(value.len() as i32).to_be_bytes()[..], value].concat())).collect();
    [b"D", &(content.len() as i32 + 6).to_be_bytes()[..], &(values.len() as i16).to_be_bytes(), &content].concat()
}

fn found(reader: &Reader, row: usize) -> Vec<Value> {
    let value = |(column, field): (usize, &Field)| match field.kind {
        _ if reader.is_null(column, row) => Value::Null,
        kind if kind.width() == 16 => Value::Text(reader.bytes(column, row).to_vec()),
        _ => Value::Number(reader.number(column, row)),
    };
    reader.shape().fields.iter().enumerate().map(value).collect()
}

#[test]
fn random_rows() {
    let mut random = Random(1);
    let mut noted = 0;
    for shape in 0..300 {
        let nulls = random.one_of(&[0, 0, 5, 50, 95]);
        let fields = (0..1 + random.below(random_size(shape))).map(|_| Field { kind: kind(&mut random), nullable: nulls > 0 && random.below(3) > 0 }).collect();
        let shape = Shape { fields };
        let mut reader = Reader::new(shape.clone());
        for _ in 0..3 {
            let count = random.one_of(&[1, 2, 100, BATCH - 1, BATCH, BATCH + 1, 2 * BATCH + 77]) / if shape.fields.len() > 20 { 10 } else { 1 } + 1;
            let mut expected = vec![];
            let mut bytes = vec![];
            for _ in 0..count {
                let values = shape.fields.iter().map(|field| if field.nullable && random.below(100) < nulls { (Value::Null, None) } else { Some(value(&mut random, field.kind)).map(|(value, sent)| (value, Some(sent))).unwrap() });
                let (values, sent): (Vec<Value>, Vec<Option<Vec<u8>>>) = values.unzip();
                expected.push(values);
                bytes.extend(message(&sent));
            }
            reader.start(Rows::new(&bytes).unwrap());
            let mut rows = expected.iter();
            loop {
                match reader.next() {
                    Found::End => break,
                    Found::Broken(at) => panic!("{shape:?} is broken at {at}"),
                    Found::Batch => {}
                }
                noted += reader.unusual().len();
                assert_eq!(reader.finish(), Ok(()), "{shape:?}");
                assert_eq!(reader.count(), BATCH.min(rows.len()));
                for (row, expected) in rows.by_ref().take(reader.count()).enumerate() {
                    assert_eq!(found(&reader, row), *expected, "row {row} of {shape:?}");
                }
            }
            assert_eq!(rows.len(), 0);
            assert_eq!(reader.next(), Found::End);
        }
    }
    assert!(noted > 1000, "{noted}");
}

/// Mostly few columns, and sometimes very many.
fn random_size(shape: usize) -> usize {
    if shape % 50 == 7 { 300 } else if shape % 10 == 3 { 60 } else { 8 }
}

/// Whether a row is fine, and which values it has. `None` stands for one that the kernel may leave out.
fn simple(shape: &Shape, row: &[u8]) -> Option<Vec<Option<Vec<u8>>>> {
    let mut rest = row.get(7..)?;
    if u16::from_be_bytes([row[5], row[6]]) as usize != shape.fields.len() {
        return None;
    }
    let mut values = vec![];
    for field in &shape.fields {
        let (size, after) = rest.split_first_chunk::<4>()?;
        let size = u32::from_be_bytes(*size);
        if size == u32::MAX {
            field.nullable.then_some(())?;
            values.push(None);
            rest = after;
            continue;
        }
        let (value, after) = after.split_at_checked(size as usize)?;
        if field.kind.sent().is_some_and(|sent| sent != value.len()) {
            return None;
        }
        values.push(Some(value.to_vec()));
        rest = after;
    }
    rest.is_empty().then_some(values)
}

/// A server can send anything. The kernel has to stop at the first row that's broken, and never go beyond them.
#[test]
fn broken_rows() {
    let mut random = Random(2);
    let (mut broken, mut wrong, mut shape) = (0, 0, Shape { fields: vec![] });
    for number in 0..20_000 {
        // Each shape is a kernel, so there can't be as many as rows.
        if number % 40 == 0 {
            shape.fields = (0..1 + random.below(random_size(number / 40))).map(|_| Field { kind: kind(&mut random), nullable: random.below(2) > 0 }).collect();
        }
        let count = 1 + random.below(6);
        let mut bytes = vec![];
        let mut starts = vec![];
        for _ in 0..count {
            let values: Vec<_> = shape.fields.iter().map(|field| if field.nullable && random.below(4) == 0 { None } else { Some(value(&mut random, field.kind).1) }).collect();
            starts.push(bytes.len());
            bytes.extend(message(&values));
        }
        for _ in 0..random.below(4) {
            let at = random.below(bytes.len());
            // The frame of a row was checked before, but nothing in it.
            if !starts.iter().any(|start| (*start..start + 7).contains(&at)) {
                bytes[at] = random.one_of(&[random.0 as u8, 0, 255, 1, 4, 8, bytes[at] ^ 1, bytes[at].wrapping_add(4)]);
            }
        }
        let ends = starts[1..].iter().copied().chain([bytes.len()]);
        let rows: Vec<_> = starts.iter().copied().zip(ends).map(|(start, end)| (start, simple(&shape, &bytes[start..end]))).collect();
        let first_broken = rows.iter().find(|(_, values)| values.is_none()).map(|(start, _)| *start);
        let mut reader = Reader::new(shape.clone());
        reader.start(Rows::new(&bytes).unwrap());
        let result = reader.next();
        assert_eq!(result, first_broken.map_or(Found::Batch, Found::Broken), "{shape:?}: {bytes:?}");
        broken += first_broken.is_some() as usize;
        if first_broken.is_none() {
            // Anything can be in the values, but texts have to be the right ones.
            wrong += reader.finish().is_err() as usize;
            for (row, (_, values)) in rows.iter().enumerate() {
                for (column, (field, value)) in shape.fields.iter().zip(values.as_ref().unwrap()).enumerate() {
                    assert_eq!(reader.is_null(column, row), value.is_none());
                    if let (Kind::Bytes, Some(value)) = (field.kind, value) {
                        assert_eq!(reader.bytes(column, row), value);
                    }
                }
            }
        }
    }
    assert!(broken > 1000 && wrong > 100, "{broken}, {wrong}");
}

#[test]
fn unusual_decimals() {
    let of = |groups: &[u16], first: i16, sign: u16| -> Vec<u8> { [groups.len() as u16, first as u16, sign, 0].into_iter().chain(groups.iter().copied()).flat_map(u16::to_be_bytes).collect() };
    let read = |bytes: Vec<u8>, digits: u8, scale: u8| {
        let mut reader = Reader::new(Shape { fields: vec![Field { kind: Kind::Decimal { digits, scale, is_large: false }, nullable: false }] });
        reader.start(Rows::new(&message(&[Some(bytes)])).unwrap());
        assert_eq!(reader.next(), Found::Batch);
        reader.finish().map(|()| reader.number(0, 0)).map_err(|(_, wrong)| wrong)
    };
    assert_eq!(read(of(&[12, 3400], 0, 0), 15, 2), Ok(1234));
    assert_eq!(read(of(&[12, 3400], 0, 0x4000), 15, 2), Ok(-1234));
    assert_eq!(read(of(&[1, 0, 0, 0, 5000], 3, 0), 18, 2), Ok(100_000_000_000_050));
    assert_eq!(read(of(&[], 0, 0), 15, 2), Ok(0));
    // Zeros that a server doesn't have to leave out.
    assert_eq!(read(of(&[0, 12, 3400, 0], 1, 0), 15, 2), Ok(1234));
    assert_eq!(read(of(&[], 77, 0), 15, 2), Ok(0));
    assert_eq!(read(of(&[], 0, 0xc000), 15, 2), Err(Wrong::NotANumber));
    assert_eq!(read(of(&[], 0, 0xd000), 15, 2), Err(Wrong::Infinite));
    assert_eq!(read(of(&[], 0, 0xf000), 15, 2), Err(Wrong::Infinite));
    assert_eq!(read(of(&[1], 0, 0x9234), 15, 2), Err(Wrong::Broken));
    assert_eq!(read(of(&[12, 3450], 0, 0), 15, 2), Err(Wrong::TooPrecise));
    assert_eq!(read(of(&[1], 5, 0), 15, 2), Err(Wrong::TooManyDigits));
    assert_eq!(read(of(&[10], 0, 0), 3, 2), Err(Wrong::TooManyDigits));
    assert_eq!(read(of(&[9999], -8000, 0), 15, 2), Err(Wrong::TooPrecise));
    let mut too_long = of(&[1, 2], 0, 0);
    too_long.extend([0, 0]);
    assert_eq!(read(too_long, 15, 2), Err(Wrong::Broken));
    // With more digits, everything has to be checked, because the type may not say how many come after the point.
    assert_eq!(read(of(&[1, 2300], 0, 0), 38, 2), Ok(123));
    assert_eq!(read(of(&[1, 2345], 0, 0), 38, 2), Err(Wrong::TooPrecise));
    assert_eq!(read(of(&[1, 2350], 0, 0), 38, 2), Err(Wrong::TooPrecise));
    assert_eq!(read(of(&[1, 2325], 0, 0), 38, 2), Err(Wrong::TooPrecise));
    assert_eq!(read(of(&[9, 2233, 7203, 6854], 3, 0), 38, 0), Ok(9_223_372_036_854));
    assert_eq!(read(of(&[922, 3372, 368, 5477], 4, 0), 38, 0), Ok(9_223_372_036_854_770_000));
    assert_eq!(read(of(&[922, 3372, 368, 5478], 4, 0), 38, 0), Err(Wrong::TooManyDigits));
    assert_eq!(read(of(&[922, 3372, 368, 5477, 5807], 4, 0), 38, 0), Ok(i64::MAX));
    assert_eq!(read(of(&[1], 5, 0), 38, 0), Err(Wrong::TooManyDigits));
}
