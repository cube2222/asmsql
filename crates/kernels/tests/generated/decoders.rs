//! Compares every decode kernel with a simple implementation.

use backend::{Kernel, Pool};
use extension::{Bytes, ColumnType, LARGEST, calendar::DAY};
use kernels::{
    generate::{decode::{Conversion, DECODE_SLACK, DecodeFn, Decoder, DeltaState, MAX_CODE_WIDTH, MAX_DECIMAL_BYTES, TimeUnit}, intervals::{LONG, MONTH, is_cut, simple_pack, unpacked}, large::{LONGEST, to_bytes as to_bytes_of_large}, uuid},
};
use std::ops::Range;

const TYPES: [ColumnType; 2] = [ColumnType::Int32, ColumnType::Int64];
const ALL_TYPES: [ColumnType; 3] = [ColumnType::Int32, ColumnType::Int64, ColumnType::Text];
const GROUPS: usize = 9;
const VALUES: usize = GROUPS * 8;

struct Random(u64);

impl Random {
    fn next(&mut self) -> u64 {
        random::next(&mut self.0)
    }

    fn bits(&mut self, width: usize) -> u64 {
        // All bits set is the easiest way to notice bits from the wrong value.
        let value = if self.next().is_multiple_of(4) { u64::MAX } else { self.next() };
        if width == 0 { 0 } else { value >> (64 - width) }
    }
}

fn pack(values: &[u64], width: usize) -> Vec<u8> {
    let mut bytes = vec![0; (values.len() * width).div_ceil(8)];
    for (i, value) in values.iter().enumerate() {
        for bit in (0..width).filter(|b| value >> b & 1 == 1) {
            let at = i * width + bit;
            bytes[at / 8] |= 1 << (at % 8);
        }
    }
    bytes
}

/// The second number of a string can be anything, as long as it belongs to the first one.
fn to_bytes(values: &[i64], ty: ColumnType) -> Vec<u8> {
    let bytes = |v: &i64| [v.to_le_bytes(), v.wrapping_mul(7).to_le_bytes()].concat();
    values.iter().flat_map(|v| bytes(v).into_iter().take(ty.width())).collect()
}

fn range(bytes: &[u8]) -> Range<usize> {
    let range = bytes.as_ptr_range();
    range.start as usize..range.end as usize
}

/// Runs a kernel as machine code, and in the interpreter to check what memory it accesses.
fn run(decoder: Decoder, input: &[u8], extra: &mut [u8], tables: Option<Range<usize>>) -> Vec<u8> {
    let ty = match decoder {
        Decoder::Convert(_) => ColumnType::Int64,
        Decoder::Dictionary { ty, .. } | Decoder::Delta { ty, .. } | Decoder::BigEndian { ty, .. } => ty,
        Decoder::Expand { ty } | Decoder::Gather { ty } | Decoder::Split { ty } => ty,
        Decoder::Narrow | Decoder::Codes { .. } => ColumnType::Int32,
        Decoder::Widen => ColumnType::Int64,
        Decoder::Intervals | Decoder::Uuids | Decoder::SameLength => ColumnType::Text,
    };
    // What comes after the input must not matter.
    let mut padded = vec![0xee; 1];
    padded.extend(input);
    padded.extend([0xdd; DECODE_SLACK]);
    let input = &padded[1..];
    let function = decoder.generate();

    let mut outputs = [(); 2].map(|_| vec![0x55; VALUES * ty.width() + 8]);
    let before = extra.to_vec();
    let mut memory = vec![range(input), range(extra), range(&outputs[0][..VALUES * ty.width()])];
    memory.extend(tables);
    let arguments = [input.as_ptr() as u64, GROUPS as u64, extra.as_mut_ptr() as u64, outputs[0].as_mut_ptr() as u64];
    unsafe { function.interpret(&arguments, &memory) };
    let after = extra.to_vec();

    extra.copy_from_slice(&before);
    let kernel = Kernel::new(&function.allocate(Pool::ALL));
    unsafe { kernel.function::<DecodeFn>()(input.as_ptr(), GROUPS, extra.as_mut_ptr(), outputs[1].as_mut_ptr()) };
    assert_eq!(outputs[0], outputs[1], "{decoder:?}");
    assert_eq!(after, extra, "{decoder:?}");
    assert_eq!(outputs[1][VALUES * ty.width()..], [0x55; 8], "{decoder:?} wrote too much");
    outputs[1].truncate(VALUES * ty.width());
    outputs[1].clone()
}

#[test]
fn dictionary() {
    let mut random = Random(1);
    for ty in ALL_TYPES {
        for width in 0..=MAX_CODE_WIDTH {
            // Codes can have more bits than they need.
            let needed = width.min(20);
            let codes: Vec<u64> = (0..VALUES).map(|_| random.bits(needed)).collect();
            // Repeating a few values makes large dictionaries quick to build.
            let distinct: Vec<i64> = (0..1021).map(|_| random.next() as i64).collect();
            let mut dictionary = to_bytes(&distinct, ty).repeat((1 << needed) / distinct.len() + 1);
            dictionary.truncate(ty.width() << needed);
            let expected: Vec<i64> = codes.iter().map(|c| distinct[*c as usize % distinct.len()]).collect();
            let decoded = run(Decoder::Dictionary { ty, width }, &pack(&codes, width), &mut dictionary, None);
            assert_eq!(decoded, to_bytes(&expected, ty), "{ty:?}, {width} bits");
        }
    }
}

#[test]
fn codes() {
    let mut random = Random(6);
    for width in 0..=MAX_CODE_WIDTH {
        let codes: Vec<u64> = (0..VALUES).map(|_| random.bits(width)).collect();
        let decoded = run(Decoder::Codes { width }, &pack(&codes, width), &mut [], None);
        let expected: Vec<i64> = codes.iter().map(|code| *code as i64).collect();
        assert_eq!(decoded, to_bytes(&expected, ColumnType::Int32), "{width} bits");
    }
}

#[test]
fn gather() {
    let mut random = Random(7);
    for ty in ALL_TYPES {
        let values: Vec<i64> = (0..100).map(|_| random.next() as i64).collect();
        let positions: Vec<u32> = (0..VALUES).map(|_| (random.next() % 100) as u32).collect();
        let expected: Vec<i64> = positions.iter().map(|at| values[*at as usize]).collect();
        let mut positions: Vec<u8> = positions.iter().flat_map(|at| at.to_le_bytes()).collect();
        assert_eq!(run(Decoder::Gather { ty }, &to_bytes(&values, ty), &mut positions, None), to_bytes(&expected, ty), "{ty:?}");
    }
}

#[test]
fn delta() {
    let mut random = Random(2);
    for ty in TYPES {
        for width in 0..=64 {
            let packed: Vec<u64> = (0..VALUES).map(|_| random.bits(width)).collect();
            let state = DeltaState { next: random.next() as i64, min_delta: random.next() as i64 >> (width % 64) };
            let mut next = state.next;
            let expected: Vec<i64> = packed
                .iter()
                .map(|p| {
                    let value = next;
                    next = next.wrapping_add(*p as i64).wrapping_add(state.min_delta);
                    value
                })
                .collect();
            let mut extra: Vec<u8> = [state.next, state.min_delta].iter().flat_map(|v| v.to_le_bytes()).collect();
            let decoded = run(Decoder::Delta { ty, width }, &pack(&packed, width), &mut extra, None);
            assert_eq!(decoded, to_bytes(&expected, ty), "{ty:?}, {width} bits");
            assert_eq!(extra[..ty.width()], next.to_le_bytes()[..ty.width()], "{ty:?}, {width} bits");
        }
    }
}

#[test]
fn big_endian() {
    let mut random = Random(4);
    for ty in TYPES {
        for bytes in 1..=MAX_DECIMAL_BYTES {
            // They always fit in the type, even if they have more bytes.
            let bits = 8 * bytes.min(ty.width());
            let values: Vec<i64> = (0..VALUES).map(|_| (random.bits(bits) << (64 - bits)) as i64 >> (64 - bits)).collect();
            let input: Vec<u8> = values.iter().flat_map(|v| (*v as i128).to_be_bytes().into_iter().skip(16 - bytes)).collect();
            let decoded = run(Decoder::BigEndian { ty, bytes }, &input, &mut [], None);
            assert_eq!(decoded, to_bytes(&values, ty), "{ty:?}, {bytes} bytes");
        }
    }
}

/// Those with more than 64 bits become texts, which are empty for more than 38 digits.
#[test]
fn large_decimals() {
    let mut random = Random(10);
    for bytes in 1..=MAX_DECIMAL_BYTES {
        for few in [0, 1, 30] {
            let values: Vec<i128> = (0..VALUES).map(|_| {
                let any = (random.next() as i128) << 64 | random.next() as i128;
                // Most columns have some bits that are never used.
                any >> (128 - 8 * bytes) >> random.bits(7).min(few * 4)
            }).collect();
            let input: Vec<u8> = values.iter().flat_map(|value| value.to_be_bytes().into_iter().skip(16 - bytes)).collect();
            let mut memory = vec![0; VALUES * LONGEST];
            let decoded = run(Decoder::BigEndian { ty: ColumnType::Text, bytes }, &input, &mut memory, None);
            for (value, text) in values.iter().zip(decoded.as_chunks::<16>().0) {
                let text = unsafe { text.as_ptr().cast::<Bytes>().read_unaligned() };
                let expected = if value.unsigned_abs() > LARGEST as u128 { vec![] } else { to_bytes_of_large(*value) };
                assert_eq!(unsafe { text.bytes() }, expected, "{value} with {bytes} bytes");
                assert!(text.has_address() || text == Bytes::new(&expected));
            }
        }
    }
}

#[test]
fn stored_intervals() {
    let mut random = Random(11);
    for few in [0, 8, 20, 40] {
        let values: Vec<[i64; 3]> = (0..VALUES).map(|_| {
            let mut part = || (random.next() as i32 >> random.bits(6).min(few).min(31)) as i64;
            [part(), part(), part() as u32 as i64]
        }).collect();
        let input: Vec<u8> = values.iter().flatten().flat_map(|part| (*part as u32).to_le_bytes()).collect();
        let mut memory = vec![0; VALUES * LONG];
        let decoded = run(Decoder::Intervals, &input, &mut memory, None);
        for ([months, days, millis], text) in values.into_iter().zip(decoded.as_chunks::<16>().0) {
            let text = unsafe { text.as_ptr().cast::<Bytes>().read_unaligned() };
            let millis_together = months * (MONTH / 1000) + days * (DAY / 1000) + millis;
            assert_eq!(unsafe { text.bytes() }, simple_pack([millis_together.wrapping_mul(1000), days, months]), "{months} months, {days} days, {millis} ms");
            // The parts are right, also if the length has lost some bits.
            assert_eq!((unpacked(unsafe { text.bytes() }), is_cut(unsafe { text.bytes() })), ([months, days, millis * 1000], millis_together.checked_mul(1000).is_none()));
        }
    }
}

#[test]
fn stored_uuids() {
    let mut random = Random(12);
    let input: Vec<u8> = (0..VALUES * uuid::IN_FILE).map(|_| random.next() as u8).collect();
    let mut memory = vec![0; VALUES * uuid::LEN];
    let decoded = run(Decoder::Uuids, &input, &mut memory, Some(uuid::memory()));
    for (bytes, text) in input.as_chunks::<{ uuid::IN_FILE }>().0.iter().zip(decoded.as_chunks::<16>().0) {
        let text = unsafe { text.as_ptr().cast::<Bytes>().read_unaligned() };
        assert_eq!(unsafe { text.bytes() }, uuid::to_text(*bytes));
        assert_eq!(uuid::from_text(unsafe { text.bytes() }), Some(*bytes));
    }
}

#[test]
fn texts_with_the_same_length() {
    let mut random = Random(13);
    for len in [1usize, 2, 3, 7, 11, 12, 13, 16, 20, 32, 100] {
        let mut input: Vec<u8> = (0..VALUES * len).map(|_| random.next() as u8).collect();
        // Short ones are a part of the result, and there has to be something to read after the last one.
        input.resize(input.len() + 12, 0xaa);
        let decoded = run(Decoder::SameLength, &input, &mut (len as u64).to_le_bytes(), Some(kernels::generate::texts::constants()));
        for (bytes, text) in input.chunks_exact(len).zip(decoded.as_chunks::<16>().0) {
            let text = unsafe { text.as_ptr().cast::<Bytes>().read_unaligned() };
            assert_eq!(text.len(), len);
            assert!(text.has_address() || text == Bytes::new(bytes));
        }
    }
}

#[test]
fn narrow() {
    let mut random = Random(5);
    let values: Vec<i64> = (0..VALUES).map(|_| random.next() as i32 as i64).collect();
    let decoded = run(Decoder::Narrow, &to_bytes(&values, ColumnType::Int64), &mut [], None);
    assert_eq!(decoded, to_bytes(&values, ColumnType::Int32));
    let decoded = run(Decoder::Widen, &to_bytes(&values, ColumnType::Int32), &mut [], None);
    assert_eq!(decoded, to_bytes(&values, ColumnType::Int64));
}

#[test]
fn unsigned_numbers() {
    let mut random = Random(10);
    let bits: Vec<i64> = (0..VALUES).map(|i| match i % 5 { 0 => -1, 1 => i as i32 as i64 - 7, 2 => i64::MIN + i as i64, _ => random.next() as i64 }).collect();
    let decoded = |conversion| run(Decoder::Convert(conversion), &to_bytes(&bits, ColumnType::Int64), &mut [], None);
    assert_eq!(decoded(Conversion::Unsigned32), to_bytes(&bits.iter().map(|bits| *bits as u32 as i64).collect::<Vec<_>>(), ColumnType::Int64));
    // The smallest number is 0, so they are in order.
    assert_eq!(decoded(Conversion::Unsigned64), to_bytes(&bits.iter().map(|bits| (*bits as u64 as i128 - (1 << 63)) as i64).collect::<Vec<_>>(), ColumnType::Int64));
}

#[test]
fn timestamps() {
    let mut random = Random(9);
    let any = |random: &mut Random, most: i64| random.next() as i64 % most;
    let millis: Vec<i64> = (0..VALUES).map(|_| any(&mut random, i64::MAX / 1000)).collect();
    let decoded = run(Decoder::Convert(Conversion::Time(TimeUnit::Milliseconds)), &to_bytes(&millis, ColumnType::Int64), &mut [], None);
    assert_eq!(decoded, to_bytes(&millis.iter().map(|value| value * 1000).collect::<Vec<_>>(), ColumnType::Int64));

    // Noon on the first day of the year 2000 was the Julian day 2451545.
    let (days, times): (Vec<i64>, Vec<i64>) = (0..VALUES).map(|i| (i as i64 * 1000 - 20_000, random.next() as i64 & (1 << 46) - 1)).unzip();
    let bytes: Vec<u8> = days.iter().zip(&times).flat_map(|(day, time)| [&time.to_le_bytes()[..], &(2_451_545 + *day as i32).to_le_bytes()].concat()).collect();
    let expected: Vec<i64> = days.iter().zip(&times).map(|(day, time)| (10_957 + day) * DAY + time / 1000).collect();
    assert_eq!(run(Decoder::Convert(Conversion::Time(TimeUnit::Julian)), &bytes, &mut [], None), to_bytes(&expected, ColumnType::Int64));
}

#[test]
fn expand() {
    let mut random = Random(3);
    for ty in ALL_TYPES {
        // Covers every byte of the bitmap.
        for round in 0..256 {
            let mut valid: Vec<u8> = (0..GROUPS).map(|_| random.next() as u8).collect();
            valid[round % GROUPS] = round as u8;
            let is_valid = |row: &usize| valid[row / 8] >> (row % 8) & 1 == 1;
            let values: Vec<i64> = (0..VALUES).filter(is_valid).map(|_| random.next() as i64).collect();
            let mut next = values.iter();
            let expected: Vec<i64> = (0..VALUES).map(|row| if is_valid(&row) { *next.next().unwrap() } else { 0 }).collect();
            let decoded = run(Decoder::Expand { ty }, &to_bytes(&values, ty), &mut valid.clone(), Some(0..usize::MAX));
            assert_eq!(decoded, to_bytes(&expected, ty), "{ty:?}");
        }
    }
}

#[test]
fn split() {
    let mut random = Random(8);
    for ty in TYPES {
        // The last group of a page can be cut short.
        for count in [VALUES, VALUES - 7, VALUES - 1] {
            let values: Vec<i64> = (0..count).map(|_| random.next() as i64).collect();
            let bytes = to_bytes(&values, ty);
            let split: Vec<u8> = (0..ty.width()).flat_map(|byte| (0..count).map(move |i| i * ty.width() + byte)).map(|at| bytes[at]).collect();
            let decoded = run(Decoder::Split { ty }, &split, &mut (count as u64).to_le_bytes(), None);
            assert_eq!(decoded[..bytes.len()], bytes, "{ty:?}, {count} values");
        }
    }
}

#[test]
fn numbers_are_unique() {
    let mut all = vec![];
    for ty in ALL_TYPES {
        all.extend((0..=MAX_CODE_WIDTH).map(|width| Decoder::Dictionary { ty, width }.number()));
        all.extend((1..=MAX_DECIMAL_BYTES).map(|bytes| Decoder::BigEndian { ty, bytes }.number()));
        all.push(Decoder::Expand { ty }.number());
        all.push(Decoder::Gather { ty }.number());
        all.push(Decoder::Split { ty }.number());
    }
    for ty in TYPES {
        all.extend((0..=64).map(|width| Decoder::Delta { ty, width }.number()));
    }
    all.extend((0..=MAX_CODE_WIDTH).map(|width| Decoder::Codes { width }.number()));
    all.extend([Decoder::Narrow, Decoder::Widen, Decoder::Intervals, Decoder::Uuids, Decoder::SameLength].map(Decoder::number));
    let units = [TimeUnit::Milliseconds, TimeUnit::Julian].map(Conversion::Time);
    all.extend(units.into_iter().chain([Conversion::Unsigned32, Conversion::Unsigned64]).map(|conversion| Decoder::Convert(conversion).number()));
    all.sort();
    assert!(all.windows(2).all(|w| w[0] < w[1]) && *all.last().unwrap() < Decoder::COUNT);
}
