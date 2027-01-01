//! Compares the kernels that convert the fields of JSON and CSV files with simple versions.

use backend::{Kernel, Pool};
use extension::{Bytes, Type, Zone};
use kernels::generate::{lines::{ConvertFn, Converter, Fields, LINES_SLACK, ends, parse as parse_value}, zones::memory_of};
use std::{ops::Range, ptr::null};

struct Random(u64);

impl Random {
    fn next(&mut self) -> u64 {
        random::next(&mut self.0)
    }

    fn below(&mut self, n: usize) -> usize {
        (self.next() % n as u64) as usize
    }

    fn pick<T: Clone>(&mut self, from: &[T]) -> T {
        from[self.below(from.len())].clone()
    }
}

fn range<T>(of: &[T]) -> Range<usize> {
    of.as_ptr() as usize..of.as_ptr() as usize + size_of_val(of)
}

/// Lines that end after the last field, and where each field starts.
struct Lines {
    bytes: Vec<u8>,
    places: Vec<u32>,
}

impl Lines {
    /// Each field with something after it. What comes before and after all of them is random.
    fn new(fields: &[(Vec<u8>, &[u8])], random: &mut Random) -> Lines {
        let (mut bytes, mut places) = (vec![], vec![]);
        for (field, after) in fields {
            (0..random.below(3)).for_each(|_| bytes.push(random.next() as u8));
            places.push(bytes.len() as u32);
            bytes.extend([field, *after].concat());
        }
        bytes.push(b'\n');
        // Digits, quotes and commas are what could be mistaken for a part of the last field.
        let after = random.pick(&[b'0', b'"', b',', b'x', b'.']);
        bytes.extend((0..LINES_SLACK).map(|_| if random.below(3) == 0 { random.next() as u8 } else { after }));
        // The interpreter only notices reads outside of it if this isn't followed by other known memory.
        bytes.shrink_to_fit();
        Lines { bytes, places }
    }
}

const ENDS: [u8; 256] = ends(b",} \t\r\n", true);

/// The values and the unusual rows, as machine code, after comparing them with those from the interpreter.
fn run(converter: Converter, lines: &Lines, interpreted: bool) -> (Vec<u8>, Vec<u32>) {
    let count = lines.places.len();
    let width = converter.ty().stored().width();
    let code = converter.generate();
    let run = |run: &dyn Fn(*const Fields, *mut u8, Vec<Range<usize>>) -> u64| {
        let (mut values, mut unusual) = (vec![0x55u8; count * width], vec![0x5555_5555u32; count + 1]);
        let start = lines.bytes.as_ptr();
        let fields = Fields { start, places: lines.places.as_ptr(), ends: &ENDS, separators: null(), quotes: null(), string_ends: null(), unusual: unusual.as_mut_ptr() };
        let mut memory = Converter::memory();
        memory.extend(converter.ty().zone().map_or(vec![], memory_of));
        memory.extend([range(&lines.bytes), range(&lines.places), range(&ENDS), range(&values), range(&unusual), range(std::slice::from_ref(&fields))]);
        let left = run(&fields, values.as_mut_ptr(), memory) as usize;
        unusual.truncate(left);
        // These can be anything.
        unusual.iter().for_each(|row| values[*row as usize * width..][..width].fill(0));
        (values, unusual)
    };
    let kernel = Kernel::new(&code.allocate(Pool::ALL));
    let results = run(&|fields, values, _| unsafe { kernel.function::<ConvertFn>()(fields, count, values) });
    if interpreted {
        let slow = run(&|fields, values, memory| unsafe { code.interpret(&[fields as u64, count as u64, values as u64], &memory) });
        assert_eq!(results, slow, "{converter:?}");
    }
    results
}

/// Checks numbers, dates and booleans. Returns how many of the ones that exist were left out as unusual.
fn check(converter: Converter, fields: &[(Vec<u8>, &[u8])], random: &mut Random, interpreted: bool) -> Vec<String> {
    let lines = Lines::new(fields, random);
    let (values, unusual) = run(converter, &lines, interpreted);
    let width = converter.ty().stored().width();
    let mut left_out = vec![];
    for (row, (field, after)) in fields.iter().enumerate() {
        let context = || format!("{:?} followed by {:?} as {:?}", String::from_utf8_lossy(field), String::from_utf8_lossy(after), converter.ty());
        let text = field.strip_prefix(b"\"").map_or(&field[..], |field| &field[..field.iter().position(|byte| *byte == b'"').unwrap_or(field.len())]);
        let expected = parse_value(text, converter.ty());
        if unusual.contains(&(row as u32)) {
            if expected.is_some() {
                left_out.push(String::from_utf8_lossy(field).into());
            }
            continue;
        }
        let expected = expected.unwrap_or_else(|| panic!("{} should be unusual", context()));
        assert_eq!(values[row * width..][..width], expected.to_le_bytes()[..width], "{}: {expected}", context());
    }
    left_out
}

/// Puts some of them in quotes.
fn quoted(field: String, random: &mut Random) -> (Vec<u8>, &'static [u8]) {
    let field = if random.below(3) == 0 { format!("\"{field}\"") } else { field };
    (field.into_bytes(), random.pick(&[b",", b"}", b"\n", b"\r\n", b" "]))
}

fn number(random: &mut Random) -> String {
    let bits = random.below(64) as u32;
    format!("{}{}", random.pick(&["", "-"]), random.next() >> bits >> 1)
}

fn garbage(random: &mut Random) -> String {
    let letters = ["0", "1", "9", "-", ".", "e", "E", "+", "t", "true", "false", "null", "\"", ",", " ", "x", "é", "\n", "2020-01-31", "/", ":", "00000000"];
    (0..random.below(8)).map(|_| random.pick(&letters)).collect()
}

#[test]
fn whole_numbers() {
    let random = &mut Random(1);
    for round in 0..300 {
        let fields: Vec<_> = (0..200).map(|_| quoted(number(random), random)).collect();
        assert_eq!(check(Converter::Integer, &fields, random, round < 30), [""; 0]);
    }
    let ends = ["9223372036854775807", "-9223372036854775808", "9223372036854775806", "0", "-0", "1000000000000000", "9999999999999999", "10000000000000000"];
    let ends: Vec<_> = ends.iter().map(|text| quoted(text.to_string(), random)).collect();
    assert_eq!(check(Converter::Integer, &ends, random, true), [""; 0]);
    for text in ["9223372036854775808", "-9223372036854775809", "9999999999999999999", "18446744073709551616", "100000000000000000000", "99999999999999999999999999999999999"] {
        assert_eq!(check(Converter::Integer, &[(text.into(), b",")], random, true), [""; 0]);
    }
    for round in 0..300 {
        let fields: Vec<_> = (0..200).map(|_| quoted(number(random).replace('-', ""), random)).collect();
        assert_eq!(check(Converter::Unsigned, &fields, random, round < 30), [""; 0]);
    }
    // The simple version reads the larger half, and negative ones are an error.
    for text in ["9223372036854775808", "18446744073709551615", "18446744073709551616", "-1", "-9223372036854775808", "-0"] {
        check(Converter::Unsigned, &[(text.into(), b",")], random, true);
    }
}

/// A number with a point and some digits.
fn decimal(random: &mut Random) -> String {
    let digits = |random: &mut Random, most: usize| (0..random.below(most + 1)).map(|_| random.below(10).to_string()).collect::<String>();
    let (most_before, most_after) = random.pick(&[(1, 2), (4, 4), (3, 16), (10, 8), (0, 18), (18, 1)]);
    let whole = digits(random, most_before);
    let text = format!("{}{whole}.{}", random.pick(&["", "-"]), digits(random, most_after));
    if whole.is_empty() { text.replace('.', "0.") } else { text }
}

/// Only the ones with more digits than fit, with many digits before the point, or with only zeros.
fn is_unusual_float(text: &str) -> bool {
    let text = text.trim_matches(['"', '-']);
    text.bytes().filter(|byte| byte.is_ascii_digit()).count() > 19
        || text.find('.').is_some_and(|point| point >= 16)
        || text.len() >= 16 && text.bytes().all(|byte| b".0".contains(&byte))
}

#[test]
fn floats() {
    let random = &mut Random(2);
    let mut left_out = 0;
    for round in 0..500 {
        let mut fields: Vec<String> = (0..100).map(|_| decimal(random)).collect();
        fields.extend((0..30).map(|_| number(random)));
        // The shortest digits for a float, with 16 or 17 of them.
        fields.extend((0..100).map(|_| ((random.next() >> 11) as f64 / (1u64 << 53) as f64 * [1.0, 100.0, 1e-3][random.below(3)]).to_string()));
        let fields: Vec<_> = fields.into_iter().map(|field| quoted(field, random)).collect();
        let unusual = check(Converter::Float, &fields, random, round < 30);
        assert!(unusual.iter().all(|text| is_unusual_float(text)), "{unusual:?}");
        left_out += unusual.len();
    }
    println!("{left_out} were left out");
    assert!(left_out < 20_000);
}

/// Numbers right between two floats, and the ones next to them.
#[test]
fn halfway_between_floats() {
    let random = &mut Random(3);
    let mut fields = vec![];
    for _ in 0..20_000 {
        // One bit more than a float has, divided by a power of two that has few enough digits.
        let odd = (random.next() >> 11 | 1 << 52) * 2 + 1;
        let places = random.pick(&[0, 0, 0, 1, 2, 3, 4]);
        let Some(number) = 5u64.pow(places).checked_mul(odd) else { continue };
        for number in [number - 1, number, number + 1] {
            let digits = number.to_string();
            let (whole, rest) = digits.split_at(digits.len() - places as usize);
            fields.push((if places == 0 { whole.into() } else { format!("{whole}.{rest}") }.into_bytes(), &b","[..]));
        }
    }
    let unusual = check(Converter::Float, &fields, random, false);
    assert!(unusual.iter().all(|text| is_unusual_float(text)) && unusual.len() < fields.len() / 2, "{} of {}", unusual.len(), fields.len());
    check(Converter::Float, &fields[..300], random, true);
}

#[test]
fn dates_and_booleans() {
    let random = &mut Random(4);
    // All days from year 0 to 9999, and some that don't exist.
    let mut fields = vec![];
    for year in 0..=9999 {
        for month in 0..=13 {
            let days: &[usize] = if year % 100 < 8 || (1890..2110).contains(&year) { &[0, 1, 2, 15, 28, 29, 30, 31, 32, 99] } else { &[1, 29] };
            fields.extend(days.iter().map(|day| format!("{year:04}-{month:02}-{day:02}")));
        }
    }
    let fields: Vec<_> = fields.into_iter().map(|field| quoted(field, random)).collect();
    let unusual = check(Converter::Date, &fields, random, false);
    assert!(unusual.iter().all(|text| text.contains("0000-")), "{unusual:?}");
    let words = ["true", "false", "TRUE", "False", "tRuE", "fals", "falsy", "truef", "tru", "t", "1"];
    let words: Vec<_> = (0..500).map(|_| quoted(random.pick(&words).into(), random)).collect();
    assert_eq!(check(Converter::Boolean, &words, random, true), [""; 0]);
}

/// Everything that's written in the usual way is converted, and other ways are left out.
#[test]
fn timestamps() {
    let random = &mut Random(8);
    for round in 0..400 {
        let mut fields = vec![];
        for _ in 0..100 {
            let (hours, others) = if random.below(10) == 0 { (30, 70) } else { (24, 60) };
            let date = format!("{:04}-{:02}-{:02}", random.pick(&[1, 4, 1677, 1678, 1900, 1969, 1970, 2000, 2024, 2261, 2262, 9999]), 1 + random.below(12), 1 + random.below(31));
            let time = format!("{:02}:{:02}:{:02}", random.below(hours), random.below(others), random.below(others));
            let digits = random.pick(&[0, 0, 1, 3, 6, 9, 9, 10, 14]);
            let fraction: String = (0..digits).map(|_| char::from(b'0' + random.below(10) as u8)).collect();
            let point = if digits > 0 || random.below(30) == 0 { "." } else { "" };
            fields.push(format!("{date}{}{time}{point}{fraction}{}", random.pick(&[" ", " ", "T", "t", "  "]), random.pick(&["", "", "Z", "ZZ", "+01:00"])));
            // One character is something else.
            let mut other = format!("{date} {time}.{fraction}");
            let at = random.below(other.len());
            other.replace_range(at..at + 1, random.pick(&["0", "9", "/", ":", ".", "-", "x"]));
            fields.push(other);
        }
        let fields: Vec<_> = fields.into_iter().map(|field| quoted(field, random)).map(|(field, after)| (field, if after == b" " { &b","[..] } else { after })).collect();
        let zone = Zone::named(random.pick(&["UTC", "Europe/Warsaw", "Asia/Kathmandu", "Africa/Casablanca", "Pacific/Apia"])).unwrap();
        for converter in [Converter::Timestamp, Converter::TimestampTz(zone)] {
            let unusual = check(converter, &fields, random, round < 40);
            assert!(!unusual.iter().any(|text| is_usual_timestamp(text)), "{unusual:?}");
        }
        for converter in [Converter::TimestampNs, Converter::TimestampTzNs(zone)] {
            let unusual = check(converter, &fields, random, round < 40);
            let is_near = |text: &str| (1678..2262).contains(&text.trim_matches('"')[..4].parse::<i32>().unwrap());
            assert!(!unusual.iter().any(|text| is_usual_timestamp(text) && is_near(text)), "{unusual:?}");
        }
    }
}

/// The same for the times of a day.
#[test]
fn times() {
    let random = &mut Random(11);
    let is_usual = |text: &str| {
        let text = text.trim_matches('"');
        let (time, fraction) = text.split_once('.').map_or((text, None), |(time, fraction)| (time, Some(fraction)));
        let parts: Vec<&str> = time.split(':').collect();
        let fits = |(part, most): (&&str, u32)| part.len() == 2 && part.parse::<u32>().is_ok_and(|number| number < most) && !part.contains('+');
        parts.len() == 3 && parts.iter().zip([24, 60, 60]).all(fits) && fraction.is_none_or(|digits| (1..=9).contains(&digits.len()) && digits.bytes().all(|digit| digit.is_ascii_digit()))
    };
    for round in 0..200 {
        let mut fields = vec![];
        for _ in 0..100 {
            let (hours, others) = if random.below(10) == 0 { (30, 70) } else { (24, 60) };
            let digits = random.pick(&[0, 0, 1, 3, 6, 9, 10, 14]);
            let fraction: String = (0..digits).map(|_| char::from(b'0' + random.below(10) as u8)).collect();
            let mut text = format!("{:02}:{:02}:{:02}{}{fraction}", random.below(hours), random.below(others), random.below(others), if digits > 0 { "." } else { "" });
            if random.below(3) == 0 {
                let at = random.below(text.len());
                text.replace_range(at..at + 1, random.pick(&["0", "9", "/", ":", ".", "-", "x", ""]));
            }
            fields.push(text);
        }
        let fields: Vec<_> = fields.into_iter().map(|field| quoted(field, random)).map(|(field, after)| (field, if after == b" " { &b","[..] } else { after })).collect();
        for converter in [Converter::Time, Converter::TimeNs] {
            let unusual = check(converter, &fields, random, round < 40);
            assert!(!unusual.iter().any(|text| is_usual(text)), "{unusual:?}");
        }
    }
}

/// Whether all digits are where they usually are, with 1 to 9 of them after the point. Year 0 is unusual, as for dates.
fn is_usual_timestamp(text: &str) -> bool {
    let text = text.trim_matches('"');
    let Some((start, rest)) = text.split_at_checked(19) else { return false };
    let is_right = |(char, form): (u8, u8)| if form == b'0' { char.is_ascii_digit() } else { char == form || form == b' ' && char == b'T' };
    let rest = rest.strip_suffix('Z').unwrap_or(rest);
    let is_fraction = |digits: &str| (1..=9).contains(&digits.len()) && digits.bytes().all(|digit| digit.is_ascii_digit());
    let has_form = start.bytes().zip(*b"0000-00-00 00:00:00").all(is_right) && !start.starts_with("0000");
    has_form && (rest.is_empty() || rest.strip_prefix('.').is_some_and(is_fraction))
}

/// Anything can be in a file. Nothing that isn't a value may look like one, and no other memory may be read.
#[test]
fn anything_else() {
    let random = &mut Random(5);
    for round in 0..400 {
        let fields: Vec<_> = (0..100).map(|_| quoted(garbage(random), random)).collect();
        let zone = Zone::named("Europe/Warsaw").unwrap();
        for converter in [Converter::Integer, Converter::Unsigned, Converter::Float, Converter::Boolean, Converter::Date, Converter::Time, Converter::TimeNs, Converter::Timestamp, Converter::TimestampNs, Converter::TimestampTz(zone), Converter::TimestampTzNs(zone)] {
            // Fields end at the first comma or space here.
            let ends = |byte: &u8| ENDS[*byte as usize] & 1 == 1;
            let fields: Vec<_> = fields.iter().map(|(field, after)| (field[..field.iter().position(ends).unwrap_or(field.len())].to_vec(), *after)).collect();
            check(converter, &fields, random, round < 60);
        }
        run(Converter::JsonText, &Lines::new(&fields, random), true);
    }
}

/// What a string in JSON stands for, if it's usual.
fn usual_text(field: &[u8]) -> Option<&[u8]> {
    field.strip_prefix(b"\"").map(|rest| rest.strip_suffix(b"\"").unwrap()).filter(|text| !text.contains(&b'\\'))
}

#[test]
fn texts() {
    let random = &mut Random(6);
    for round in 0..300 {
        let fields = (0..60).map(|_| {
            let most = random.pick(&[4, 14, 40, 300]);
            let mut text: String = (0..random.below(most)).map(|_| random.pick(&["a", "b", "ß", " ", "1", "]", "}"])).collect();
            if random.below(3) > 0 {
                // Everything can be in quotes, if quotes are escaped.
                let unusual = [",", "\t", "'", "\\\""];
                (0..random.below(4)).filter(|i| *i != 1).for_each(|_| text += random.pick(&unusual[..if text.len() % 2 == 0 { 3 } else { 4 }]));
                text = format!("\"{text}\"");
            }
            (text.into_bytes(), random.pick(&[&b","[..], b"\n", b"\r\n"]))
        });
        let fields: Vec<_> = fields.collect();
        let lines = Lines::new(&fields, random);
        let (values, unusual) = run(Converter::JsonText, &lines, round < 40);
        for (row, (field, _)) in fields.iter().enumerate() {
            let expected = usual_text(field);
            assert_eq!(expected.is_none(), unusual.contains(&(row as u32)), "{:?}", String::from_utf8_lossy(field));
            if let Some(expected) = expected {
                let text = unsafe { *values.as_ptr().cast::<Bytes>().add(row) };
                assert_eq!(unsafe { text.bytes() }, expected, "{:?}", String::from_utf8_lossy(field));
                assert!(text.has_address() || text == Bytes::new(expected), "zeros have to come after short strings");
            }
        }
    }
}

/// Nothing ends these strings.
#[test]
fn strings_without_an_end() {
    let random = &mut Random(7);
    for len in 0..200 {
        let line = [b"\"", &vec![b'a'; len][..]].concat();
        assert_eq!(run(Converter::JsonText, &Lines::new(&[(line, b"")], random), true).1, [0], "{len} bytes");
    }
    assert_eq!(Converter::new(Type::Int32), None);
}
