//! Writes random moments in random formats, and reads them again.

mod kernels;

use backend::{Kernel, Pool};
use compiler::{
    DAY, Error, MomentFormat, TextFn, TextFunction, TextWork, Type, Zone, civil, days, error_at,
    moments::{MONTHS, Part, Unit, WEEKDAYS},
    run_text,
};
use kernels::{Random, Views};
use std::{ptr::null_mut, sync::Arc};

const HOUR: i64 = DAY / 24;
const MINUTE: i64 = HOUR / 60;
const SECOND: i64 = MINUTE / 60;

/// A local time, and how far that's ahead of UTC.
struct Moment {
    date: i64,
    /// After midnight.
    nanos: i64,
    ahead: i64,
}

fn pick<T: Clone>(random: &mut Random, from: &[T]) -> T {
    from[random.below(from.len())].clone()
}

fn moment(random: &mut Random) -> Moment {
    let (first, last) = if random.below(3) == 0 { (days(1, 1, 1), days(9999, 12, 31)) } else { (days(1969, 1, 1), days(2068, 12, 31)) };
    let digits = pick(random, &[1, 1_000, 1_000_000, 1_000_000_000]);
    let nanos = (random.next() % 86_400_000_000_000) as i64 / digits * digits;
    Moment { date: first + random.below((last - first + 1) as usize) as i64, nanos, ahead: (random.below(28 * 4) as i64 - 48) * 15 * MINUTE }
}

/// A format with everything that a moment needs, in any order, and something in between.
fn parts(random: &mut Random) -> Vec<Part> {
    let mut parts = vec![];
    let between = |parts: &mut Vec<Part>, random: &mut Random| {
        let text = |text: &str| Part::Text(text.as_bytes().into());
        match random.below(12) {
            0..2 => parts.push(Part::Spaces),
            2 => parts.push(Part::Separator(b'-')),
            3 => {}
            4 => parts.extend([text(","), Part::Spaces]),
            5 => parts.extend([Part::Spaces, text("of"), Part::Spaces, text("the"), Part::Spaces]),
            _ => parts.push(text(pick(random, &["-", "-", "/", ".", ":", "T", "é"]))),
        }
    };
    if random.below(5) == 0 {
        parts.extend([Part::Weekday { is_short: random.below(2) == 0 }, Part::Spaces]);
    }
    let year = if random.below(4) == 0 { Part::Number(Unit::ShortYear, 2) } else { Part::Number(Unit::Year, 4) };
    let month = pick(random, &[Part::Number(Unit::Month, 2), Part::Number(Unit::Month, 2), Part::Month { is_short: true }, Part::Month { is_short: false }]);
    let day = Part::Number(Unit::Day, 2);
    let date = match random.below(6) {
        0 => vec![year, Part::Number(Unit::DayOfYear, 3)],
        1 | 2 => vec![day, month, year],
        3 => vec![month, day, year],
        _ => vec![year, month, day],
    };
    for part in date {
        parts.push(part);
        between(&mut parts, random);
    }
    if random.below(4) > 0 {
        let has_halves = random.below(4) == 0;
        parts.push(if has_halves { Part::Number(Unit::HalfHour, 2) } else { Part::Number(Unit::Hour, 2) });
        for unit in &[Unit::Minute, Unit::Second][..random.below(3)] {
            between(&mut parts, random);
            parts.push(Part::Number(*unit, 2));
        }
        if parts.last() == Some(&Part::Number(Unit::Second, 2)) && random.below(2) == 0 {
            parts.extend([Part::Text(b".".as_slice().into()), Part::Fraction(pick(random, &[3, 6, 9]))]);
        }
        if has_halves {
            parts.extend([Part::Spaces, Part::HalfOfDay]);
        }
        if random.below(4) == 0 {
            parts.push(Part::Offset);
        }
    }
    parts
}

/// The number for it that's in a text, or 0 for nothing.
fn number(unit: Unit, Moment { date, nanos, .. }: &Moment) -> i64 {
    let ((year, month, day), micros) = (civil(*date), nanos / 1000);
    match unit {
        Unit::Year => year,
        Unit::ShortYear => year % 100,
        Unit::Month => month,
        Unit::Day => day,
        Unit::DayOfYear => date - days(year, 1, 1) + 1,
        Unit::Hour => micros / HOUR,
        Unit::HalfHour => (micros / HOUR + 11) % 12 + 1,
        Unit::Minute => micros / MINUTE % 60,
        Unit::Second => micros / SECOND % 60,
        _ => unreachable!("they aren't in these formats"),
    }
}

/// A moment in a format, and what reading it should return. If it `is_padded`, all numbers have all of their digits.
fn written(parts: &[Part], ty: Type, moment: &Moment, is_padded: bool, random: &mut Random) -> (String, Option<i64>) {
    let mut text = String::new();
    let has = |unit: Unit| parts.iter().any(|part| matches!(part, Part::Number(other, _) if *other == unit));
    let mut nanos = 0;
    let mut ahead = None;
    for (i, part) in parts.iter().enumerate() {
        let is_before_digit = matches!(parts.get(i + 1), Some(Part::Number(..)));
        match part {
            Part::Text(other) => text += str::from_utf8(other).unwrap(),
            Part::Spaces => text.push(' '),
            Part::Separator(other) => text.push(*other as char),
            Part::Number(unit, digits) => {
                let number = number(*unit, moment);
                // Without anything in between, only the number of digits says where the next one starts.
                let digits = if is_padded || is_before_digit { *digits as usize } else { 0 };
                text += &format!("{number:0digits$}");
            }
            Part::Fraction(most) => {
                let digits = &format!("{:09}", moment.nanos % 1_000_000_000)[..*most as usize];
                nanos = format!("{digits:0<9}").parse().unwrap();
                text += if is_padded { digits } else { &digits[..digits.trim_end_matches('0').len().max(1)] };
            }
            Part::Month { is_short } | Part::Weekday { is_short } => {
                let name = if let Part::Month { .. } = part { MONTHS[civil(moment.date).1 as usize - 1] } else { WEEKDAYS[(moment.date + 4).rem_euclid(7) as usize] };
                let name = &name[..if *is_short { 3 } else { name.len() }];
                text += &match random.below(4) {
                    0 => name.to_uppercase(),
                    1 => name.to_lowercase(),
                    _ => name.into(),
                };
            }
            Part::HalfOfDay => text += pick(random, &[["AM", "PM"], ["am", "pm"]])[(moment.nanos / 1000 / HOUR / 12) as usize],
            Part::Offset => {
                let (sign, minutes) = (if moment.ahead < 0 { '-' } else { '+' }, moment.ahead.abs() / MINUTE);
                let colon = pick(random, &[":", ""]);
                text += &match (minutes / 60, minutes % 60) {
                    (0, 0) if random.below(2) == 0 => "Z".into(),
                    (hours, 0) if random.below(2) == 0 => format!("{sign}{hours:02}"),
                    (hours, minutes) => format!("{sign}{hours:02}{colon}{minutes:02}"),
                };
                ahead = Some(moment.ahead);
            }
            Part::Zone => unreachable!("it isn't in these formats"),
        }
    }
    if ty == Type::Date {
        return (text, Some(moment.date));
    }
    let has_hour = has(Unit::Hour) || has(Unit::HalfHour);
    let time = if has(Unit::Second) { moment.nanos / 1000 / SECOND * SECOND } else if has(Unit::Minute) { moment.nanos / 1000 / MINUTE * MINUTE } else if has_hour { moment.nanos / 1000 / HOUR * HOUR } else { 0 };
    let local = moment.date * DAY + time + nanos / 1000;
    let ahead = ahead.or(ty.zone().map(|zone| zone.offset(local, true))).unwrap_or(0);
    let micros = local - ahead;
    (text, if ty.has_nanos() { i64::try_from(micros as i128 * 1000 + nanos as i128 % 1000).ok() } else { Some(micros) })
}

/// The kernel and the simple version return what was written, and agree about everything else.
#[test]
fn formats() {
    let mut random = Random(1);
    let (mut read, mut failed, mut with_kernel) = (0, 0, 0);
    for _ in 0..600 {
        let parts = parts(&mut random);
        let zone = Zone::named(pick(&mut random, &["UTC", "Europe/Warsaw", "Asia/Kathmandu", "Africa/Casablanca"])).unwrap();
        // Without a zone in the type, there's no offset in the text either.
        let has_nanos = parts.contains(&Part::Fraction(9));
        let types = if has_nanos { [Type::TimestampNs, Type::TimestampTzNs(zone)] } else { [Type::Timestamp, Type::TimestampTz(zone)] };
        let ty = if random.below(4) == 0 { Type::Date } else { types[(parts.contains(&Part::Offset) || random.below(3) == 0) as usize] };
        let has_short_year = parts.contains(&Part::Number(Unit::ShortYear, 2));
        let format = Arc::new(MomentFormat::new(parts.clone(), ty, 1900, 69, "the format"));
        with_kernel += format.has_kernel() as usize;
        let function = TextFunction::ParseMoment { format: format.clone(), explains: true };
        let code = function.generate();
        let kernel = Kernel::new(&code.allocate(pick(&mut random, &[Pool::ALL, Pool::first(12)])));
        for round in 0..12 {
            // In some rounds, there are only usual texts, and the kernel can't leave any of them out.
            let is_usual = round % 3 == 0 && format.has_kernel();
            let mut strings: Vec<Vec<u8>> = vec![];
            for _ in 0..1 + random.below(40) {
                let mut moment = moment(&mut random);
                if has_short_year {
                    moment.date = days(1969, 1, 1) + random.below(36_500) as i64;
                }
                let is_padded = random.below(2) == 0;
                let (mut text, expected) = written(&parts, ty, &moment, is_padded, &mut random);
                assert_eq!(format.read(text.as_bytes()), expected, "{text:?} as {format:?}");
                let is_last_day = parts.contains(&Part::Number(Unit::DayOfYear, 3)) && number(Unit::DayOfYear, &moment) == 366;
                if is_usual && (is_last_day || expected.is_none() || has_nanos && ty != Type::Date && civil(moment.date).0.abs_diff(1970) > 200) {
                    continue;
                }
                if is_usual {
                    // Spaces around it are read, but not by the kernel.
                    text = text.trim_matches(' ').into();
                } else {
                    // Everything that could go wrong: characters that are missing, twice, or others.
                    for _ in 0..random.below(3) {
                        let characters: Vec<char> = text.chars().collect();
                        let at = random.below(characters.len() + 1);
                        let other = pick(&mut random, &["", "0", "9", " ", "  ", "-", ".", ":", "a", "é", "Z", "+02", "12345", "\0", "\t", "May", "PM"]);
                        let (before, after) = (characters[..at].iter().collect::<String>(), characters[at..].iter().skip(random.below(2)).collect::<String>());
                        text = before + other + &after;
                    }
                }
                strings.push(text.into_bytes());
            }
            if strings.is_empty() {
                continue;
            }
            let views = Views::new(&strings, &mut random);
            let texts = &views.views[..strings.len()];
            let mut memory = vec![0u8; function.work_size(strings.iter().map(Vec::len)).strings];
            let mut work = TextWork { strings: memory.as_mut_ptr(), stack: null_mut(), bitmap: null_mut() };
            let mut results = vec![[7u64; 2]; strings.len()];
            unsafe { run_text(&function, kernel.function(), || unreachable!("there's no other kernel"), texts, results.as_mut_ptr().cast(), &mut work) };
            assert!(work.strings <= memory.as_mut_ptr_range().end);
            for (string, [value, error]) in strings.iter().zip(&results) {
                let shown = String::from_utf8_lossy(string);
                let result = (*error == 0).then_some(*value as i64);
                assert_eq!(result, format.read(string), "{shown:?} as {format:?}");
                if result.is_none() {
                    let Error::NoResult(error) = (unsafe { error_at(*error) }) else { panic!("it's about a format") };
                    assert!(error.contains("`the format`") && (string.is_empty() || error.contains(&shown.chars().take(20).collect::<String>())), "{error}");
                }
                (read, failed) = (read + result.is_some() as usize, failed + result.is_none() as usize);
            }
            // The kernel on its own.
            let mut own = vec![[7u64; 2]; strings.len()];
            let left = unsafe { kernel.function::<TextFn>()(texts.as_ptr(), strings.len(), own.as_mut_ptr().cast(), &mut work) };
            if round % 4 == 0 {
                let arguments = [texts.as_ptr() as u64, strings.len() as u64, own.as_mut_ptr() as u64, &raw mut work as u64];
                let bytes = own.as_ptr_range();
                let ranges = [views.ranges(), function.memory(), vec![bytes.start as usize..bytes.end as usize]].concat();
                assert_eq!(unsafe { code.interpret(&arguments, &ranges) } as usize, left);
            }
            let done = strings.len() - left;
            assert_eq!(own[..done], results[..done]);
            assert!(!is_usual || left == 0, "{:?} is left out with {format:?}", String::from_utf8_lossy(&strings[done]));
        }
    }
    assert!(read > 30_000 && failed > 10_000 && with_kernel > 400, "{read}, {failed} and {with_kernel}");
}
