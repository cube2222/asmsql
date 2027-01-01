//! Puts text together from random values, and compares it with a simple version.

use backend::{Kernel, Pool};
use compiler::*;
use std::{ops::Range, ptr::null, result::Result};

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

/// Values of a column, in place of which nulls have 0.
struct Data {
    name: String,
    ty: Type,
    values: Vec<Option<i64>>,
    /// If it's text, the values are positions in here.
    texts: Vec<Vec<u8>>,
    /// What's said about the values, if that's not true.
    wrong_bounds: Option<Bounds>,
}

impl Data {
    fn numbers(name: &str, ty: Type, values: Vec<Option<i64>>) -> Data {
        Data { name: name.into(), ty, values, texts: vec![], wrong_bounds: None }
    }

    fn column(&self) -> Column {
        let order = |value: &i64| if self.ty.is_float() { float_order(*value, self.ty.stored()) } else { *value };
        let present = || self.values.iter().flatten().map(order);
        let nullable = self.values.contains(&None);
        if let Some(bounds) = self.wrong_bounds { return Column::new(self.ty, bounds) }
        if self.ty == Type::Text { return Column::any(self.ty, nullable) }
        Column::new(self.ty, Bounds { min: present().min().unwrap_or(0), max: present().max().unwrap_or(0), nullable })
    }

    fn text(&self, row: usize) -> Option<Vec<u8>> {
        self.values[row].map(|value| if self.ty == Type::Text { self.texts[value as usize].clone() } else { printed(value, self.ty).into_bytes() })
    }
}

fn range<T>(slice: &[T]) -> Range<usize> {
    let range = slice.as_ptr_range();
    range.start as usize..range.end as usize
}

/// Where the constants of an expression are.
fn constants_of(expr: &Expr) -> Vec<Range<usize>> {
    let own = if let ExprKind::Text(text) = &expr.kind { Some(text.memory()) } else { None };
    own.into_iter().chain(expr.parts().into_iter().flat_map(constants_of)).collect()
}

/// The text in all rows, or none if it's a constant. If the query fails, it's what the pipeline returns.
type Texts = Result<Option<Vec<Option<Vec<u8>>>>, u64>;

/// Runs a query with a single column of text.
fn run(expr: &str, data: &[Data], pool: Pool, interprets: bool) -> Texts {
    let rows = data[0].values.len();
    let schema = Schema::new(data.iter().map(|data| &data.name), Facts::exact(rows, data.iter().map(Data::column).collect()));
    let query = parse(&format!("SELECT {expr} FROM t"), |_| Ok::<_, Error>(schema.clone())).unwrap();
    let pipelines = Pipelines::new(&query.plan, Hashing::default()).unwrap();
    let columns = &pipelines.scan.columns;
    // If all values are the same, it's a constant.
    let Some(made) = columns.iter().rev().find_map(|column| column.made.as_ref()) else { return Ok(None) };
    let MadeOf::Parts { bytes, texts } = &made.how else { unreachable!("it's put together") };

    let mut inputs: Vec<(Vec<u8>, Vec<u8>, Vec<u8>)> = vec![];
    for column in columns {
        let Data { ty, values, texts, .. } = &data[column.number];
        let strings: Vec<u8> = [&texts.concat()[..], &[0xcd; TEXT_SLACK]].concat();
        let starts: Vec<usize> = texts.iter().scan(0, |at, text| { *at += text.len(); Some(*at - text.len()) }).collect();
        let bytes = |value: &Option<i64>| match (value, ty) {
            (Some(value), Type::Text) => {
                let Bytes { first, rest } = Bytes::new(&strings[starts[*value as usize]..][..texts[*value as usize].len()]);
                [first.to_le_bytes(), rest.to_le_bytes()].concat()
            }
            (value, ty) => [value.unwrap_or(0).to_le_bytes(), [0; 8]].concat()[..ty.stored().width()].to_vec(),
        };
        let mut memory: Vec<u8> = values.iter().flat_map(bytes).collect();
        memory.extend(vec![0; 16 * ROWS_PER_STEP]);
        let valid = values.chunks(64).flat_map(|values| values.iter().enumerate().fold(0u64, |bits, (i, value)| bits | (value.is_some() as u64) << i).to_le_bytes());
        inputs.push((memory, valid.collect(), strings));
    }
    let nulls = data.iter().any(|data| data.values.contains(&None));
    let batches: Vec<ColumnBatch> = inputs.iter().map(|(values, valid, _)| ColumnBatch { values: values.as_ptr(), valid: if nulls { valid.as_ptr() } else { null() } }).collect();

    let len = |column: &usize, row: usize| data[columns[*column].number].text(row).map_or(0, |text| text.len());
    let longest = |part: &Vec<usize>| (0..rows).map(|row| part.iter().map(|column| len(column, row)).max().unwrap()).sum::<usize>();
    let size = bytes * rows + texts.iter().map(longest).sum::<usize>() + CONCAT_SLACK;
    let (mut strings, mut output, mut valid) = (vec![0xee; size], vec![[0u64; 2]; rows], vec![u64::MAX; rows.div_ceil(64)]);
    let (strings_at, output_at) = (strings.as_mut_ptr(), output.as_mut_ptr());
    // Nothing else is used.
    let mut state: GroupState = unsafe { std::mem::zeroed() };
    (state.strings, state.output, state.valid) = (strings_at, output_at.cast(), valid.as_mut_ptr());
    let function = made.pipeline.generate(nulls, false).allocate(pool);
    let arguments = [batches.as_ptr() as u64, rows as u64, &raw mut state as u64];
    let status = if interprets {
        let mut memory: Vec<Range<usize>> = inputs.iter().flat_map(|(values, valid, strings)| [range(values), range(valid), range(strings)]).collect();
        memory.extend([range(&batches), range(&strings), range(&output), range(&valid), range(std::slice::from_ref(&state))]);
        memory.extend(constants());
        memory.extend(constants_of(&made.expr));
        memory.extend(made.pipeline.loops.iter().flat_map(|l| &l.steps).flat_map(|step| match step {
            Step::Lookup { of, .. } => vec![of.memory()],
            Step::ZoneOffset { of, .. } => of.memory().into(),
            _ => vec![],
        }));
        unsafe { function.interpret(&arguments, &memory) }
    } else {
        unsafe { Kernel::new(&function).function::<PipelineFn>()(batches.as_ptr().cast(), rows, (&raw mut state).cast()) }
    };
    if status != DONE {
        return Err(status);
    }
    let end = unsafe { state.strings.offset_from(strings_at) };
    assert!((0..=(size - CONCAT_SLACK) as isize).contains(&end), "{end} of {size} bytes");
    let text = |row: usize| {
        let [first, rest] = output[row];
        let text = Bytes { first, rest };
        let is_valid = valid[row / 64] >> (row % 64) & 1 == 1;
        assert!(is_valid || (first, rest) == (0, 0));
        // The same numbers as for any other text.
        let bytes = unsafe { text.bytes().to_vec() };
        assert_eq!(text.has_address() as u64 * rest + first, Bytes::new(&bytes).first + text.has_address() as u64 * rest);
        assert!(text.has_address() || text == Bytes::new(&bytes));
        is_valid.then_some(bytes)
    };
    Ok(Some((0..rows).map(text).collect()))
}

fn check(expr: &str, data: &[Data], expected: &dyn Fn(usize) -> Option<Vec<u8>>, random: &mut Random) {
    let interprets = data[0].values.len() < 100 && random.below(2) == 0;
    let rows = run(expr, data, random.pick(&[Pool::ALL, Pool::first(8)]), interprets).unwrap_or_else(|status| panic!("{expr} returns {status}"));
    for (row, actual) in rows.into_iter().flatten().enumerate() {
        let expected = expected(row);
        assert!(actual == expected, "{expr}, row {row}: {:?} instead of {:?}", actual.map(|text| String::from_utf8_lossy(&text).to_string()), expected.map(|text| String::from_utf8_lossy(&text).to_string()));
    }
}

const TYPES: [Type; 21] = [
    Type::Boolean, Type::Int32, Type::Int64, Type::Date, Type::Timestamp, Type::TimestampNs, Type::Time, Type::TimeNs, Type::Interval(IntervalKind::Days), Type::Interval(IntervalKind::Passed), Type::Interval(IntervalKind::Time), Type::Float32, Type::Float64,
    Type::Decimal { digits: 1, scale: 1 }, Type::Decimal { digits: 9, scale: 2 }, Type::Decimal { digits: 18, scale: 0 }, Type::Decimal { digits: 18, scale: 8 },
    Type::Decimal { digits: 18, scale: 15 }, Type::Decimal { digits: 18, scale: 16 }, Type::Decimal { digits: 18, scale: 18 }, Type::Decimal { digits: 38, scale: 9 },
];

/// The same, and some with a time zone.
fn types() -> Vec<Type> {
    let zone = |name| Zone::named(name).unwrap();
    [&TYPES[..], &[Type::TimestampTz(Zone::utc()), Type::TimestampTz(zone("Europe/Warsaw")), Type::TimestampTzNs(zone("Asia/Kathmandu")), Type::TimestampTzNs(zone("Africa/Casablanca"))]].concat()
}

/// Any number of digits, and those around powers of ten and at the ends of what's possible.
fn number(ty: Type, random: &mut Random) -> i64 {
    if let Some(infinity) = ty.infinity().filter(|_| random.below(10) == 0) {
        return if random.below(2) == 0 { infinity } else { -infinity };
    }
    let mut limits = ty.limits();
    if ty.zone().is_some() {
        // At the very end, the local time doesn't fit anymore.
        let day = if ty.has_nanos() { DAY * 1000 } else { DAY };
        limits = Bounds::new(limits.min + day, limits.max - day);
    }
    let power = 10i64.pow(random.below(19) as u32);
    let number = match random.below(4) {
        0 => random.next() as i64 >> random.below(64),
        1 => power * (1 + random.below(3) as i64) + random.below(3) as i64 - 1,
        2 => -power + random.below(3) as i64 - 1,
        _ => random.pick(&[limits.min, limits.min + 1, limits.max, limits.max - 1, 0, 1, -1]),
    };
    // Dates and timestamps around now.
    let number = match ty.without_zone() {
        Type::Date if random.below(2) == 0 => random.below(40_000) as i64 - 10_000,
        Type::Timestamp if random.below(2) == 0 => (random.below(40_000) as i64 - 10_000) * DAY + (random.next() % DAY as u64) as i64 / power * power,
        Type::TimestampNs if random.below(2) == 0 => (random.below(40_000) as i64 - 10_000) * DAY * 1000 + (random.next() % (DAY as u64 * 1000)) as i64 / power * power,
        Type::Time => (random.next() % (DAY as u64 + 1)) as i64 / power * power,
        Type::TimeNs => (random.next() % (1000 * DAY as u64 + 1)) as i64 / power * power,
        // Whole seconds or days, among others.
        Type::Interval(_) if random.below(2) == 0 => (random.next() % (3 * DAY as u64)) as i64 / power * power - DAY,
        _ => number,
    };
    match ty {
        Type::Float32 => random_float(random, ty),
        Type::Float64 => random_float(random, ty),
        _ => number.clamp(limits.min, limits.max),
    }
}

fn random_float(random: &mut Random, ty: Type) -> i64 {
    const UNUSUAL: [f64; 18] = [
        0.0, -0.0, f64::INFINITY, f64::NEG_INFINITY, f64::NAN, -f64::NAN, 5e-324, f64::MIN_POSITIVE, f64::MAX, 1e23, 1e22, 1e16, 9999999999999998.0, 1e15, 0.0001, 0.00001, 9007199254740993.0, 123456789012345680.0,
    ];
    let float = match random.below(6) {
        0 => random.pick(&UNUSUAL),
        // Any bits.
        1 => f64::from_bits(random.next()),
        // Few digits.
        2 => (random.next() % 10u64.pow(random.below(18) as u32 + 1)) as f64 / 10f64.powi(random.below(24) as i32),
        // Powers of two, and those next to them.
        3 => f64::from_bits(((random.below(2046) as u64) << 52).wrapping_add(random.below(3) as u64).wrapping_sub(1) & i64::MAX as u64),
        4 => (random.next() >> random.below(64)) as f64,
        _ => random.next() as f64 / u64::MAX as f64,
    };
    let any = random.next() as u32;
    match ty {
        Type::Float32 if random.below(3) == 0 => any as i32 as i64,
        Type::Float32 => (float as f32).to_bits() as i32 as i64,
        _ => float.to_bits() as i64,
    }
}

fn text(random: &mut Random) -> Vec<u8> {
    let most = random.pick(&[1, 5, 13, 20, 40, 100]);
    (0..random.below(most)).map(|_| random.pick(b"abcdefghijklmnopqrstuvwxyz0123456789")).collect()
}

/// With or without nulls, and sometimes only with values that are close to each other.
fn values(ty: Type, rows: usize, random: &mut Random) -> Vec<Option<i64>> {
    let nulls = random.pick(&[0, 0, 10, 90, 100]);
    let limit = 10i64.pow(random.below(19) as u32);
    let (is_small, is_positive) = (random.below(2) == 0 && !ty.is_float(), random.below(2) == 0);
    let mut value = || {
        let number = number(ty, random);
        if ty.is_infinite(number) {
            return number;
        }
        let number = if is_small { number % limit } else { number };
        if is_positive && !ty.is_float() { number.saturating_abs().min(ty.limits().max) } else { number }
    };
    let values: Vec<i64> = (0..rows).map(|_| value()).collect();
    values.into_iter().map(|value| (random.below(100) >= nulls).then_some(value)).collect()
}

#[test]
fn single_values() {
    let mut random = Random(1);
    for ty in types() {
        for rows in [1, 7, 63, 64, 65, 2000, 2000, 2000, 50_000] {
            let data = [Data::numbers("x", ty, values(ty, rows, &mut random))];
            check("x::VARCHAR", &data, &|row| data[0].text(row), &mut random);
        }
    }
}

/// All floats with 32 bits would take a few minutes, so these are only some of them.
#[test]
fn many_floats() {
    let mut random = Random(2);
    for ty in [Type::Float32, Type::Float64] {
        for _ in 0..20 {
            let data = [Data::numbers("x", ty, (0..100_000).map(|_| Some(random_float(&mut random, ty))).collect())];
            check("x::VARCHAR", &data, &|row| data[0].text(row), &mut random);
        }
    }
}

#[test]
fn all_dates() {
    // All days of a few years, and some days of all others.
    let near = (-800_000..200_000).step_by(37).chain(-720_000..-718_000).chain(2_932_000..2_934_000).chain(0..3000);
    let limits = Type::Date.limits();
    let all = near.chain((limits.min..limits.max).step_by(99_991)).chain([limits.min, limits.max]).map(Some).collect();
    let data = [Data::numbers("x", Type::Date, all)];
    check("x::VARCHAR", &data, &|row| data[0].text(row), &mut Random(3));
}

/// The bounds of values come from files, which can be wrong. Then the text is too, but it must not need more memory than there is for it. `run` checks
/// that.
///
/// It can also be an error that a value is out of range: nobody looks for infinite times if there can't be any, and then the local time doesn't fit.
#[test]
fn values_outside_of_their_bounds() {
    let mut random = Random(5);
    for ty in types().into_iter().filter(|ty| *ty != Type::Boolean) {
        for i in 0..200 {
            let rows = random.pick(&[1, 64, 99]);
            // Mostly the same one, because all rows together have to need too much.
            let same = number(ty, &mut random);
            let values: Vec<Option<i64>> = (0..rows).map(|_| Some(if random.below(4) == 0 { number(ty, &mut random) } else { same })).collect();
            let (a, b) = (number(ty, &mut random), number(ty, &mut random));
            let bounds = Bounds::new(a.min(b), if a == b { a.max(b).saturating_add(1) } else { a.max(b) });
            let data = [Data { wrong_bounds: Some(bounds), ..Data::numbers("x", ty, values) }];
            let is_day = matches!(ty.without_zone(), Type::Date | Type::Timestamp | Type::TimestampNs);
            let formats = ["strftime(x, '%Y')", "strftime(x, '%Y%m%d at %H:%M:%S.%n')", "strftime(x, '%-d of %B')"].into_iter().filter(|_| is_day);
            for expr in ["x::VARCHAR", "x || ' and ' || x"].into_iter().chain(formats) {
                let result = run(expr, &data, Pool::ALL, i % 2 == 0);
                assert!(result.is_ok() || result == Err(OUT_OF_RANGE) && ty.zone().is_some(), "{expr} of a {ty:?} within {bounds:?}: {:?}", result.err());
            }
        }
    }
}

/// What one of the codes in a format stands for. Nanoseconds are only for timestamps that have them.
fn formatted(code: &str, nanos: i128) -> String {
    let second = nanos.div_euclid(1_000_000_000) as i64;
    let (date, second, rest) = (second.div_euclid(86_400), second.rem_euclid(86_400), nanos.rem_euclid(1_000_000_000));
    let ((year, month, day), hour) = (civil(date), second / 3600);
    let (day_of_year, weekday) = (date - days(year, 1, 1) + 1, (date + 4).rem_euclid(7));
    // The one that has the Thursday.
    let thursday = date - (weekday + 6) % 7 + 3;
    let iso_year = civil(thursday).0;
    let (plain, code) = code.strip_prefix('-').map_or((false, code), |code| (true, code));
    let (number, digits) = match code {
        "Y" => (year, 4),
        "G" => (iso_year, 4),
        "y" => (year.abs() % 100, 2),
        "m" => (month, 2),
        "d" => (day, 2),
        "j" => (day_of_year, 3),
        "H" => (hour, 2),
        "I" => ((hour + 11) % 12 + 1, 2),
        "M" => (second / 60 % 60, 2),
        "S" => (second % 60, 2),
        "w" => (weekday, 1),
        "u" => ((weekday + 6) % 7 + 1, 1),
        "U" => ((day_of_year + 6 - weekday) / 7, 2),
        "W" => ((day_of_year + 6 - (weekday + 6) % 7) / 7, 2),
        "V" => ((thursday - days(iso_year, 1, 1)) / 7 + 1, 2),
        "g" => (rest as i64 / 1_000_000, 3),
        "f" => (rest as i64 / 1000, 6),
        "n" => (rest as i64, 9),
        "%" => return "%".into(),
        "p" => return if hour < 12 { "AM" } else { "PM" }.into(),
        "a" | "A" => {
            let name = ["Sunday", "Monday", "Tuesday", "Wednesday", "Thursday", "Friday", "Saturday"][weekday as usize];
            return if code == "a" { &name[..3] } else { name }.into();
        }
        _ => {
            let name = ["January", "February", "March", "April", "May", "June", "July", "August", "September", "October", "November", "December"][month as usize - 1];
            return if code == "B" { name } else { &name[..3] }.into();
        }
    };
    // Negative years don't have zeros in front.
    if plain || number < 0 { number.to_string() } else { format!("{number:0digits$}") }
}

#[test]
fn formats() {
    const CODES: [&str; 34] = [
        "Y", "G", "y", "m", "d", "j", "H", "I", "M", "S", "w", "u", "U", "W", "V", "g", "f", "n", "%", "p", "a", "A", "b", "h", "B", "-y", "-m", "-d", "-j", "-H", "-I", "-M", "-S", "Y",
    ];
    let mut random = Random(6);
    for i in 0..600 {
        let ty = random.pick(&[Type::Date, Type::Timestamp, Type::TimestampNs]);
        let data = [Data::numbers("x", ty, values(ty, random.pick(&[1, 10, 64, 200]), &mut random))];
        // Alternates between codes and texts, some of which are digits.
        let common = ["%Y-%m-%d", "%Y-%m", "%Y%m%d%H%M%S", "%d/%m/%Y %H:%M:%S", "%Y-%m-%dT%H:%M:%S.%f", "%H:%M"];
        let format = match common.get(i) {
            Some(format) => format.to_string(),
            None => (0..1 + random.below(8)).map(|_| match random.below(3) {
                0 => random.pick(&["", "0", "-", "10:", " of the year ", "a rather long text with 40 letters and so"]).to_string(),
                _ => format!("%{}", random.pick(&CODES)),
            }).collect(),
        };
        let unit = match ty {
            Type::Date => 86_400_000_000_000,
            Type::Timestamp => 1000,
            _ => 1i128,
        };
        // There's no year for an infinite one.
        let expected = |row: usize| data[0].values[row].filter(|value| !ty.is_infinite(*value)).map(|value| {
            let (mut text, mut rest) = (String::new(), &format[..]);
            while let Some((before, after)) = rest.split_once('%') {
                let len = if after.starts_with('-') { 2 } else { 1 };
                text += before;
                text += &formatted(&after[..len], value as i128 * unit);
                rest = &after[len..];
            }
            (text + rest).into_bytes()
        });
        check(&format!("strftime(x, '{format}')"), &data, &expected, &mut random);
    }
}

/// A `CASE` within the text needs room for the longest of its values, and not for all of them together.
#[test]
fn room_for_one_of_several_texts() {
    let columns = [Column::any(Type::Int32, true), Column::any(Type::Text, true), Column::any(Type::Text, true)];
    let schema = Schema::new(["n", "s", "t"].map(String::from).iter(), Facts::exact(10, columns.to_vec()));
    let sql = "SELECT CASE n WHEN 1 THEN s WHEN 2 THEN t WHEN 3 THEN 'abc' WHEN 4 THEN 'a longer text' WHEN 5 THEN s END || '!' || s FROM t";
    let query = parse(sql, |_| Ok::<_, Error>(schema.clone())).unwrap();
    let pipelines = Pipelines::new(&query.plan, Hashing::default()).unwrap();
    let columns = &pipelines.scan.columns;
    let made = columns.iter().find_map(|column| column.made.as_ref()).unwrap();
    let MadeOf::Parts { bytes, texts } = &made.how else { unreachable!("it's put together") };
    let texts: Vec<Vec<usize>> = texts.iter().map(|part| part.iter().map(|column| columns[*column].number).collect()).collect();
    assert_eq!((*bytes, texts), ("a longer text!".len(), vec![vec![1, 2], vec![1]]));
}

#[test]
fn several_parts() {
    let mut random = Random(4);
    for _ in 0..600 {
        let rows = random.pick(&[1, 10, 64, 99, 500]);
        let mut data: Vec<Data> = (0..1 + random.below(3)).map(|i| {
            let ty = random.pick(&types());
            Data::numbers(&format!("n{i}"), ty, values(ty, rows, &mut random))
        }).collect();
        for i in 0..1 + random.below(3) {
            let texts: Vec<Vec<u8>> = (0..1 + random.below(50)).map(|_| text(&mut random)).collect();
            let nulls = random.pick(&[0, 0, 20]);
            let values = (0..rows).map(|_| (random.below(100) >= nulls).then_some(random.below(texts.len()) as i64)).collect();
            data.push(Data { name: format!("s{i}"), ty: Type::Text, values, texts, wrong_bounds: None });
        }
        // The columns or constants that it's made from.
        let parts: Vec<Result<usize, Vec<u8>>> = (0..2 + random.below(5)).map(|_| if random.below(3) == 0 { Err(text(&mut random)) } else { Ok(random.below(data.len())) }).collect();
        if parts.iter().all(|part| part.is_err()) || parts.iter().filter(|part| part.as_ref().is_err_and(|text| text.is_empty())).count() + 1 >= parts.len() {
            continue;
        }
        let part = |part: &Result<usize, Vec<u8>>| match part {
            Ok(column) => data[*column].name.clone(),
            Err(text) => format!("'{}'", String::from_utf8_lossy(text)),
        };
        let names: Vec<String> = parts.iter().map(part).collect();
        let text_of = |part: &Result<usize, Vec<u8>>, row: usize| part.as_ref().map_or_else(|text| Some(text.clone()), |column| data[*column].text(row));
        let of = |row: usize| parts.iter().map(|part| text_of(part, row)).collect::<Vec<Option<Vec<u8>>>>();
        check(&names.join(" || "), &data, &|row| of(row).into_iter().collect::<Option<Vec<_>>>().map(|parts| parts.concat()), &mut random);
        // A moment has two parts, which are put together on their own there. `run` only looks at the last text.
        if data.iter().any(|data| data.ty.zone().is_some()) {
            continue;
        }
        check(&format!("concat({})", names.join(", ")), &data, &|row| Some(of(row).into_iter().flatten().collect::<Vec<_>>().concat()), &mut random);
        // One of several texts. `run` checks that there's only room for the longest one.
        let is_text = |part: &&Result<usize, Vec<u8>>| part.as_ref().map_or(true, |column| data[*column].ty == Type::Text);
        let last = Ok(data.len() - 1);
        let texts: Vec<_> = parts.iter().filter(is_text).chain([&last]).collect();
        let [first, second] = [(); 2].map(|_| random.pick(&texts));
        let picked = |row: usize| if data[0].values[row].is_none() { first } else { second };
        let expr = format!("CASE WHEN n0 IS NULL THEN {} ELSE {} END || '-' || (n0 IS NULL)", part(first), part(second));
        check(&expr, &data, &|row| text_of(picked(row), row).map(|text| [&text[..], b"-", data[0].values[row].is_none().to_string().as_bytes()].concat()), &mut random);
    }
}
