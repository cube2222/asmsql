//! Compares the kernels that store intervals with all of their parts, and read them again, with simple versions.

mod kernels;

use backend::{Kernel, Pool};
use compiler::{
    Bytes, DAY, IntervalKind, RowFunction, TextFn, TextFunction, TextWork, Type,
    intervals::{IntervalPart, MONTH, is_cut, length_of, simple_pack, simple_pack_large, unpacked},
    write_interval,
};
use kernels::{Random, Row, Views, check, check_rows};
use std::ptr::null_mut;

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

/// The same with any length.
fn large_parts(random: &mut Random) -> [i64; 3] {
    let any = |random: &mut Random, limit: i64| match random.below(4) {
        0 => [0, 1, -1, limit - 1, -limit, 1 << 15, -1 - (1 << 15)][random.below(7)],
        1 => random.below(100) as i64 - 50,
        _ => (random.next() as i64 % limit) >> random.below(40),
    };
    [any(random, 1 << 31), any(random, 1 << 31), any(random, i64::MAX)]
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
    let mut last = [0; 3];
    for _ in 0..100_000 {
        let parts = large_parts(&mut random);
        let bytes = simple_pack_large(parts);
        assert_eq!((bytes.len(), unpacked(&bytes)), (20, parts));
        // What they're compared by is the length, and nothing else.
        let [length, other] = [parts, last].map(length_of);
        assert_eq!(TextFunction::IntervalLength.apply_text(&simple_pack_large(last)).cmp(&TextFunction::IntervalLength.apply_text(&bytes)), other.cmp(&length), "{last:?} and {parts:?}");
        // The other way to store them only keeps a part of it, but says so.
        let cut = simple_pack([length as i64, parts[1], parts[0]]);
        assert_eq!((unpacked(&cut), is_cut(&cut)), (parts, i64::try_from(length).is_err()));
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
        let functions = |is_large: bool| {
            let parts = [IntervalPart::Months, IntervalPart::Days, IntervalPart::Micros].map(|part| TextFunction::IntervalPart { part, is_large });
            parts.into_iter().chain([TextFunction::IntervalText { is_large }, if is_large { TextFunction::IntervalLength } else { TextFunction::Prefix(64) }])
        };
        for function in functions(false) {
            check(&function, &stored, &views, round % 4 == 0, |bytes| !bytes.is_empty());
        }
        let large: Vec<[i64; 3]> = (0..random.below(100)).map(|_| large_parts(&mut random)).collect();
        let rows: Vec<Row> = large.iter().map(|parts| Row { texts: vec![], numbers: parts.to_vec(), present: vec![] }).collect();
        check_rows(RowFunction::LargeInterval, &rows, round % 4 == 0, &mut random, &|row: &Row| Some(simple_pack_large(row.numbers[..].try_into().unwrap())));
        let large_ones: Vec<Vec<u8>> = large.iter().map(|parts| simple_pack_large(*parts)).chain([vec![]]).collect();
        let views = Views::new(&large_ones, &mut random);
        functions(true).for_each(|function| check(&function, &large_ones, &views, round % 4 == 0, |bytes| !bytes.is_empty()));
        // Without a part of the length.
        let cut: Vec<Vec<u8>> = large.iter().map(|parts| simple_pack([length_of(*parts) as i64, parts[1], parts[0]])).collect();
        let views = Views::new(&cut, &mut random);
        functions(false).for_each(|function| check(&function, &cut, &views, round % 4 == 0, |_| true));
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

/// Something like an interval, or exactly the usual ways to write one.
fn written(is_usual: bool, random: &mut Random) -> String {
    let digits = |random: &mut Random, most: usize| (0..1 + random.below(most)).map(|_| char::from(b'0' + random.below(10) as u8)).collect::<String>();
    let mut text = String::new();
    for part in 0..1 + random.below(3) {
        if part > 0 {
            text += if !is_usual && random.below(10) == 0 { ["", "  ", ", ", ","][random.below(4)] } else { " " };
        }
        text += ["", "", "-", "+"][random.below(4)];
        if random.below(3) == 0 {
            text += &format!("{}:{:02}:{:02}", digits(random, 3), random.below(if is_usual { 60 } else { 63 }), random.below(60));
            if random.below(2) == 0 {
                text += &format!(".{}", digits(random, if is_usual { 6 } else { 9 }));
            }
            continue;
        }
        let most = [2, 2, 4, if is_usual { 4 } else { 11 }][random.below(4)];
        text += &digits(random, most);
        text += if is_usual { "" } else { ["", "", "", ".5", ".25", "."][random.below(6)] };
        text += [" ", " ", ""][random.below(3)];
        let units = ["day", "days", "hour", "hours", "h", "m", "min", "MINUTES", "Seconds", "s", "month", "mons", "year", "years", "week", "quarter", "ms", "us", "decades"];
        let others = ["millisecond", "microseconds", "centuries", "dayx", "", "d ago", "\u{e9}", "sundays", "@@@", "[", "week\0", "{"];
        text += if !is_usual && random.below(5) == 0 { others[random.below(others.len())] } else { units[random.below(units.len())] };
    }
    if !is_usual && random.below(10) == 0 {
        text = ["P1Y2M3DT4H5M6.5S", "PT15M", "P2W", "P", "PT", "P1H", "3 10:20:30", "5", "", " ", " 1 day", "1 day ", "1 day ago", "1 day -", "10:20", "-:10:20", "1:2:3", "1 1 1", "1 day5"][random.below(19)].into();
    }
    text
}

#[test]
fn from_texts() {
    let mut random = Random(3);
    for round in 0..600 {
        let texts: Vec<Vec<u8>> = (0..100).map(|_| written(false, &mut random).into_bytes()).collect();
        let views = Views::new(&texts, &mut random);
        for explains in [true, false] {
            check(&TextFunction::ReadInterval { explains, can_be_cut: round % 2 == 0 }, &texts, &views, round % 10 == 0, |_| true);
        }
    }
}

/// Plain Rust would be much slower.
#[test]
fn usual_texts_have_a_kernel() {
    let mut random = Random(4);
    let kernel = Kernel::new(&TextFunction::ReadInterval { explains: true, can_be_cut: false }.generate().allocate(Pool::ALL));
    for _ in 0..5000 {
        let text = written(true, &mut random);
        let views = Views::new(&[text.clone().into_bytes()], &mut Random(1));
        let (mut result, mut memory) = (Bytes::default(), [0u8; 128]);
        let mut work = TextWork { strings: memory.as_mut_ptr(), stack: null_mut(), bitmap: null_mut() };
        let left = unsafe { kernel.function::<TextFn>()(views.views.as_ptr(), 1, (&raw mut result).cast(), &mut work) };
        assert_eq!(left, 0, "{text}");
    }
}

/// Every unit, also in uppercase, and texts that look like one.
#[test]
fn units() {
    const NAMES: [&str; 33] = [
        "millennium", "millennia", "century", "centuries", "c", "decade", "decades", "decs", "year", "years", "y", "yrs", "quarter", "quarters", "month", "mon", "mons", "week", "weeks", "w", "day",
        "days", "d", "hours", "h", "hrs", "minutes", "min", "m", "seconds", "secs", "msec", "usecs",
    ];
    let mut texts: Vec<Vec<u8>> = vec![];
    for name in NAMES {
        texts.extend([format!("3 {name}"), format!("-3{}", name.to_uppercase()), format!("3 {name}x"), format!("3 x{name}"), format!("3 {}", &name[1..])].map(String::into_bytes));
        assert!(TextFunction::ReadInterval { explains: false, can_be_cut: false }.apply_text(format!("3 {name}").as_bytes()).len() >= 12, "{name}");
    }
    check(&TextFunction::ReadInterval { explains: true, can_be_cut: false }, &texts, &Views::new(&texts, &mut Random(1)), true, |_| true);
}
