//! Compares the kernels that store intervals with all of their parts, and read them again, with simple versions.

mod kernels;

use compiler::{
    DAY, IntervalKind, RowFunction, TextFunction, Type,
    intervals::{IntervalPart, MONTH, simple_pack, unpacked},
    write_interval,
};
use kernels::{Random, Row, Views, check, check_rows};

/// The months, days and microseconds of one, where the length still fits.
fn parts(random: &mut Random) -> [i64; 3] {
    let near = |random: &mut Random, limit: i64| [0, 1, -1, limit - 1, limit, -limit, -limit - 1][random.below(7)];
    let months = match random.below(3) {
        0 => near(random, 1 << 15),
        1 => random.below(100) as i64 - 50,
        _ => [0, 3_000_000, -3_000_000][random.below(3)],
    };
    let days = match random.below(3) {
        0 => near(random, 1 << 15),
        1 => random.below(100) as i64 - 50,
        _ => [0, 9_000_000, -9_000_000][random.below(3)],
    };
    let micros = match random.below(3) {
        0 => near(random, 1 << 31),
        1 => (random.next() % (3 * DAY as u64)) as i64 - DAY,
        _ => 0,
    };
    [months, days, micros]
}

fn length([months, days, micros]: [i64; 3]) -> i64 {
    months * MONTH + days * DAY + micros
}

fn packed(parts: [i64; 3]) -> Vec<u8> {
    simple_pack([length(parts), parts[1], parts[0]])
}

#[test]
fn what_is_stored_is_read_again() {
    let mut random = Random(1);
    let mut last = [0; 3];
    for _ in 0..100_000 {
        let parts = parts(&mut random);
        let bytes = packed(parts);
        assert_eq!(unpacked(&bytes), parts);
        // The order of the bytes is the one of the lengths. If they are the same, it can be any.
        if length(last) != length(parts) {
            assert_eq!(packed(last).cmp(&bytes), length(last).cmp(&length(parts)), "{last:?} and {parts:?}");
        }
        last = parts;
    }
}

#[test]
fn functions() {
    let mut random = Random(2);
    assert_eq!(RowFunction::Interval.ty(), Type::Interval(IntervalKind::Parts));
    for round in 0..200 {
        let all: Vec<[i64; 3]> = (0..random.below(100)).map(|_| parts(&mut random)).collect();
        let rows: Vec<Row> = all.iter().map(|parts| Row { texts: vec![], numbers: vec![length(*parts), parts[1], parts[0]], present: vec![] }).collect();
        let expected = |row: &Row| Some(simple_pack(row.numbers[..].try_into().unwrap()));
        check_rows(RowFunction::Interval, &rows, round % 4 == 0, &mut random, &expected);

        // Nulls can be empty.
        let stored: Vec<Vec<u8>> = all.iter().map(|parts| packed(*parts)).chain([vec![]]).collect();
        let views = Views::new(&stored, &mut random);
        for function in [TextFunction::IntervalPart(IntervalPart::Months), TextFunction::IntervalPart(IntervalPart::Days), TextFunction::Prefix(64)] {
            check(&function, &stored, &views, round % 4 == 0, |bytes| !bytes.is_empty());
        }
        check(&TextFunction::IntervalText, &stored, &views, round % 4 == 0, |bytes| !bytes.is_empty());
        for (parts, bytes) in all.iter().zip(&stored) {
            assert_eq!(TextFunction::Prefix(64).apply(bytes), length(*parts));
        }
    }
}

#[test]
fn printing() {
    let text = |parts| {
        let mut text = String::new();
        write_interval(&mut text, parts).unwrap();
        text
    };
    assert_eq!(text([14, 3, 26 * DAY / 24]), "1 year 2 months 3 days 26:00:00");
    assert_eq!(text([-1, 1, -1]), "-1 month 1 day -00:00:00.000001");
    assert_eq!(text([0, 0, 0]), "00:00:00");
}
