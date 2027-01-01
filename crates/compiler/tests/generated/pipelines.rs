//! Runs random pipelines in the slow interpreter for loops, in the one for instructions, which also
//! checks all memory accesses, and as machine code.

use backend::{Function, Kernel, Pool};
use compiler::*;
use std::{cmp::Ordering, collections::{BTreeMap, BTreeSet}, ops::Range, ptr::{null, null_mut}, sync::{LazyLock, Mutex}};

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

    fn chance(&mut self, percent: usize) -> bool {
        self.below(100) < percent
    }

    /// Between two numbers.
    fn between(&mut self, min: i64, max: i64) -> i64 {
        match self.below(4) {
            0 => self.pick(&[min, max]),
            1 => (self.below(10) as i64 - 5).clamp(min, max),
            _ => (min as i128 + self.next() as i128 % (max as i128 - min as i128 + 1)) as i64,
        }
    }
}

/// The last one is the NaN whose bits are the closest to those of negative infinity.
const FLOATS: [f64; 11] = [
    0.0, -0.0, 1.5, -1.5, f64::INFINITY, f64::NEG_INFINITY, f64::NAN, -f64::NAN, f64::MIN, f64::MIN_POSITIVE,
    f64::from_bits(0xfff0_0000_0000_0001),
];

/// Strings that are often the same in many places, or have the same length. Each one is only there once.
static TEXTS: LazyLock<(Vec<u8>, Vec<Bytes>)> = LazyLock::new(|| {
    let long = b"0123456789abcdefghijklmnopqrstuvwxyz".repeat(4);
    let mut all: Vec<Vec<u8>> = [&b""[..], b"\0", b"a", b"b", b"ab", b"exactly 12 b", b"exactly 12 c"].map(<[u8]>::to_vec).to_vec();
    for len in [13, 16, 17, 31, 32, 33, 64, 65, 100] {
        all.push(long[..len].to_vec());
        for at in [4, 11, len - 1] {
            let mut other = long[..len].to_vec();
            other[at] ^= 1;
            all.push(other);
        }
    }
    // The same first bytes, but not the same strings, and the largest ones.
    let others = [&b"\0\0"[..], b"a\0", b"abcdefg", b"abcdefgh", b"abcdefghi", b"https://example.com/a", b"https://example.com/b", b"https://example.com/a/and/more"];
    all.extend(others.map(<[u8]>::to_vec));
    all.extend([5, 8, 20].map(|len| vec![0xff; len]));
    // Whatever functions make of these is also there.
    let mut at = 0;
    while at < all.len() {
        for function in text_functions() {
            let result = function.apply_text(&all[at]);
            if !all.contains(&result) {
                all.push(result);
            }
        }
        at += 1;
    }
    let bytes = [&all.concat()[..], &[0xcd; TEXT_SLACK]].concat();
    let mut at = 0;
    let texts = all.iter().map(|text| {
        at += text.len();
        Bytes::new(&bytes[at - text.len()..at])
    });
    let texts = texts.collect();
    (bytes, texts)
});

/// The functions of text whose results are text as well.
fn text_functions() -> Vec<TextFunction> {
    vec![TextFunction::Substring(Substring::new(1, Some(14))), TextFunction::Substring(Substring::new(-20, Some(13)))]
}

/// See [`error_at`](compiler::error_at).
static ERROR: [u8; 9] = *b"\x05\0\0\0wrong";

/// The two numbers of a text.
fn numbers(text: Bytes) -> [i64; 2] {
    [text.first as i64, text.rest as i64]
}

fn text(numbers: &[i64]) -> Bytes {
    Bytes { first: numbers[0] as u64, rest: numbers[1] as u64 }
}

/// The same text in `TEXTS`, or among those that were put together from these, wherever it is now.
fn found(text: &[i64]) -> [i64; 2] {
    let bytes = unsafe { self::text(text).bytes().to_vec() };
    TEXTS.1.iter().find(|text| unsafe { text.bytes() } == bytes).map_or_else(|| numbers(Bytes::new(OTHERS.of(&bytes, bytes.len()))), |text| numbers(*text))
}

/// Bytes that stay where they are, each of them once.
struct Others(Mutex<BTreeMap<Vec<u8>, &'static [u64]>>);

static OTHERS: Others = Others(Mutex::new(BTreeMap::new()));

impl Others {
    /// This many of these bytes. More can be read after them.
    fn of(&self, bytes: &[u8], len: usize) -> &'static [u8] {
        let mut all = self.0.lock().unwrap();
        let words = all.entry(bytes.to_vec()).or_insert_with(|| {
            let padded = [bytes, &[0; TEXT_SLACK + 8]].concat();
            padded.chunks_exact(8).map(|word| u64::from_le_bytes(word.try_into().unwrap())).collect::<Vec<u64>>().leak()
        });
        unsafe { std::slice::from_raw_parts(words.as_ptr().cast(), len) }
    }
}

/// Where all texts are.
fn texts_memory() -> Vec<Range<usize>> {
    [range(&TEXTS.0)].into_iter().chain(OTHERS.0.lock().unwrap().values().map(|words| range(words))).collect()
}

/// For `string_agg`. No text has it.
const SEPARATOR: &[u8] = b"\x01";

/// All texts of a part of a group, with a separator after each of them. In the tests, their places aren't different, so they are sorted. `None` if there are none.
fn sorted_texts(part: &[i64]) -> Option<Vec<u8>> {
    let mut texts: Vec<u8> = vec![];
    texts.extend(unsafe { pieces::joined(part.as_ptr().cast::<pieces::Texts>().read(), SEPARATOR) }?);
    let mut texts: Vec<&[u8]> = texts.split(|byte| *byte == SEPARATOR[0]).collect();
    texts.sort();
    Some(texts.into_iter().flat_map(|text| [text, SEPARATOR]).flatten().copied().collect())
}

/// Groups that are complete have a single text instead of pieces.
fn with_whole_texts(mut group: Vec<i64>, layout: &Layout) -> Vec<i64> {
    for at in (0..group.len()).filter(|at| layout.fields[*at].merge == Merge::Pieces) {
        let text = sorted_texts(&group[at..]).map(|texts| found(&numbers(Bytes::new(OTHERS.of(&texts, texts.len() - SEPARATOR.len())))));
        group[at..at + 3].copy_from_slice(&text.map_or([0; 3], |[first, rest]| [first, rest, 1]));
    }
    group
}

/// The same for all texts of a group. The room for the largest and smallest ones doesn't matter, only if there is one.
fn with_found(mut group: Vec<i64>, layout: &Layout) -> Vec<i64> {
    for at in (0..group.len()).filter(|at| layout.fields[*at].merge == Merge::Pieces) {
        let piece = sorted_texts(&group[at..]).map(|texts| {
            let piece = pieces::simple_piece(null(), 0, &texts, b"");
            let bytes: Vec<u8> = piece.iter().flat_map(|word| word.to_le_bytes()).collect();
            OTHERS.of(&bytes, bytes.len()).as_ptr() as i64
        });
        group[at..at + 3].copy_from_slice(&[0, piece.unwrap_or(0), 0]);
    }
    for &at in &layout.texts {
        let text = found(&group[at..]);
        group[at..at + 2].copy_from_slice(&text);
        if layout.fields[at].merge != Merge::Same {
            group[at + 2] = group[at + 2].min(1);
        }
    }
    group
}

const OPS: [Comparison; 6] =
    [Comparison::Eq, Comparison::Ne, Comparison::Lt, Comparison::Le, Comparison::Gt, Comparison::Ge];

const TYPES: [Type; 7] =
    [Type::Int32, Type::Int32, Type::Int64, Type::Int64, Type::Date, Type::Timestamp, Type::Decimal { digits: 18, scale: 4 }];

/// The name of columns with floats that have few digits, so that their sum is the same in any order.
const EXACT: &str = "exact";

fn float_column(i: usize, random: &mut Random) -> (String, Column) {
    let ty = random.pick(&[Type::Float32, Type::Float64]);
    let is_exact = random.chance(60);
    let (name, any) = (if is_exact { format!("{EXACT}{i}") } else { format!("f{i}") }, Column::any(ty, random.chance(50)));
    let order = |float: f64| float_order(converted(float.to_bits() as i64, Type::Float64, ty).unwrap(), ty.stored());
    let few = Bounds { min: order(-1000.0), max: order(1000.0), ..any.bounds };
    (name, if is_exact && random.chance(50) { Column::new(ty, few) } else { any })
}

fn schema(random: &mut Random) -> Schema {
    let (booleans, floats) = (random.pick(&[5, 5, 5, 80]), random.pick(&[0, 0, 30, 60]));
    let columns = (0..1 + random.below(6)).map(|i| {
        if random.chance(floats) {
            return float_column(i, random);
        }
        let ty = if random.chance(booleans) { Type::Boolean } else { random.pick(&TYPES) };
        let limits = ty.limits();
        // With small numbers, sums and products certainly fit, and rows share groups.
        let ranges = [(-5, 5), (-5, 5), (0, 9), (-50_000, 50_000), (0, 3_000_000_000), (-1 << 40, 1 << 40), (i64::MIN, i64::MAX), (i32::MIN as i64 + 7, i32::MAX as i64 - 7)];
        let (min, max) = random.pick(&ranges);
        // Other dates and timestamps can fail in conditions that run first.
        let limits = match ty {
            Type::Date => Bounds::new(-200_000 * 365, 200_000 * 365),
            Type::Timestamp => Bounds::new(-200_000 * 365 * DAY, 200_000 * 365 * DAY),
            _ => limits,
        };
        let (min, max) = (min.clamp(limits.min, limits.max), max.clamp(limits.min, limits.max));
        (format!("c{i}"), Column::new(ty, Bounds { min, max, nullable: random.chance(50) }))
    });
    let (names, columns): (Vec<String>, Vec<Column>) = columns.unzip();
    Schema::new(names, Facts { most_rows: random.pick(&[1000, 1 << 31, 1 << 33]), estimated_rows: Estimate(random.pick(&[0, 1000, 1 << 33])), columns })
}

/// Replaces some of the columns.
fn with_types(mut schema: Schema, types: &[Type], random: &mut Random) -> Schema {
    for column in &mut schema.facts.columns {
        if column.ty == Type::Int64 && random.chance(50) {
            *column = Column::any(random.pick(types), column.bounds.nullable);
        }
    }
    schema
}

/// The type of an aggregate. What `array_agg` returns is text until it's cast.
fn type_of_result(aggregate: &Aggregate) -> Type {
    match aggregate {
        Aggregate::Concat(of) if matches!(of.text.kind, ExprKind::OfRow { .. }) => Type::List(&Type::Int32),
        _ => aggregate.ty(),
    }
}

/// Makes random expressions over some columns.
struct Expressions<'a> {
    random: &'a mut Random,
    columns: Vec<Expr>,
    floats: Vec<Expr>,
    /// The ones that can be added in any order.
    exact: Vec<Expr>,
    texts: Vec<Expr>,
    /// These are only stored like text. Functions of text don't get them, because their bytes can be anything.
    lists: Vec<Expr>,
    /// Whether numbers can come from text. In groups, that would need a table.
    parses: bool,
    /// Numbers that were used before. They are used again, also where a failure matters in other rows.
    earlier: Vec<Expr>,
    /// Whether these are about groups.
    are_groups: bool,
}

impl Expressions<'_> {
    fn new<'a>(random: &'a mut Random, types: impl Iterator<Item = Type>) -> Expressions<'a> {
        let all = types.enumerate().map(|(number, ty)| Expr::column(number, ty));
        let (lists, others): (Vec<Expr>, Vec<Expr>) = all.partition(|column| matches!(column.ty, Type::List(_)));
        let lists = lists.into_iter().map(|list| Expr { ty: Type::Text, ..list }).collect();
        let (texts, others): (Vec<Expr>, Vec<Expr>) = others.into_iter().partition(|column| column.ty == Type::Text);
        let (floats, mut columns): (Vec<Expr>, Vec<Expr>) = others.into_iter().partition(|column| column.ty.is_float());
        if columns.is_empty() {
            columns.push(Expr::constant(1, Type::Int32));
        }
        Expressions { random, columns, floats, exact: vec![], texts, lists, parses: false, earlier: vec![], are_groups: false }
    }

    fn over_table<'a>(random: &'a mut Random, schema: &Schema) -> Expressions<'a> {
        let is_exact = |(i, name): (usize, &String)| name.starts_with(EXACT).then(|| Expr::column(i, schema.facts.columns[i].ty));
        let exact = schema.names.iter().enumerate().filter_map(is_exact).collect();
        Expressions { exact, parses: true, ..Expressions::new(random, schema.facts.columns.iter().map(|column| column.ty)) }
    }

    fn constant(&mut self) -> Expr {
        let value = match self.random.below(6) {
            0 => self.random.next() as i64 >> self.random.below(64),
            1 => self.random.pick(&[i64::MIN, i32::MIN as i64, i32::MIN as i64 - 1, i32::MAX as i64, i32::MAX as i64 + 1, i64::MAX]),
            _ => self.random.below(12) as i64 - 4,
        };
        Expr::constant(value, Type::Int64)
    }

    fn number(&mut self, depth: usize) -> Expr {
        if !self.earlier.is_empty() && self.random.chance(20) {
            return self.random.pick(&self.earlier);
        }
        let number = self.new_number(depth);
        self.earlier.push(number.clone());
        number
    }

    /// Pipelines only see plain numbers, so this can mix types in ways that SQL doesn't allow.
    fn new_number(&mut self, depth: usize) -> Expr {
        if depth == 0 || self.random.chance(40) {
            return if self.random.chance(85) { self.random.pick(&self.columns) } else { self.constant() };
        }
        let ty = self.random.pick(&TYPES);
        if self.parses && !self.texts.is_empty() && self.random.chance(15) {
            let text = self.text(1);
            return if self.random.chance(30) { Expr::parsed_or_null(text, ty) } else { Expr::parsed(text, ty) };
        }
        if self.random.chance(15) {
            return self.number(depth - 1).cast(ty);
        }
        if self.random.chance(10) {
            let condition = self.condition(depth - 1);
            let mut value = |ty| if self.random.chance(10) { Expr::null(ty) } else { self.number(depth - 1) };
            // It isn't a condition, even if the first value is one.
            return Expr { ty, ..Expr::case(condition, value(ty), value(ty)) };
        }
        if self.random.chance(8) {
            return self.one_of_constants(ty, depth);
        }
        if self.random.chance(8) {
            // It has the type of the first one, and booleans are never anything but 0 and 1.
            let as_number = |value: Expr| if value.ty == Type::Boolean { value.cast(Type::Int64) } else { value };
            let [left, right] = [self.number(depth - 1), self.number(depth - 1)].map(as_number);
            return Expr { ty, ..Expr::extreme(self.random.chance(50), left, right) };
        }
        // Floats don't become timestamps.
        if !self.floats.is_empty() && ty != Type::Timestamp && self.random.chance(15) {
            return self.float(depth - 1).convert(ty);
        }
        if self.random.chance(15) {
            // These need a divisor that is larger than 0.
            let other = 1 + (self.random.next() >> (1 + self.random.below(63))) as i64;
            let divisor = self.random.pick(&[1, 7, 60, 64, 1000, DAY / 24, DAY, other]);
            let op = self.random.pick(&[Arithmetic::Floor, Arithmetic::Modulo]);
            return Expr::arithmetic(op, self.number(depth - 1), Expr::constant(divisor, Type::Int64), ty);
        }
        if self.random.chance(15) {
            return self.of_date(depth - 1);
        }
        if self.random.chance(10) {
            return self.in_zone(depth - 1);
        }
        if self.random.chance(10) {
            // It has the type of the number, unless that's larger than the type can have.
            let value = self.number(depth - 1);
            return if value.ty == Type::Boolean { value } else { value.abs() };
        }
        if self.random.chance(15) {
            return self.of_bits(depth - 1);
        }
        let op = self.random.pick(&[Arithmetic::Add, Arithmetic::Subtract, Arithmetic::Multiply, Arithmetic::Multiply, Arithmetic::Divide, Arithmetic::Remainder]);
        let [left, right] = [self.number(depth - 1), self.number(depth - 1)];
        Expr::arithmetic(op, left, right, ty)
    }

    /// Something with the bits of whole numbers. Moving them mostly goes by a small number, because others leave nothing.
    fn of_bits(&mut self, depth: usize) -> Expr {
        let as_number = |value: Expr| if value.ty == Type::Boolean { value.cast(Type::Int64) } else { value };
        let left = as_number(self.number(depth));
        let op = self.random.pick(&[Arithmetic::And, Arithmetic::Or, Arithmetic::Xor, Arithmetic::ShiftLeft, Arithmetic::ShiftRight]);
        if self.random.chance(20) {
            return left.count_bits();
        }
        if self.random.chance(10) {
            return left.cast(Type::Int64).random(self.random.next() as i64);
        }
        let right = as_number(self.number(depth));
        let is_shift = matches!(op, Arithmetic::ShiftLeft | Arithmetic::ShiftRight);
        let most = self.random.pick(&[5, 32, 64, 70]);
        let right = if is_shift && self.random.chance(80) { Expr::arithmetic(Arithmetic::Modulo, right, Expr::constant(most, Type::Int64), Type::Int64) } else { right };
        // The result always fits, but only if the value does, and some of the others just say that they have a type.
        let has_type = !matches!(left.kind, ExprKind::Case { .. } | ExprKind::Extreme { .. });
        let ty = if op == Arithmetic::ShiftRight && has_type { left.ty } else { Type::Int64 };
        Expr::arithmetic(op, left, right, ty)
    }

    /// A `CASE` that only compares a number with constants, which can become a lookup. Some have a case for each number that's possible.
    fn one_of_constants(&mut self, ty: Type, depth: usize) -> Expr {
        let count = 1 + self.random.below(9) as i64;
        let number = self.number(depth - 1);
        let number = if self.random.chance(60) { Expr::arithmetic(Arithmetic::Modulo, number, Expr::constant(count, Type::Int64), Type::Int64) } else { number };
        let first = self.random.pick(&[0, 0, 0, 1, -3]);
        let mut result = || Expr::constant(if self.random.chance(50) { self.random.below(100) as i64 } else { self.random.next() as i32 as i64 }, ty);
        let results: Vec<Expr> = (0..=count).map(|_| result()).collect();
        let otherwise = if self.random.chance(50) { Expr::null(ty) } else { results[count as usize].clone() };
        let step = self.random.pick(&[1, 1, 1, 3, 1000]);
        let case = (0..count).rev().fold(otherwise, |rest, i| {
            let is_this = Expr::compare(Comparison::Eq, number.clone(), Expr::constant(first + i * step, number.ty));
            Expr::case(is_this, results[i as usize].clone(), rest)
        });
        Expr { ty, ..case }
    }

    fn in_zone(&mut self, depth: usize) -> Expr {
        const HOUR: i64 = DAY / 24;
        let zone = Zone::named(self.random.pick(&["Europe/Warsaw", "America/New_York", "Asia/Kathmandu", "Africa/Casablanca", "Pacific/Apia", "UTC"])).unwrap();
        let units = self.random.pick(&[1, 1, 1000]);
        let kind = self.random.pick(&[ZoneKind::ToLocal, ZoneKind::ToUtc, ZoneKind::Offset, ZoneKind::StartOf(HOUR * units), ZoneKind::StartOf(HOUR / 60 * units)]);
        // Mostly around now, where there are some changes, or none.
        let mut time = self.number(depth);
        if self.random.chance(60) {
            let days = self.random.pick(&[1, 100, 1000, 20_000]);
            time = Expr::arithmetic(Arithmetic::Modulo, time, Expr::constant(days * DAY * units, Type::Int64), Type::Int64);
            time = Expr::arithmetic(Arithmetic::Add, time, Expr::constant(self.random.below(20_000) as i64 * DAY * units, Type::Int64), Type::Int64);
        }
        Expr::in_zone(ZoneFunction { zone, kind, units }, time, self.random.pick(&[Type::Timestamp, Type::Int64]))
    }

    fn of_date(&mut self, depth: usize) -> Expr {
        use DateFunction::*;
        let mut value = self.number(depth).cast(Type::Date);
        if self.random.chance(20) {
            // Just beyond all dates, as when looking for the closest Thursday.
            value = Expr::arithmetic(Arithmetic::Add, value, Expr::constant(self.random.below(7) as i64 - 3, Type::Int64), Type::Int64);
            return Expr::of_date(DayOfYear, value);
        }
        let any = self.random.next() as i32 >> self.random.below(32);
        let months = AddMonths(self.random.pick(&[0, 1, -1, 12, -13, 4799, 4800, any]));
        Expr::of_date(self.random.pick(&[Year, Month, Day, DayOfYear, StartOfYear, StartOfQuarter, StartOfMonth, Months, FromMonths, months, months]), value)
    }

    fn float(&mut self, depth: usize) -> Expr {
        let ty = self.random.pick(&[Type::Float32, Type::Float64]);
        self.float_of(ty, depth)
    }

    fn float_of(&mut self, ty: Type, depth: usize) -> Expr {
        let columns: Vec<Expr> = self.floats.iter().filter(|column| column.ty == ty).cloned().collect();
        let other = if ty == Type::Float32 { Type::Float64 } else { Type::Float32 };
        match self.random.below(10) {
            0 => Expr::constant(random_float(self.random, ty), ty),
            1..4 if depth > 0 => {
                let ops = [Arithmetic::Add, Arithmetic::Subtract, Arithmetic::Multiply, Arithmetic::Divide, Arithmetic::Remainder, Arithmetic::Power, Arithmetic::Angle];
                let [left, right] = [self.float_of(ty, depth - 1), self.float_of(ty, depth - 1)];
                Expr::float_arithmetic(self.random.pick(&ops), left, right)
            }
            4 if depth > 0 && self.parses && !self.texts.is_empty() => Expr::parsed(self.text(1), ty),
            4 if depth > 0 => self.float_of(other, depth - 1).convert(ty),
            5 if depth > 0 => self.number(depth - 1).convert(ty),
            6 if depth > 0 => {
                let [then, otherwise] = [self.float_of(ty, depth - 1), if self.random.chance(20) { Expr::null(ty) } else { self.float_of(ty, depth - 1) }];
                Expr::case(self.condition(depth - 1), then, otherwise)
            }
            8 if depth > 0 && self.random.chance(50) => {
                let [left, right] = [self.float_of(ty, depth - 1), self.float_of(ty, depth - 1)];
                Expr::extreme(self.random.chance(50), left, right)
            }
            7 if depth > 0 => {
                let functions = [
                    FloatFunction::Abs, FloatFunction::Floor, FloatFunction::Ceil, FloatFunction::Truncate, FloatFunction::Round(0), FloatFunction::Round(2), FloatFunction::Round(-1), FloatFunction::Round(30), FloatFunction::SquareRoot,
                    FloatFunction::Exponential, FloatFunction::Logarithm, FloatFunction::Logarithm2, FloatFunction::Logarithm10, FloatFunction::CubeRoot,
                    FloatFunction::Trigonometric(self.random.pick(&Trigonometric::ALL)),
                ];
                Expr::of_float(self.random.pick(&functions), self.float_of(ty, depth - 1))
            }
            _ if columns.is_empty() => self.random.pick(&self.columns).convert(ty),
            _ => self.random.pick(&columns),
        }
    }

    /// Sums of these don't have to be rounded, whether they are of 32 or 64 bits.
    fn exact_float(&mut self) -> Expr {
        let value = self.random.pick(&self.exact);
        let same_type: Vec<Expr> = self.exact.iter().filter(|column| column.ty == value.ty).cloned().collect();
        let other = self.random.pick(&same_type);
        let value = match self.random.below(3) {
            0 => Expr::float_arithmetic(self.random.pick(&[Arithmetic::Add, Arithmetic::Subtract, Arithmetic::Multiply]), value, other),
            _ => value,
        };
        if value.ty == Type::Float32 { value.convert(Type::Float64) } else { value }
    }

    fn text(&mut self, depth: usize) -> Expr {
        match self.random.below(8) {
            0 => Expr::of_text(self.random.pick(&text_functions()), self.random.pick(&self.texts)),
            1 if depth > 0 => Expr::of_text(self.random.pick(&text_functions()), self.text(depth - 1)),
            2 if depth > 0 => {
                let [then, otherwise] = [self.text(depth - 1), if self.random.chance(20) { Expr::null(Type::Text) } else { self.text(depth - 1) }];
                Expr::case(self.condition(0), then, otherwise)
            }
            3 if depth > 0 => {
                let text = self.random.pick(&TEXTS.1);
                Expr::text(unsafe { text.bytes() })
            }
            _ => self.random.pick(&self.texts),
        }
    }

    fn condition(&mut self, depth: usize) -> Expr {
        match self.random.below(if depth == 0 { 6 } else { 11 }) {
            10 => {
                let [condition, then] = [self.condition(depth - 1), self.condition(depth - 1)];
                let otherwise = if self.random.chance(20) { Expr::null(Type::Boolean) } else { self.condition(depth - 1) };
                Expr::case(condition, then, otherwise)
            }
            _ if !self.floats.is_empty() && self.random.chance(20) => {
                let left = self.float(1);
                let mut right = if self.random.chance(60) { Expr::constant(random_float(self.random, left.ty), left.ty) } else { self.float_of(left.ty, 1) };
                right = right.float_order();
                if let ExprKind::Constant(order) = &mut right.kind {
                    // The last number that's smaller can also be before or after all floats.
                    *order += self.random.pick(&[0, 0, -1, 1]);
                }
                Expr::compare(self.random.pick(&OPS), left.float_order(), right)
            }
            _ if !self.texts.is_empty() && self.random.chance(20) => {
                let text = self.text(2);
                if self.random.chance(30) {
                    return text.is_null();
                }
                if self.random.chance(30) {
                    return Expr::compare_texts(self.random.pick(&OPS), text, self.text(1));
                }
                let like = TextFunction::Like(Pattern::new("a%", None, false).into());
                let functions = [TextFunction::Equals([].into()), TextFunction::Length, TextFunction::Characters, like, TextFunction::Hash];
                let function = self.random.pick(&functions);
                let constant = Expr::constant(self.random.below(2) as i64, function.ty());
                Expr::compare(self.random.pick(&OPS), Expr::of_text(function, text), constant)
            }
            0 => self.number(1).is_null(),
            1 => {
                let mut list: Vec<i64> = (0..self.random.below(9)).map(|_| self.random.below(14) as i64 - 4).collect();
                list.extend(self.random.chance(10).then_some(i64::MAX));
                // Enough for a lookup, with others that are far away.
                if self.random.chance(30) {
                    let shift = self.random.below(64);
                    list.extend((0..self.random.below(40)).map(|_| self.random.next() as i64 >> shift));
                }
                list.sort();
                list.dedup();
                Expr::boolean(ExprKind::In { value: Box::new(self.number(1)), list: list.into() })
            }
            2 if self.columns.iter().any(|c| c.ty == Type::Boolean) => {
                let columns: Vec<Expr> = self.columns.iter().filter(|c| c.ty == Type::Boolean).cloned().collect();
                self.random.pick(&columns)
            }
            3 => {
                let [left, right] = [self.number(1), self.number(1)];
                Expr::compare(self.random.pick(&OPS), left, right)
            }
            2 | 4 | 5 => {
                let (value, constant) = (self.number(1), self.constant());
                let [left, right] = if self.random.chance(50) { [value, constant] } else { [constant, value] };
                Expr::compare(self.random.pick(&OPS), left, right)
            }
            6 => self.condition(depth - 1).negated(),
            7 => {
                let [left, right] = [self.condition(depth - 1), self.condition(depth - 1)];
                Expr::compare(self.random.pick(&OPS), left, right)
            }
            8 => self.condition(depth - 1).or(self.condition(depth - 1)),
            _ => self.condition(depth - 1).and(self.condition(depth - 1)),
        }
    }

    /// Mostly a number.
    fn any(&mut self, depth: usize) -> Expr {
        match self.random.below(100) {
            0..15 => self.condition(depth),
            15..40 if !self.floats.is_empty() => self.float(depth),
            _ => self.number(depth),
        }
    }

    /// Something for the result, or to sort by.
    fn output(&mut self) -> Expr {
        if !self.texts.is_empty() && self.random.chance(20) {
            return self.text(2);
        }
        let columns = [&self.columns[..], &self.floats, &self.texts, &self.lists].concat();
        if self.random.chance(60) { self.random.pick(&columns) } else { self.any(2) }
    }

    fn aggregate(&mut self) -> Aggregate {
        if !self.texts.is_empty() && self.random.chance(30) {
            let text = self.text(2);
            return self.random.pick(&[Aggregate::Min, Aggregate::Max, Aggregate::Count])(text);
        }
        match self.random.below(12) {
            11 => Aggregate::Bits { of: self.number(1), is_xor: self.random.chance(50) },
            10 => {
                // The result doesn't depend on the order in which they are multiplied.
                let [one, other] = [1.0f64, -1.0].map(|number| Expr::constant(number.to_bits() as i64, Type::Float64));
                Aggregate::Product(Expr::case(self.condition(1), one, if self.random.chance(20) { Expr::null(Type::Float64) } else { other }))
            }
            9 => {
                let [x, y] = [(); 2].map(|()| if !self.exact.is_empty() && self.random.chance(50) { self.exact_float() } else { self.number(1).convert(Type::Float64) });
                let of = [(&x, &y), (&y, &x)].map(|(value, other)| Expr::case_if_needed(other.clone().is_present(), value.clone(), Expr::null(Type::Float64)));
                let kinds = [OfPairs::Correlation, OfPairs::Slope, OfPairs::Intercept, OfPairs::Determination, OfPairs::Products(0), OfPairs::Products(1), OfPairs::Covariance { of_sample: false }, OfPairs::Covariance { of_sample: true }];
                Aggregate::Pairs { of: Box::new(of), kind: self.random.pick(&kinds) }
            }
            0 | 1 => Aggregate::CountRows,
            2 => Aggregate::Count(self.any(2)),
            _ if !self.exact.is_empty() && self.random.chance(30) => {
                let value = self.exact_float();
                if self.random.chance(50) { Aggregate::Sum(value) } else { Aggregate::Average(value) }
            }
            3 => Aggregate::Min(self.any(1)),
            4 => Aggregate::Max(self.any(1)),
            5 => Aggregate::Average(self.number(1)),
            6 if self.random.chance(40) => {
                let of_sample = self.random.chance(50);
                let kind = match self.random.below(4) {
                    0 => Spread::Skewness,
                    1 => Spread::Kurtosis { of_sample },
                    _ => Spread::Variance { of_sample, is_root: self.random.chance(50) },
                };
                Aggregate::Spread { of: self.number(1), kind }
            }
            _ => Aggregate::Sum(if self.random.chance(15) { self.condition(2) } else { self.number(2) }),
        }
    }

    /// Several of these can be about the same row.
    fn best_row(&mut self) -> Aggregate {
        let value = self.output();
        let is_simple = self.random.chance(40);
        let keys = if is_simple { 0 } else { 1 + self.random.below(2) };
        let mut order: Vec<SortKey> = (0..keys).map(|_| SortKey { expr: self.output(), descending: self.random.chance(50), nulls_first: self.random.chance(30) }).collect();
        if self.are_groups {
            // All of them have the same place, and they come in any order.
            order.extend([&self.columns[..], &self.floats, &self.texts, &self.lists].concat().into_iter().map(|expr| SortKey { expr, descending: false, nulls_first: false }));
        }
        order.push(SortKey { expr: Expr::place(), descending: self.random.chance(30), nulls_first: false });
        let when = if self.random.chance(30) { Some(self.condition(1).as_filter()) } else { None };
        Aggregate::Best(Box::new(BestRow { value, order, when }))
    }

    /// Sometimes only of distinct values.
    fn any_aggregate(&mut self) -> Aggregate {
        if !self.texts.is_empty() && self.random.chance(20) {
            let mut text = if self.random.chance(20) { self.number(1) } else { self.text(1) };
            // What `array_agg` collects.
            if !text.ty.is_text() || self.random.chance(30) {
                text = Expr::of_row(RowFunction::List { of: text.ty, kind: lists::ListRow::Item }, vec![text]);
            }
            return Aggregate::Concat(Box::new(TextOfRows { text, separator: ConstantText::new(SEPARATOR), is_distinct: false, needed: None, is_of_join: false, order: vec![] }));
        }
        if self.random.chance(15) {
            return self.best_row();
        }
        let aggregate = self.aggregate();
        let can_be_distinct = matches!(aggregate, Aggregate::Count(_) | Aggregate::Sum(_) | Aggregate::Average(_) | Aggregate::Spread { .. });
        if can_be_distinct && self.random.chance(25) { Aggregate::Distinct(Box::new(aggregate)) } else { aggregate }
    }
}

/// The bits of a float, and in a third of the cases of an unusual one.
fn random_float(random: &mut Random, ty: Type) -> i64 {
    if random.chance(33) {
        return exact_float(random, ty);
    }
    let float = random.pick(&FLOATS);
    match (ty, random.chance(50)) {
        (Type::Float32, true) => (float as f32).to_bits() as i32 as i64,
        (Type::Float32, false) => random.next() as i32 as i64,
        (_, true) => float.to_bits() as i64,
        (_, false) => random.next() as i64,
    }
}

/// One of a few small ones.
fn exact_float(random: &mut Random, ty: Type) -> i64 {
    let quarters = if random.chance(50) { random.below(8) as i64 - 4 } else { random.below(8001) as i64 - 4000 };
    converted((quarters as f64 / 4.0).to_bits() as i64, Type::Float64, ty).unwrap()
}

fn plan(random: &mut Random, schema: &Schema, grouped: bool) -> Plan {
    let mut table = Expressions::over_table(random, schema);
    let mut aggregates = vec![];
    for _ in 0..table.random.below(6) + !grouped as usize {
        let aggregate = if grouped { table.any_aggregate() } else { table.aggregate() };
        if !aggregates.contains(&aggregate) {
            aggregates.push(aggregate);
        }
    }
    let mut keys: Vec<Expr> = vec![];
    for _ in 0..if grouped { 1 + table.random.below(3) } else { 0 } {
        let columns = [&table.columns[..], &table.floats].concat();
        let key = match table.random.below(5) {
            0 | 1 if !table.texts.is_empty() => table.text(2),
            0..3 => table.random.pick(&columns),
            _ => table.any(2),
        };
        if !keys.contains(&key) {
            keys.push(key);
        }
    }
    let input = Box::new(scan(&mut table, schema));
    let sets: Vec<KeySet> = if grouped && random.chance(40) { (0..1 + random.below(4)).map(|_| (0..keys.len()).filter(|_| random.chance(50)).collect()).collect() } else { vec![] };
    let missing = (!sets.is_empty()).then_some(Type::Int32);
    let types: Vec<Type> = keys.iter().map(|k| k.ty).chain(missing).chain(aggregates.iter().map(type_of_result)).collect();
    let mut plan = Plan::Aggregate { input, keys, sets, aggregates };
    let mut groups = Expressions { are_groups: true, ..Expressions::new(random, types.into_iter()) };
    if groups.random.chance(50) {
        plan = Plan::Filter { input: Box::new(plan), predicate: groups.condition(2) };
    }
    // Sometimes, the groups are grouped again, or all of them become a single one.
    if grouped && groups.random.chance(30) {
        let keys: Vec<Expr> = (0..groups.random.below(3)).map(|_| groups.output()).collect();
        let aggregates: Vec<Aggregate> = (0..groups.random.below(4) + keys.is_empty() as usize).map(|_| groups.any_aggregate()).collect();
        let types: Vec<Type> = keys.iter().map(|k| k.ty).chain(aggregates.iter().map(type_of_result)).collect();
        plan = Plan::Aggregate { input: Box::new(plan), keys, sets: vec![], aggregates };
        groups = Expressions::new(groups.random, types.into_iter());
    }
    ending(&mut groups, plan)
}

/// The pipelines of a plan, and what its table is like. In some cases, the plan is about the rows of several tables, and this is one of them.
fn pipelines(random: &mut Random, plan: &Plan, schema: &Schema, hashing: Hashing) -> Result<(Pipelines, Schema)> {
    if random.chance(60) {
        return Ok((Pipelines::new(plan, hashing)?, schema.clone()));
    }
    let (sides, mut schemas): (Vec<Side>, Vec<Schema>) = (0..1 + random.below(3)).map(|_| side(random, schema)).unzip();
    let number = random.below(sides.len());
    Ok((Pipelines::over_sides(plan, &sides, hashing)?.swap_remove(number), schemas.swap_remove(number)))
}

/// A table where the columns of a query are other columns, constants, or calculated.
fn side(random: &mut Random, query: &Schema) -> (Side, Schema) {
    let mut own = with_types(schema(random), &[Type::Text], random);
    let columns = query.names.iter().zip(&query.facts.columns).map(|(name, column)| {
        let Column { ty, bounds: Bounds { min, max, .. } } = *column;
        let mut table = Expressions::over_table(random, &own);
        let value = match table.random.below(10) {
            0 => Some(Expr::null(ty)),
            1 if ty.is_float() => Some(Expr::constant(exact_float(table.random, ty), ty)),
            1 if ty == Type::Text => {
                let text = table.random.pick(&TEXTS.1);
                Some(Expr::text(unsafe { text.bytes() }))
            }
            1 => Some(Expr::constant(table.random.below(2) as i64, ty)),
            2..5 if ty == Type::Text && !table.texts.is_empty() => Some(table.text(1)),
            2..5 if ty == Type::Boolean => Some(table.condition(1)),
            // Others could be too far away for functions of dates.
            2..5 if matches!(ty, Type::Int32 | Type::Int64 | Type::Decimal { .. }) => Some(table.number(1).cast(ty)),
            _ => None,
        };
        value.unwrap_or_else(|| {
            let (nullable, middle) = (random.chance(50), min / 2 + max / 2);
            let ranges = [(min, max), (min, middle), (middle, max), (min, min)];
            // The test data goes by the name of a column with floats, and not by its bounds.
            let (min, max) = if ty.is_float() { ranges[0] } else { random.pick(&ranges) };
            own.names.push(name.clone());
            own.facts.columns.push(Column::new(ty, Bounds { min, max, nullable }));
            Expr::column(own.names.len() - 1, ty)
        })
    });
    let columns = columns.collect();
    let filter = random.chance(50).then(|| Expressions::over_table(random, &own).condition(2));
    (Side { origin: Origin::Table(0), facts: own.facts.clone(), filter, columns }, own)
}

/// The table, usually with a filter.
fn scan(table: &mut Expressions, schema: &Schema) -> Plan {
    let input = Plan::Scan { origin: Origin::Table(0), facts: schema.facts.clone() };
    if table.random.chance(20) {
        return input;
    }
    Plan::Filter { input: Box::new(input), predicate: table.condition(3) }
}

/// Adds the rest of a query, which often sorts the rows.
fn ending(input: &mut Expressions, mut plan: Plan) -> Plan {
    if input.random.chance(75) {
        let count = 1 + input.random.below(4);
        let key = |_| SortKey { expr: input.output(), descending: input.random.chance(50), nulls_first: input.random.chance(50) };
        plan = Plan::Sort { input: Box::new(plan), keys: (0..count).map(key).collect(), first_of_each: None };
    }
    if input.random.chance(50) {
        // Looking for the best rows happens in loops that don't know the place of each row.
        let rows = (!input.columns.contains(&Expr::place())).then_some(10);
        plan = Plan::Limit { input: Box::new(plan), offset: 0, rows };
    }
    let outputs = 1 + input.random.below(6);
    Plan::Project { input: Box::new(plan), columns: (0..outputs).map(|_| input.output()).collect() }
}

/// A column the way generated code sees it, starting at an odd address.
struct Data {
    /// Texts are the ones in `TEXTS`.
    rows: Vec<Option<[i64; 2]>>,
    values: Vec<u8>,
    valid: Vec<u8>,
    /// A copy of the text in each row, which goes away after the batch.
    texts: Vec<u8>,
}

impl Data {
    fn new(rows: Vec<Option<[i64; 2]>>, column: &PipelineColumn, random: &mut Random) -> Data {
        let (ty, is_parsed) = (column.ty, matches!(column.function, Some(TextFunction::Parse { .. })));
        let is_text = ty == ColumnType::Text && !is_parsed;
        // Nothing may depend on what's in place of nulls or after the end.
        let mut values = vec![0xab];
        let (mut texts, mut at) = (vec![], 0);
        if is_text {
            rows.iter().flatten().for_each(|row| texts.extend(unsafe { text(row).bytes().to_vec() }));
            texts.extend([0xab; TEXT_SLACK]);
        }
        for i in 0..rows.len().next_multiple_of(ROWS_PER_STEP) {
            let mut any = || random.next() as i64 >> random.below(64);
            let any = [any(), any()];
            let mut value = rows.get(i).copied().flatten().unwrap_or(any);
            if is_text && rows.get(i).is_some_and(|row| row.is_some()) {
                let len = text(&value).len();
                value = numbers(Bytes::new(&texts[at..at + len]));
                at += len;
            }
            values.extend(&value.map(i64::to_le_bytes).concat()[..ty.width()]);
        }
        let mut valid: Vec<u8> = (0..rows.len().div_ceil(64) * 8).map(|_| random.next() as u8).collect();
        for (i, row) in rows.iter().enumerate() {
            valid[i / 8] = valid[i / 8] & !(1 << (i % 8)) | (row.is_some() as u8) << (i % 8);
        }
        Data { rows, values, valid, texts }
    }
}

/// What the function of a column is about. That can be the result of another function, which is a column as well.
fn argument(columns: &[PipelineColumn], texts: &[Vec<Bytes>], c: &PipelineColumn, row: usize) -> Vec<u8> {
    let Some(of) = c.of else { return unsafe { texts[c.number][row].bytes() }.to_vec() };
    columns[of].function.as_ref().unwrap().apply_text(&argument(columns, texts, &columns[of], row))
}

/// A batch of random rows for some columns.
struct Batch {
    data: Vec<Data>,
    columns: Vec<ColumnBatch>,
    rows: usize,
    /// If rows were filtered out before, the numbers that the others had.
    left: Vec<u32>,
}

impl Batch {
    fn new(columns: &[PipelineColumn], schema: &Schema, nulls: bool, random: &mut Random) -> Batch {
        let rows = random.below(40);
        // Functions of a column are null in the same rows.
        let is_null: Vec<Vec<bool>> = schema.facts.columns.iter().map(|column| {
            let percent = if nulls && column.bounds.nullable { random.pick(&[0, 10, 90, 100]) } else { 0 };
            (0..rows).map(|_| random.below(100) < percent).collect()
        }).collect();
        let few = 1 + random.below(TEXTS.1.len());
        let texts: Vec<Vec<Bytes>> = schema.facts.columns.iter().map(|_| (0..rows).map(|_| random.pick(&TEXTS.1[..few])).collect()).collect();
        let errors = random.pick(&[0, 0, 0, 5]);
        let column = |c: &PipelineColumn| {
            let column = &schema.facts.columns[c.number];
            let value = |row: usize, random: &mut Random| match (&c.function, column.ty) {
                _ if let Some((op, sides)) = c.comparison => {
                    let [left, right] = sides.map(|side| {
                        let (side, text) = (&columns[side], argument(columns, &texts, &columns[side], row));
                        side.function.as_ref().map_or(text.clone(), |function| function.apply_text(&text))
                    });
                    [op.holds(left.cmp(&right) as i64, 0) as i64, 0]
                }
                (Some(function), _) if function.ty() == Type::Text => {
                    let result = function.apply_text(&argument(columns, &texts, c, row));
                    numbers(*TEXTS.1.iter().find(|text| unsafe { text.bytes() } == result).unwrap())
                }
                // Hardly any of the texts stands for a value, so this uses others. They only have to be the same wherever they are needed.
                (Some(TextFunction::Parse { .. }), _) if random.chance(errors) => [0, ERROR.as_ptr() as i64],
                (Some(TextFunction::Parse { ty, .. }), _) => {
                    let Bounds { min, max, .. } = ty.limits();
                    [random.between(min, max), 0]
                }
                (Some(function), _) => [function.apply(&argument(columns, &texts, c, row)), 0],
                (_, Type::Text) => numbers(texts[c.number][row]),
                (_, Type::Float32 | Type::Float64) if !schema.names[c.number].starts_with(EXACT) => [random_float(random, column.ty), 0],
                (_, Type::Float32 | Type::Float64) if (column.bounds.min, column.bounds.max) == Column::widest(column.ty) && random.chance(2) => {
                    let float = random.pick(&[f64::INFINITY, f64::NEG_INFINITY, f64::NAN, -f64::NAN]);
                    [converted(float.to_bits() as i64, Type::Float64, column.ty).unwrap(), 0]
                }
                (_, Type::Float32 | Type::Float64) => [exact_float(random, column.ty), 0],
                _ => [random.between(column.bounds.min, column.bounds.max), 0],
            };
            // Comparisons are null where one of the sides is.
            let sides = c.comparison.map_or(vec![c.number], |(_, sides)| sides.map(|side| columns[side].number).to_vec());
            let is_null = (0..rows).map(|row| sides.iter().any(|side| is_null[*side][row]));
            let rows = is_null.enumerate().map(|(row, is_null)| (!is_null).then(|| value(row, random)));
            Data::new(rows.collect(), c, random)
        };
        Batch::of(columns.iter().map(column).collect(), rows)
    }

    fn of(data: Vec<Data>, rows: usize) -> Batch {
        let columns = data.iter().map(|d| ColumnBatch { values: d.values[1..].as_ptr(), valid: d.valid.as_ptr() }).collect();
        Batch { data, columns, rows, left: vec![] }
    }

    /// Only these rows.
    fn some(&self, rows: &[u32], columns: &[PipelineColumn], random: &mut Random) -> Batch {
        let data = self.data.iter().zip(columns).map(|(data, c)| Data::new(rows.iter().map(|row| data.rows[*row as usize]).collect(), c, random));
        Batch::of(data.collect(), rows.len())
    }

    /// Runs the filters on their own. Returns the rows that are left, or what went wrong.
    fn filtered(&self, pipelines: &Pipelines, nulls: bool, bound: &[u64], random: &mut Random) -> std::result::Result<Batch, u64> {
        let mut numbers: Vec<u32> = (0..self.rows as u32).collect();
        let mut left = self.some(&numbers, &pipelines.scan.columns, random);
        // The first ones can run in any order.
        let mut order: Vec<usize> = (0..pipelines.scan.filters.len()).collect();
        (1..pipelines.scan.any_order).for_each(|i| order.swap(i, random.below(i + 1)));
        // For rows that others rule out, these calculate anything, which the interpreter doesn't accept.
        order.sort_by_key(|number| pipelines.scan.with_bound.contains(number));
        for filter in order.into_iter().map(|number| &pipelines.scan.filters[number]) {
            let mut memory = Memory::new(&Layout::default(), 1, 0, random);
            memory.bound = bound.to_vec();
            memory.state[0].bound = memory.bound.as_ptr();
            let mut expected = memory.results();
            let status = left.interpret(filter, &mut expected);
            let ranges = [left.memory(), memory.ranges()].concat();
            assert_eq!(run(filter, nulls, &left.columns, left.rows, &mut memory.state, ranges, random), status);
            if status != DONE {
                return Err(status);
            }
            memory.rows.truncate(memory.state[0].buffered as usize);
            let expected: Vec<u32> = expected.buffer.iter().map(|(row, _)| *row as u32).collect();
            assert_eq!(memory.rows, expected, "rows that pass {filter}\nof {:?}", left.data.iter().map(|data| &data.rows).collect::<Vec<_>>());
            left = left.some(&memory.rows, &pipelines.scan.columns, random);
            numbers = memory.rows.iter().map(|row| numbers[*row as usize]).collect();
        }
        left.left = numbers;
        Ok(left)
    }

    fn interpret(&self, pipeline: &Pipeline, results: &mut Results) -> u64 {
        let columns: Vec<&[Option<[i64; 2]>]> = self.data.iter().map(|d| &d.rows[..]).collect();
        status(pipeline.interpret(Rows::Batch(&columns, self.rows), results))
    }

    fn memory(&self) -> Vec<Range<usize>> {
        let columns = self.data.iter().flat_map(|d| [range(&d.values), range(&d.valid), range(&d.texts)]);
        columns.chain([range(&self.columns), range(&TEXTS.0)]).collect()
    }
}

impl Drop for Batch {
    /// Whatever still points to a text finds something else.
    fn drop(&mut self) {
        self.data.iter_mut().for_each(|data| data.texts.fill(b'?'));
    }
}

/// For the first words of groups. Often there's none.
fn any_bound(random: &mut Random) -> u64 {
    if random.chance(50) { u64::MAX } else { random.next() }
}

/// What generated code returns for this.
fn status(result: Result<()>) -> u64 {
    match result {
        Ok(()) => DONE,
        Err(Error::SumOverflow) => SUM_OVERFLOW,
        // Which one it is depends on the order in which rows are looked at.
        Err(Error::OutOfRange | Error::DivisionByZero | Error::NotConverted(_)) => OUT_OF_RANGE,
        Err(error) => panic!("{error}"),
    }
}

fn range<T>(slice: &[T]) -> Range<usize> {
    let range = slice.as_ptr_range();
    range.start as usize..range.end as usize
}

/// Runs the machine code, and in half of the cases the interpreter for instructions.
fn run<I, S>(pipeline: &Pipeline, nulls: bool, input: &[I], rows: usize, state: &mut [S], mut memory: Vec<Range<usize>>, random: &mut Random) -> u64 {
    let function = pipeline.generate(nulls, random.chance(50)).allocate(random.pick(&[Pool::ALL, Pool::first(6)]));
    let status = if random.below(2) == 0 {
        memory.push(range(state));
        memory.extend(constants());
        for step in pipeline.loops.iter().flat_map(|l| &l.steps) {
            match step {
                Step::Text { text, .. } => memory.push(text.memory()),
                Step::OfText { function, .. } => memory.extend(function.memory()),
                Step::OneOf { of, .. } => memory.extend(of.memory()),
                Step::Lookup { of, .. } => memory.push(of.memory()),
                Step::ZoneOffset { of, .. } => memory.extend(of.memory()),
                _ => {}
            }
        }
        unsafe { function.interpret(&[input.as_ptr() as u64, rows as u64, state.as_mut_ptr() as u64], &memory) }
    } else {
        unsafe { Kernel::new(&function).function::<PipelineFn>()(input.as_ptr().cast(), rows, state.as_mut_ptr().cast()) }
    };
    // The others are addresses of errors.
    if status >= DIVISION_BY_ZERO { OUT_OF_RANGE } else { status }
}

/// Where the first field of each [`Merge::Spread`] is.
fn spreads(fields: &[Field]) -> impl Iterator<Item = (usize, Distances)> {
    fields.iter().enumerate().filter_map(|(at, field)| if let Merge::Spread(kind) = field.merge { Some((at, kind)) } else { None })
}

/// If a sum of floats is NaN, which one that is depends on the order in which they are added.
fn same_nan(fields: &[Field], mut group: Vec<i64>) -> Vec<i64> {
    for (value, field) in group.iter_mut().zip(fields) {
        if matches!(field.merge, Merge::AddFloats | Merge::OfSpread) && f64::from_bits(*value as u64).is_nan() {
            *value = f64::NAN.to_bits() as i64;
        }
    }
    // With infinite values, there are no distances, and the results of all aggregates are NaN. What the sums of the products are then depends on the order.
    for (at, kind) in spreads(fields) {
        if group[at] == 0 {
            continue;
        }
        let values = kind.values();
        if group[at + 1..at + 1 + 2 * values].iter().any(|number| !f64::from_bits(*number as u64).is_finite()) {
            group[at + 1 + values..at + kind.fields()].fill(f64::NAN.to_bits() as i64);
        }
    }
    group
}

/// The last digits of the sums in a [`Merge::Spread`] depend on the order as well. Takes them over where they are about the same.
fn same_spreads(fields: &[Field], state: &mut [i64], others: &[i64]) {
    for (at, kind) in spreads(fields) {
        let values = kind.values();
        let float = |numbers: &[i64], field: usize| f64::from_bits(numbers[at + field] as u64);
        let products = 1 + 2 * values;
        // The first and the last ones are never negative: the squares, and the fourth powers or the squares of the second distances.
        let mut squares = vec![float(state, products)];
        squares.extend((kind != Distances::Squares).then(|| float(state, products + 2)));
        let same = |field, size: f64| (float(state, field) - float(others, field)).abs() <= 1e-12 * size;
        // As far as all distances together could be.
        let sums = (0..values).all(|value| same(1 + values + value, (state[at] as f64 * squares[value]).sqrt()));
        let sums_of_products = [(0, 0), (0, 1), (1, 1)].iter().take(kind.products().len()).enumerate().all(|(number, (a, b))| same(products + number, (squares[*a] * squares[*b]).sqrt()));
        // If the squares are too large, anything can come out.
        if squares.iter().any(|square| !(state[at] as f64 * square).is_finite()) || sums && sums_of_products {
            let sums = at + 1 + values..at + kind.fields();
            state[sums.clone()].copy_from_slice(&others[sums]);
        }
    }
}

fn same_nans(layout: &Layout, table: &BTreeMap<Vec<i64>, Vec<i64>>) -> BTreeMap<Vec<i64>, Vec<i64>> {
    let group = |(key, state): (&Vec<i64>, &Vec<i64>)| {
        let mut group = same_nan(&layout.fields, with_found([&key[..], state].concat(), layout));
        let state = group.split_off(layout.keys);
        (group, state)
    };
    table.iter().map(group).collect()
}

#[test]
fn totals() {
    let (mut failed, mut failed_later) = (0, 0);
    for seed in 0..4000 {
        let mut random = Random(seed);
        let schema = schema(&mut random);
        let schema = with_types(schema, &[Type::Text], &mut random);
        let plan = plan(&mut random, &schema, false);
        let (pipelines, schema) = self::pipelines(&mut random, &plan, &schema, Hashing::default()).unwrap();
        let context = || format!("seed {seed}\n{pipelines}");
        let Kind::Totals(totals) = &pipelines.kind else { panic!() };
        let Totals { aggregates, texts, rows, output, .. } = &**totals;
        let nulls = random.chance(50);
        let mut state = vec![0; rows.layout.fields.len()];
        // From where distances are measured.
        for (at, kind) in spreads(&rows.layout.fields) {
            state[at + 1..at + 1 + kind.values()].fill_with(|| (random.below(9) as f64 / 2.0).to_bits() as i64);
        }
        let mut expected = Results { slots: state.clone(), ..Default::default() };
        // Texts are in the same places of a state of their own.
        let mut memory = Memory::new(&rows.layout, 0, 40, &mut random);
        let mut done = true;
        // The second batch has to continue with what the first one left.
        for _ in 0..2 {
            let batch = Batch::new(&pipelines.scan.columns, &schema, nulls, &mut random);
            let statuses: Vec<u64> = aggregates.iter().map(|pipeline| batch.interpret(&pipeline.all, &mut expected)).collect();
            let status = statuses.iter().copied().find(|status| *status != DONE).unwrap_or(DONE);
            // Filtering first has the same result.
            let left = if random.chance(50) { None } else { Some(batch.filtered(&pipelines, nulls, &[], &mut random)) };
            let actual = match left {
                None => aggregates.iter().zip(&statuses).fold(DONE, |all, (pipeline, status)| {
                    let actual = run(&pipeline.all, nulls, &batch.columns, batch.rows, &mut state, batch.memory(), &mut random);
                    assert_eq!(actual, *status, "{}", context());
                    all.max(actual)
                }),
                Some(Ok(left)) => aggregates.iter().fold(DONE, |all, pipeline| {
                    all.max(run(&pipeline.left, nulls, &left.columns, left.rows, &mut state, left.memory(), &mut random))
                }),
                Some(Err(status)) => status,
            };
            assert_eq!(actual, status, "{}", context());
            done &= status == DONE;
            for texts in texts {
                if !done {
                    break;
                }
                let status = batch.interpret(&texts.all, &mut expected);
                let left;
                let (pipeline, batch) = if random.chance(50) { (&texts.all, &batch) } else {
                    left = batch.filtered(&pipelines, nulls, &[], &mut random).unwrap();
                    (&texts.left, &left)
                };
                let ranges = [batch.memory(), memory.ranges()].concat();
                assert_eq!(run(pipeline, nulls, &batch.columns, batch.rows, &mut memory.state, ranges, &mut random), status, "{}", context());
                memory.keep_texts();
                done &= status == DONE;
            }
        }
        if !done {
            failed += 1;
            continue;
        }
        let [mut state, slots] = [state, std::mem::take(&mut expected.slots)].map(|state| same_nan(&rows.layout.fields, state));
        same_spreads(&rows.layout.fields, &mut state, &slots);
        assert_eq!(state, slots, "{}", context());
        if !texts.is_empty() {
            let texts = with_found(read(&rows.layout, &memory.table).swap_remove(0), &rows.layout);
            let none = vec![0; texts.len()];
            let expected = with_found(expected.table.get(&vec![]).unwrap_or(&none).clone(), &rows.layout);
            assert_eq!(texts, expected, "{}", context());
            state.iter_mut().zip(texts).for_each(|(number, text)| *number |= text);
        }

        // The tag is never 0.
        state[0] = 1;
        let state = repeated(&state, &rows.layout, &totals.halves, times(&mut random, schema.facts.most_rows));
        failed_later += !check_output(rows, output, &[state], &mut random, &context) as usize;
    }
    println!("{failed} queries failed, and {failed_later} at the end");
    assert!((400..2000).contains(&failed) && failed_later > 100);
}

/// Functions and comparisons of strings that are part of a group, in between other steps.
#[test]
fn texts_in_groups() {
    let random = &mut Random(1);
    let texts = ["", "a", "ab", "b", "abcdefghijkl", "abcdefghijklm", "abcdefghijklmn", "äöü and more characters", "a longer text that has a kiosk"];
    // They have to be readable after their end.
    let memory: Vec<Vec<u8>> = texts.iter().map(|text| [text.as_bytes(), &[0xab; TEXT_SLACK]].concat()).collect();
    let functions = [
        TextFunction::Like(Pattern::new("a%", None, false).into()),
        TextFunction::Like(Pattern::new("%A_KIOSK", None, true).into()),
        TextFunction::Like(Pattern::new("_b%k_m%", None, false).into()),
        TextFunction::In(TextList::new(texts[..6].iter().map(|text| text.as_bytes().into()).collect()).into()),
        TextFunction::Within(TextRange::starting_with(b"abcdefghijklm")),
        TextFunction::Equals(memory[7][..texts[7].len()].into()),
        TextFunction::Characters,
        TextFunction::Hash,
        TextFunction::Substring(Substring::new(2, Some(20))),
        TextFunction::Substring(Substring::new(-9, None)),
    ];
    let field = |i: usize, ty| Field { offset: i * 8, ty, merge: Merge::Same };
    let fields = vec![0, 1, 2, 3, 4].into_iter().map(|i| field(i, FieldType::Int64)).chain([field(5, FieldType::Unsigned32)]).collect();
    let layout = Layout { fields, keys: 6, texts: vec![0, 2], marker: 5, size: 48 };
    for round in 0..2000 {
        let (function, op) = (random.pick(&functions), random.pick(&OPS));
        let mut steps: Vec<Step> = (0..6).map(|field| Step::Field { out: Value(field), field }).collect();
        steps.extend((0..4).map(|i| Step::Untag { out: Value(6 + i), value: Value(i), tag: Value(5), bit: 1 + i / 2 }));
        let [left, right] = [[Value(6), Value(7)], [Value(8), Value(9)]];
        steps.push(Step::OfText { out: Value(10), function: function.clone(), text: left, rest: round % 3 == 0 });
        steps.push(Step::CompareTexts { out: Value(11), op, left, right });
        steps.push(Step::Or { out: Value(12), left: Value(10), right: Value(11) });
        // Only half of the rounds use everything that comes before.
        if round % 2 == 0 {
            steps.push(Step::Keep(Value(11)));
        }
        steps.push(Step::OfText { out: Value(13), function: function.clone(), text: right, rest: round % 3 == 0 });
        let mut cells = vec![Value(4), Value(0)];
        for (i, value) in [10, 11, 13].into_iter().enumerate() {
            steps.push(Step::OrZero { out: Value(14 + 2 * i), value: Value(value) });
            steps.push(Step::Present { out: Value(15 + 2 * i), value: Value(value) });
            cells.extend([Value(14 + 2 * i), Value(15 + 2 * i)]);
        }
        steps.push(Step::Output { cells });
        let bounds = (0..20).map(|i| Bounds { nullable: (6..14).contains(&i), ..Bounds::ANY }).collect();
        // `Or` is only for conditions.
        steps.retain(|step| !matches!(step, Step::Or { .. }) || function.ty() == Type::Boolean);
        let pipeline = Pipeline { layout: layout.clone(), loops: vec![Loop { input: Input::Groups, steps, bounds }], ..Pipeline::default() };

        let text = |random: &mut Random| {
            let i = random.below(texts.len());
            let Bytes { first, rest } = Bytes::new(&memory[i][..texts[i].len()]);
            [first as i64, rest as i64]
        };
        let group = |random: &mut Random| {
            let nulls = random.pick(&[0, 0, 0, 1, 2, 3]);
            // In place of a null, there's an empty string.
            let mut texts = |bit: i64| if nulls & bit != 0 { [0, 0] } else { text(random) };
            let [a, b] = [texts(1), texts(2)];
            [&a[..], &b, &[random.next() as i64, 1 + 2 * nulls]].concat()
        };
        let groups: Vec<Vec<i64>> = (0..random.below(9)).map(|_| group(random)).collect();
        let bytes = write(&layout, &groups);
        let mut output = Memory::new(&Layout::default(), 8, groups.len(), random);
        let mut expected = Results::default();
        pipeline.interpret(Rows::Groups(&groups), &mut expected).unwrap();
        let ranges = [vec![range(&bytes)], output.ranges(), function.memory(), memory.iter().map(|text| range(text)).collect()].concat();
        assert_eq!(run(&pipeline, false, &bytes, groups.len(), &mut output.state, ranges, random), DONE);
        assert_eq!(output.written(), expected.output.concat(), "{pipeline}");
    }
}

/// Groups whose key is text, turned into rows to sort. The best ones have the largest count, and then the first string.
#[test]
fn best_groups_with_texts() {
    let random = &mut Random(1);
    let field = |i: usize, ty| Field { offset: i * 8, ty, merge: Merge::Same };
    let fields = vec![field(0, FieldType::Int64), field(1, FieldType::Int64), field(2, FieldType::Unsigned32), field(3, FieldType::Unsigned32)];
    let layout = Layout { fields, keys: 3, marker: 2, size: 32, ..Layout::default() };
    let mut kept = 0;
    for round in 0..2000 {
        let descending = random.chance(50);
        let count = Packed { code: Code::Distance { from: u32::MAX as i64, descending: true, null: None }, start: 0, bits: 32 };
        let from = if descending { i32::MAX as i64 } else { 0 };
        let first_bytes = Packed { code: Code::Distance { from, descending, null: Some(1 << 31) }, start: 32, bits: 32 };
        let text = [Value(6), Value(7)];
        let mut steps: Vec<Step> = (0..4).map(|field| Step::Field { out: Value(field), field }).collect();
        steps.extend((0..2).map(|i| Step::Untag { out: Value(4 + i), value: Value(i), tag: Value(2), bit: 1 }));
        steps.extend((0..2).map(|i| Step::OrZero { out: Value(6 + i), value: Value(4 + i) }));
        steps.push(Step::OfText { out: Value(8), function: TextFunction::Prefix(31), text: [Value(4), Value(5)], rest: false });
        steps.push(Step::Pack { out: Value(9), word: 0, of: vec![(Value(3), count), (Value(8), first_bytes)] });
        steps.push(Step::KeepBest { words: vec![Value(9)], texts: vec![BestText { after: 1, text, descending }] });
        steps.push(Step::Output { cells: vec![Value(9), text[0], text[1]] });
        let mut bounds = vec![Bounds::ANY; 10];
        bounds[3] = Bounds::new(0, u32::MAX as i64);
        (4..6).for_each(|i| bounds[i].nullable = true);
        bounds[8] = Bounds { nullable: true, ..TextFunction::Prefix(31).bounds() };
        let pipeline = Pipeline { layout: layout.clone(), loops: vec![Loop { input: Input::Groups, steps, bounds }], ..Pipeline::default() };

        let few = random.pick(&[3, TEXTS.1.len()]);
        let group = |random: &mut Random| {
            let (is_null, [first, rest]) = (random.chance(20), numbers(random.pick(&TEXTS.1[..few])));
            // An empty slot has no tag.
            let tag = if random.chance(10) { 0 } else { 1 + 2 * is_null as i64 };
            vec![first, rest, tag, random.below(3) as i64]
        };
        let slots: Vec<Vec<i64>> = (0..random.below(20)).map(|_| group(random)).collect();
        let groups: Vec<Vec<i64>> = slots.iter().filter(|slot| slot[2] != 0).cloned().collect();
        let slots = write(&layout, &slots);
        let order = Order {
            words: 3,
            key_bits: 64,
            texts: vec![KeyText { after: 1, at: 1, descending }],
            strings: vec![1],
            errors: vec![],
            keeps_best: true,
            first_of_each: None,
            best_of_each: None,
            first: None,
            windows: None,
            output: Pipeline::default(),
        };
        let mut run = |bound: Option<&Vec<i64>>| {
            let mut memory = Memory::new(&Layout::default(), 3, 20, random);
            if let Some(bound) = bound {
                memory.bound[..3].copy_from_slice(&[bound[0] as u64, bound[1] as u64, bound[2] as u64]);
            }
            let mut expected = memory.results();
            pipeline.interpret(Rows::Groups(&groups), &mut expected).unwrap();
            let ranges = [vec![range(&slots)], texts_memory(), memory.ranges()].concat();
            assert_eq!(self::run(&pipeline, false, &slots, slots.len() / layout.size, &mut memory.state, ranges, random), DONE);
            assert_eq!(memory.written(), expected.output.concat(), "{round}: {pipeline}");
            expected.output
        };
        let all = run(None);
        assert_eq!(all.len(), groups.len());
        if let Some(bound) = all.first() {
            let best = run(Some(bound));
            assert!(best.iter().eq(all.iter().filter(|row| compare(&order, row, bound).is_lt())), "{round}: {pipeline}");
            kept += best.len();
        }
    }
    assert!(kept > 3000);
}

/// What's in place of a null can be any number, also one that isn't 0 or 1.
#[test]
fn conditions_with_nulls() {
    let columns = [(Type::Int32, false), (Type::Boolean, true), (Type::Boolean, true)].map(|(ty, nullable)| Column::new(ty, Bounds { min: 0, max: 1, nullable }));
    let schema = Schema::new(["k", "f", "g"], Facts::exact(1000, columns.to_vec()));
    let sql = "SELECT k, sum(f OR g), count(f OR g), sum(f AND g), count(f AND g), max(f OR g), min(f AND NOT g) FROM t GROUP BY k";
    let query = parse(sql, |_| Ok::<_, Error>(schema.clone())).unwrap();
    let pipelines = Pipelines::new(&query.plan, Hashing::default()).unwrap();
    let Kind::Groups(grouped) = &pipelines.kind else { panic!() };
    for seed in 0..100 {
        let random = &mut Random(seed);
        let aggregate = &grouped.scan[0].aggregate.all;
        let mut memory = Memory::new(&aggregate.layout, grouped.output.width, 100, random);
        let mut expected = memory.results();
        let batch = Batch::new(&pipelines.scan.columns, &schema, true, random);
        assert_eq!(batch.interpret(aggregate, &mut expected), DONE);
        let ranges = [batch.memory(), memory.ranges()].concat();
        assert_eq!(run(aggregate, true, &batch.columns, batch.rows, &mut memory.state, ranges, random), DONE);
        assert_eq!(memory.groups(), expected.table, "seed {seed}\n{pipelines}");
    }
}

/// Skipping parts of the table early depends on this. Whatever comes before sorting counts for all rows, and what comes
/// after it only for those in the result.
#[test]
fn pipelines_know_whether_they_can_fail() {
    let column = |ty, min, max| Column::new(ty, Bounds { min, max, nullable: true });
    let (small, large) = ((0, 9), (i32::MIN as i64, i32::MAX as i64));
    let columns = vec![column(Type::Int32, small.0, small.1), column(Type::Int32, large.0, large.1), column(Type::Int64, i64::MIN, i64::MAX)];
    let schema = Schema::new(["small", "large", "wide"], Facts::exact(1000, columns));
    let can_fail = |sql: &str| {
        let query = parse(&format!("SELECT {sql}"), |_| Ok::<_, Error>(schema.clone())).unwrap();
        let pipelines = Pipelines::new(&query.plan, Hashing::default()).unwrap();
        pipelines.kind.output().can_fail
    };
    for sql in [
        "small FROM t WHERE large + large > 5 ORDER BY small LIMIT 3",
        "small FROM t WHERE large > 5 AND wide * small > 9 ORDER BY small LIMIT 3",
        "small FROM t WHERE small > 5 OR large * small > 9 ORDER BY small LIMIT 3",
        "small FROM t WHERE CAST(wide AS INTEGER) + small > 5 ORDER BY small LIMIT 3",
        "small FROM t WHERE large + large > 5 ORDER BY small >= 0 LIMIT 3",
        "small FROM t ORDER BY large + small LIMIT 3",
        "small FROM t ORDER BY small, CAST(wide AS INTEGER) LIMIT 3",
        "small FROM t ORDER BY -wide, small LIMIT 3",
        // The statistics say that all rows have the same key.
        "small FROM t ORDER BY (large + small) * 0 LIMIT 3",
        "large + small FROM t LIMIT 3",
        "small, sum(wide) FROM t GROUP BY small LIMIT 3",
        "small FROM t GROUP BY small ORDER BY max(large) + 1 LIMIT 3",
    ] {
        assert!(can_fail(sql), "{sql}");
    }
    for sql in [
        "small FROM t WHERE small * small > 5 ORDER BY small + 1, large LIMIT 3",
        "small FROM t WHERE large + 1 > 5 ORDER BY CAST(small AS INTEGER) LIMIT 3",
        // The filter only leaves numbers for which this fits.
        "small FROM t WHERE large BETWEEN 1 AND 5 ORDER BY large * large LIMIT 3",
        "large + small FROM t ORDER BY small LIMIT 3",
        "small, sum(large) FROM t GROUP BY small LIMIT 3",
    ] {
        assert!(!can_fail(sql), "{sql}");
    }
}

/// With this many rows, not even the sum of 32-bit numbers has to fit.
#[test]
fn sums_over_huge_tables() {
    let schema = Schema::new(["a"], Facts::exact(1 << 40, vec![Column::any(Type::Int32, false)]));
    let query = parse("SELECT sum(a), avg(a) FROM t", |_| Ok::<_, Error>(schema.clone())).unwrap();
    let pipelines = Pipelines::new(&query.plan, Hashing::default()).unwrap();
    let Kind::Totals(totals) = &pipelines.kind else { panic!() };
    let mut results = Results { slots: vec![0; totals.rows.layout.fields.len()], ..Default::default() };
    for pipeline in &totals.aggregates {
        let values = [-7, i32::MIN as i64, 2].map(|value| Some([value, 0]));
        pipeline.all.interpret(Rows::Batch(&[&values], 3), &mut results).unwrap();
    }
    results.slots[0] = 1;
    let group = repeated(&results.slots, &totals.rows.layout, &totals.halves, 1);
    totals.rows.interpret(Rows::Groups(&[group]), &mut results).unwrap();
    let sum = -5 + i32::MIN as i64;
    assert_eq!(results.output, [[sum, 1, (sum as f64 / 3.0).to_bits() as i64, 1]]);
}

/// How often rows could be repeated in a table of this size. There are at most 400 of them.
fn times(random: &mut Random, rows: usize) -> usize {
    let most = rows / 400;
    let some = 1 + random.below(most);
    random.pick(&[1, some, most])
}

/// What's kept for a group if all of its rows come several times, so that sums may not fit. `halves` are put together as
/// the runtime does it at the end.
fn repeated(group: &[i64], layout: &Layout, halves: &[[usize; 2]], times: usize) -> Vec<i64> {
    let repeat = |(value, field): (&i64, &Field)| *value as i128 * if field.merge == Merge::Add { times as i128 } else { 1 };
    let mut group: Vec<i128> = group.iter().zip(&layout.fields).map(repeat).collect();
    for &[low, high] in halves {
        let sum = group[low] + (group[high] << 32);
        (group[low], group[high]) = (sum & u32::MAX as i128, sum >> 32);
    }
    group.into_iter().map(|value| value.try_into().unwrap()).collect()
}

/// Returns whether nothing failed.
fn check_output(pipeline: &Pipeline, output: &Output, groups: &[Vec<i64>], random: &mut Random, context: &dyn Fn() -> String) -> bool {
    let bytes = write(&pipeline.layout, groups);
    let run = |memory: &mut Memory, random: &mut Random| {
        let mut expected = memory.results();
        let status = status(pipeline.interpret(Rows::Groups(groups), &mut expected));
        let ranges = [vec![range(&bytes)], texts_memory(), memory.ranges()].concat();
        assert_eq!(run(pipeline, false, &bytes, groups.len(), &mut memory.state, ranges, random), status, "{}", context());
        (status == DONE).then_some(expected.output)
    };
    check_rows(output, groups.len(), random, context, run)
}

/// The first bits of a row, with zeros after them.
fn key(row: &[i64], bits: usize) -> Vec<u64> {
    let words = row[..bits.div_ceil(64)].iter().enumerate();
    words.map(|(i, word)| *word as u64 & !u64::MAX.checked_shr((bits - i * 64) as u32).unwrap_or(0)).collect()
}

/// The next smaller number.
fn before(number: &[u64]) -> Option<Vec<u64>> {
    let last = number.iter().rposition(|word| *word > 0)?;
    let words = number.iter().enumerate();
    Some(words.map(|(i, word)| if i < last { *word } else if i == last { word - 1 } else { u64::MAX }).collect())
}

/// Compares the keys of two rows.
fn compare(order: &Order, a: &[i64], b: &[i64]) -> Ordering {
    let [a_key, b_key] = [a, b].map(|row| key(row, order.key_bits));
    let mut from = 0;
    for &KeyText { after, at, descending } in &order.texts {
        let [a_text, b_text] = [a, b].map(|row| text(&row[at..]));
        let texts = unsafe { a_text.bytes().cmp(b_text.bytes()) };
        let result = a_key[from..after].cmp(&b_key[from..after]).then(if descending { texts.reverse() } else { texts });
        if result.is_ne() {
            return result;
        }
        from = after;
    }
    a_key[from..].cmp(&b_key[from..])
}

/// Checks the rows that a pipeline makes, first without a bound and then with one. If they are sorted, also
/// checks what they become in the end. Returns whether there was no error.
fn check_rows(
    output: &Output,
    room: usize,
    random: &mut Random,
    context: &dyn Fn() -> String,
    run: impl Fn(&mut Memory, &mut Random) -> Option<Vec<Vec<i64>>>,
) -> bool {
    let words = output.order.as_ref().map_or(output.width, |order| order.words);
    let mut memory = Memory::new(&Layout::default(), words, room, random);
    let Some(rows) = run(&mut memory, random) else { return false };
    assert_eq!(memory.written(), rows.concat(), "{}", context());
    let Some(order) = output.order.as_ref().filter(|_| !rows.is_empty()) else { return true };

    if order.keeps_best {
        // Only rows with a smaller key than this one are good enough.
        let end = random.pick(&rows);
        let mut bounded = Memory::new(&Layout::default(), words, room, random);
        bounded.state[0].first = memory.state[0].first;
        let mut bound = Some(key(&end, order.key_bits)).filter(|_| !order.texts.is_empty()).or(before(&key(&end, order.key_bits)));
        // Sometimes, the first string isn't known, and nothing after it.
        let is_known = order.texts.is_empty() || random.chance(70);
        for text in &order.texts {
            let string = if is_known { [end[text.at] as u64, end[text.at + 1] as u64] } else { [Bytes::UNKNOWN.first, 0] };
            bound.as_mut().unwrap().extend(string);
        }
        if let Some(bound) = bound {
            bounded.bound = bound;
            bounded.state[0].bound = bounded.bound.as_ptr();
            let best = run(&mut bounded, random).unwrap();
            assert_eq!(bounded.written(), best.concat(), "{}", context());
            let is_good_enough = |row: &Vec<i64>| if is_known { compare(order, row, &end).is_lt() } else {
                let first = order.texts[0].after;
                key(row, order.key_bits)[..first] <= key(&end, order.key_bits)[..first]
            };
            assert!(best.iter().eq(rows.iter().filter(|row| is_good_enough(row))), "{}", context());
        }
    }

    let numbers = rows.concat();
    let pointers: Vec<(u64, *const i64)> = numbers.chunks_exact(words).map(|row| (0, row.as_ptr())).collect();
    let mut memory = Memory::new(&order.output.layout, output.width, room, random);
    let mut expected = Results::default();
    let expected_status = status(order.output.interpret(Rows::Groups(&rows), &mut expected));
    let ranges = [vec![range(&numbers), range(&pointers)], texts_memory(), memory.ranges()].concat();
    let status = if order.output.loops[0].input == Input::RowPointers {
        self::run(&order.output, false, &pointers, rows.len(), &mut memory.state, ranges, random)
    } else {
        self::run(&order.output, false, &numbers, rows.len(), &mut memory.state, ranges, random)
    };
    assert_eq!(status, expected_status, "{}", context());
    if status == DONE {
        assert_eq!(memory.written(), expected.output.concat(), "{}", context());
    }
    status == DONE
}

#[test]
fn plain_rows() {
    let (mut tested, mut wide, mut keys, mut texts, mut failed) = (0, 0, 0, 0, 0);
    for seed in 0..5000 {
        let random = &mut Random(seed);
        let schema = schema(random);
        let schema = with_types(schema, &[Type::Text], random);
        let mut table = Expressions::over_table(random, &schema);
        let input = scan(&mut table, &schema);
        // Something can sort by where rows are in the table.
        let has_place = table.random.chance(10);
        if has_place {
            table.columns.extend([Expr::place(), Expr::place()]);
        }
        let plan = ending(&mut table, input);
        let hashing = Hashing { seed: random.pick(&[0, 1, 0x9e37_79b9]), ..Hashing::default() };
        let Ok((pipelines, schema)) = pipelines(random, &plan, &schema, hashing) else { continue };
        tested += 1;
        let Kind::Rows(select) = &pipelines.kind else { panic!() };
        let Select { rows, output } = &**select;
        let nulls = random.chance(50);
        let batch = Batch::new(&pipelines.scan.columns, &schema, nulls, random);
        let context = || format!("seed {seed}\n{pipelines}");
        let done = check_rows(output, batch.rows, random, &context, |memory, random| {
            let mut expected = memory.results();
            let status = batch.interpret(&rows.all, &mut expected);
            // Filtering first has the same result, apart from the places, which are only in the same order.
            let left;
            let (pipeline, batch) = if has_place || random.chance(50) { (&rows.all, &batch) } else {
                left = batch.filtered(&pipelines, nulls, &memory.bound, random);
                match &left {
                    Ok(left) => (&rows.left, left),
                    Err(failed) => {
                        assert_eq!(*failed, status, "{}", context());
                        return None;
                    }
                }
            };
            let ranges = [batch.memory(), memory.ranges()].concat();
            assert_eq!(run(pipeline, nulls, &batch.columns, batch.rows, &mut memory.state, ranges, random), status, "{}", context());
            // Behind that, there can be parts of rows that weren't kept.
            let end = memory.written().len();
            find_texts(&mut memory.output[..end], output);
            let mut rows = expected.output;
            rows.iter_mut().for_each(|row| find_texts(row, output));
            (status == DONE).then_some(rows)
        });
        failed += !done as usize;
        wide += output.order.as_ref().is_some_and(|order| order.words > 2) as usize;
        keys += output.order.as_ref().is_some_and(|order| order.key_bits > 64) as usize;
        texts += output.order.as_ref().is_some_and(|order| !order.texts.is_empty()) as usize;
    }
    println!("{tested} queries, {wide} with large rows, {keys} with large keys, {texts} that sort by text, {failed} that failed");
    assert!(tested > 4900 && wide > 300 && keys > 500 && texts > 300 && (400..2000).contains(&failed));
}

// ---- Window functions ----

impl Expressions<'_> {
    /// Something that doesn't need a table to be calculated from groups or window functions.
    fn simple_output(&mut self) -> Expr {
        loop {
            let expr = self.output();
            if !expr.needs_table() {
                return expr;
            }
        }
    }

    /// `growing` is a number that grows along rows with the same first keys, and how many keys that are.
    fn frame(&mut self, growing: Option<&(Expr, usize)>) -> Frame {
        let units = self.random.pick(&[FrameUnits::Rows, FrameUnits::Range, FrameUnits::Groups]);
        let end = |random: &mut Random| match random.below(4) {
            0 => FrameEnd::Unbounded,
            _ if units == FrameUnits::Range => match growing {
                Some((key, among)) if random.chance(70) => {
                    let offset = random.pick(&[-1000, -10, -1, 0, 2, 10, 100_000]);
                    let limit = Expr::arithmetic(Arithmetic::Add, key.clone(), Expr::constant(offset, Type::Int64), Type::Int64);
                    FrameEnd::Limit(Box::new(FrameLimit { key: key.clone(), among: *among, limit, is_after: random.chance(50), has_current_row: false }))
                }
                _ => FrameEnd::Offset(0),
            },
            1 => FrameEnd::Offset(random.pick(&[-1000, 1000, i64::MIN / 2, i64::MAX / 2])),
            _ => FrameEnd::Offset(random.below(7) as i64 - 3),
        };
        let (start, end) = (end(self.random), end(self.random));
        let excluded = if self.random.chance(80) { Excluded::Nothing } else { self.random.pick(&[Excluded::CurrentRow, Excluded::Group, Excluded::Ties]) };
        Frame { units, start, end, excluded }
    }

    /// Something about the values in a frame, for which nothing can be merged.
    fn of_values(&mut self) -> Aggregate {
        let precision = Precision::InFrame;
        if self.random.chance(40) {
            return Aggregate::ApproximateCount { of: self.any(1), precision };
        }
        let fraction = Fraction::new(self.random.below(5) as u64, 4).unwrap();
        let rank = self.random.pick(&[Rank::Below, Rank::Above, Rank::Between, Rank::First, Rank::Last])(fraction);
        Aggregate::Ranked { of: if !self.exact.is_empty() && self.random.chance(30) { self.exact_float() } else { self.number(1) }, rank, precision }
    }

    fn window(&mut self, partition: usize, order: usize, growing: Option<&(Expr, usize)>) -> WindowFunction {
        let whole = |input: &mut Self| {
            let columns: Vec<Expr> = input.columns.iter().filter(|column| matches!(column.ty, Type::Int32 | Type::Int64)).cloned().collect();
            if columns.is_empty() || input.random.chance(70) { Expr::constant(input.random.below(7) as i64 - 3, Type::Int32) } else { input.random.pick(&columns) }
        };
        let value = match self.random.below(13) {
            0 => WindowValue::RowNumber,
            1 => WindowValue::Rank,
            2 => WindowValue::DenseRank,
            3 => WindowValue::PercentRank,
            4 => WindowValue::CumeDist,
            5 => WindowValue::Ntile(1 + self.random.below(20) as i64),
            6 | 7 => {
                let value = self.output();
                let (rows, otherwise) = (whole(self), if self.random.chance(50) { Expr::null(value.ty) } else { value.clone() });
                let ignores_nulls = matches!(rows.kind, ExprKind::Constant(_)) && self.random.chance(40);
                WindowValue::Before { value, rows, otherwise, ignores_nulls }
            }
            8 | 9 => {
                let place = match self.random.below(3) {
                    0 => WindowPlace::First,
                    1 => WindowPlace::Last,
                    _ => WindowPlace::Nth(whole(self)),
                };
                WindowValue::Of { place, value: self.output(), frame: self.frame(growing), ignores_nulls: self.random.chance(40) }
            }
            10 if self.random.chance(50) => WindowValue::Aggregate(self.of_values(), self.frame(growing)),
            _ => WindowValue::Aggregate(self.aggregate(), self.frame(growing)),
        };
        WindowFunction { partition, order, value }
    }
}

/// Window functions over some rows, and something about them.
fn window_plan(input: &mut Expressions, plan: Plan) -> Plan {
    let (partition, order) = (input.random.below(3), input.random.below(3));
    let key = |_| SortKey { expr: input.output(), descending: input.random.chance(50), nulls_first: input.random.chance(50) };
    let mut keys: Vec<SortKey> = (0..partition + order).map(key).collect();
    let mut growing = None;
    if order > 0 && matches!(keys[partition].expr.ty, Type::Int32 | Type::Int64 | Type::Float32 | Type::Float64) {
        // Nulls are apart from all others, so that they can have any number.
        let key = keys[partition].clone();
        let number = key.expr.clone().ordered().cast(Type::Int64);
        let number = if key.descending { Expr::arithmetic(Arithmetic::Subtract, Expr::constant(-1, Type::Int64), number, Type::Int64) } else { number };
        let number = Expr::case(key.expr.clone().is_null(), Expr::constant(0, Type::Int64), number);
        keys.insert(partition, SortKey { expr: key.expr.is_null(), descending: key.nulls_first, nulls_first: false });
        growing = Some((number, partition + 1));
    }
    let order = keys.len() - partition;
    let functions: Vec<WindowFunction> = (0..1 + input.random.below(5)).map(|_| {
        // Some only need the first keys.
        let (partition, order) = if input.random.chance(80) { (partition, partition + order) } else {
            let order = input.random.below(partition + order + 1);
            (input.random.below(order + 1), order)
        };
        // The ends of a frame are always in the partition.
        input.window(partition, order, growing.as_ref().filter(|(_, among)| partition <= *among))
    }).collect();
    let kept: Vec<Expr> = (0..input.random.below(4)).map(|_| input.output()).collect();
    let types: Vec<Type> = kept.iter().map(|expr| expr.ty).chain(functions.iter().map(WindowFunction::ty)).collect();
    let mut plan = Plan::Window { input: Box::new(plan), kept, keys, functions };
    let mut results = Expressions::new(input.random, types.into_iter());
    if results.random.chance(30) {
        let predicate = results.condition(2);
        if !predicate.needs_table() {
            plan = Plan::Filter { input: Box::new(plan), predicate };
        }
    }
    Plan::Project { input: Box::new(plan), columns: (0..1 + results.random.below(6)).map(|_| results.simple_output()).collect() }
}

/// Runs a kernel for window functions in the same ways as [`run`].
fn run_windows(kernel: &WindowKernel, input: &mut [i64], first: usize, rows: usize, state: &mut WindowState, mut memory: Vec<Range<usize>>, random: &mut Random) {
    let function = kernel.generate().allocate(random.pick(&[Pool::ALL, Pool::first(6)]));
    let from = input.as_mut_ptr().wrapping_add(first);
    if random.chance(50) {
        memory.extend([range(input), range(std::slice::from_ref(state)), range(&TEXTS.0)]);
        unsafe { function.interpret(&[from as u64, rows as u64, &raw mut *state as u64], &memory) };
    } else {
        unsafe { Kernel::new(&function).function::<WindowFn>()(from, rows, state) };
    }
}

const NO_WINDOWS: WindowState = WindowState {
    first: 0,
    flags: null_mut(),
    groups: [null_mut(); MOST_LEVELS],
    counts: [0; MOST_LEVELS],
    is_start: 0,
    before: null_mut(),
    records: null_mut(),
    lists: null_mut(),
    searched: null_mut(),
    slid: null_mut(),
};

/// Runs any kernel that takes some numbers, how many times to do something, and a state.
fn run_with<T>(function: Function, input: *const u8, count: usize, state: &T, memory: Vec<Range<usize>>, random: &mut Random) {
    let function = function.allocate(random.pick(&[Pool::ALL, Pool::first(6)]));
    if random.chance(50) {
        let memory = [memory, vec![range(std::slice::from_ref(state)), range(&TEXTS.0)]].concat();
        unsafe { function.interpret(&[input as u64, count as u64, &raw const *state as u64], &memory) };
    } else {
        unsafe { Kernel::new(&function).function::<unsafe extern "C" fn(*const u8, usize, *const T) -> u64>()(input, count, state) };
    }
}

/// The records of all rows in each frame, merged in the same order as [`slide`] does it, because that matters for floats. `middle` are the rows that
/// it doesn't have to start with.
fn merged(records: &[Vec<i64>], frames: &[Vec<i64>], fields: &[AddedUp], middle: Range<usize>) -> Vec<Vec<i64>> {
    let none = vec![0; fields.len()];
    let add = |sums: &mut Vec<i64>, record: &[i64]| add_records(fields, |_| false, sums, record);
    let (mut pivot, mut from, mut sums) = (middle.end, middle.start, none.clone());
    middle.for_each(|row| add(&mut sums, &records[row]));
    let mut before: BTreeMap<usize, Vec<i64>> = BTreeMap::new();
    frames.iter().map(|frame| {
        let (start, end) = (frame[0] as usize, frame[1] as usize);
        if before.is_empty() || start >= pivot {
            if !before.is_empty() {
                (pivot, from, sums) = (start.max(end), start.max(end), none.clone());
            }
            before = BTreeMap::from([(from, sums.clone())]);
            (start..from).rev().for_each(|row| {
                add(&mut sums, &records[row]);
                before.insert(row, sums.clone());
            });
        }
        let mut result = none.clone();
        (pivot..end).for_each(|row| add(&mut result, &records[row]));
        add(&mut result, &before[&start]);
        result
    }).collect()
}

/// Makes sure that the texts in records don't need a pipeline anymore.
fn find_recorded(records: &mut [Vec<i64>], fields: impl Iterator<Item = Merge>) {
    for (field, _) in fields.enumerate().filter(|(_, merge)| matches!(merge, Merge::Text { .. })) {
        for record in records.iter_mut().filter(|record| record[field + 2] != 0) {
            let text = found(&record[field..]);
            record[field..field + 2].copy_from_slice(&text);
        }
    }
}

/// Cuts some rows into parts, one after the other.
fn cut(rows: usize, random: &mut Random) -> Vec<Range<usize>> {
    let mut ends: Vec<usize> = (0..random.below(3)).map(|_| random.below(rows + 1)).chain([0, rows]).collect();
    ends.sort();
    ends.windows(2).map(|pair| pair[0]..pair[1]).collect()
}

/// What the runtime finds for a frame with these records.
fn of_values<'a>(of: &OfFrame, records: impl Iterator<Item = &'a [i64]>) -> Vec<i64> {
    let OfFrame::Ranked(ranks) = of else {
        let bytes = |record: &[i64]| match record {
            [first, rest, _] => unsafe { Bytes { first: *first as u64, rest: *rest as u64 }.bytes().to_vec() },
            _ => record[0].to_le_bytes().to_vec(),
        };
        return vec![records.map(bytes).collect::<BTreeSet<Vec<u8>>>().len() as i64];
    };
    let mut values: Vec<i64> = records.map(|record| record[0]).collect();
    values.sort_unstable();
    let number = |rank: &Rank| match values.len() {
        0 => 0,
        count if rank.is_value() => values[rank.row(count)],
        count => rank.distance(count).to_bits() as i64,
    };
    [values.len() as i64].into_iter().chain(ranks.iter().map(number)).collect()
}

/// Calculates window functions for rows that are sorted already: with simple versions of the kernels and the interpreter for pipelines, and with
/// generated code. Returns the rows of the result, or `None` if something can't be calculated.
fn check_windows(order: &Order, windows: &Windows, width: usize, rows: Vec<Vec<i64>>, random: &mut Random, context: &dyn Fn() -> String) -> Option<Vec<Vec<i64>>> {
    let (count, levels, size) = (rows.len(), windows.levels.len(), windows.fields.len());
    // The simple way.
    let is_new = |row: usize, end: &KeyEnd| {
        row == 0 || {
            let (before, row) = (&rows[row - 1], &rows[row]);
            let is_same = |text: &KeyText| found(&before[text.at..]) == found(&row[text.at..]);
            key(before, end.bits) != key(row, end.bits) || !order.texts[..end.texts].iter().all(is_same)
        }
    };
    let mut counts = vec![0; levels];
    let mut groups: Vec<Vec<Vec<i64>>> = vec![vec![]; levels];
    let mut flags = vec![0u8; count];
    for row in 0..count {
        let new: Vec<bool> = windows.levels.iter().map(|end| is_new(row, end)).collect();
        for level in (0..levels).filter(|level| new[*level]) {
            flags[row] |= 1 << level;
            groups[level].push([&[row as i64], &counts[level + 1..]].concat());
        }
        new.iter().zip(&mut counts).for_each(|(new, count)| *count += *new as i64);
    }
    (0..levels).for_each(|level| groups[level].push([&[count as i64], &counts[level + 1..]].concat()));
    let mut numbered = NumberedRows { rows, range: 0..count, groups, ..NumberedRows::default() };
    let output = |pipeline: &Pipeline, numbered: &NumberedRows| {
        let mut results = Results::default();
        let status = status(pipeline.interpret(Rows::Numbered(numbered), &mut results));
        (status, results.output)
    };
    let (status, mut records) = windows.records.as_ref().map_or((DONE, vec![vec![]; count]), |pipeline| output(pipeline, &numbered));
    let fields: Vec<Field> = windows.fields.iter().map(|field| Field { offset: 0, ty: FieldType::Int64, merge: field.merge }).collect();

    // The same with generated code. Everything has numbers.
    let words = order.words;
    let mut numbers = numbered.rows.concat();
    let bytes = |numbers: &Vec<i64>| range(numbers);
    let mut own_flags = vec![0u8; count + 1];
    let mut own_groups: Vec<Vec<u64>> = (0..levels).map(|level| vec![0; (count + 1) * group_size(level, levels)]).collect();
    let mut state = WindowState { flags: own_flags.as_mut_ptr(), ..NO_WINDOWS };
    state.groups.iter_mut().zip(&mut own_groups).for_each(|(pointer, groups)| *pointer = groups.as_mut_ptr());
    let kernel = WindowKernel::FindGroups { words, levels: windows.levels.clone(), texts: order.texts.iter().map(|text| text.at).collect() };
    for part in cut(count, random) {
        (state.first, state.is_start) = (part.start as u64, (part.start == 0) as u64);
        let memory = [vec![range(&own_flags)], own_groups.iter().map(|groups| range(groups)).collect()].concat();
        run_windows(&kernel, &mut numbers, part.start * words, part.len(), &mut state, memory, random);
    }
    assert_eq!(own_flags[..count], flags, "{}", context());
    for (level, groups) in own_groups.iter_mut().enumerate() {
        assert_eq!(state.counts[level] as i64, counts[level]);
        let expected: Vec<u64> = numbered.groups[level].concat().into_iter().map(|number| number as u64).collect();
        let end = expected.len() - group_size(level, levels);
        assert_eq!(groups[..end], expected[..end], "{}", context());
        groups[end..expected.len()].copy_from_slice(&expected[end..]);
    }

    state.counts = [0; MOST_LEVELS];
    let run_pipeline = |pipeline: &Pipeline, width: usize, state: &WindowState, memory: &[Range<usize>], range_of: Range<usize>, random: &mut Random| {
        let mut memory_of = Memory::new(&Layout::default(), width, range_of.len(), random);
        memory_of.state[0].windows = state;
        let ranges = [memory, &[bytes(&numbers), range(&TEXTS.0), range(std::slice::from_ref(state))], &memory_of.ranges()].concat();
        let status = run(pipeline, false, &numbers[range_of.start * words..], range_of.len(), &mut memory_of.state, ranges, random);
        (status, memory_of.written().to_vec())
    };
    if let Some(pipeline) = &windows.records {
        let (own_status, own) = run_pipeline(pipeline, size, &NO_WINDOWS, &[], 0..count, random);
        assert_eq!(own_status, status, "{}", context());
        if status != DONE {
            return None;
        }
        assert_eq!(own, records.concat(), "{}", context());
    }
    // From here on, none of the texts are constants of a pipeline.
    find_recorded(&mut records, windows.fields.iter().map(|field| field.merge));
    let mut own_records = [vec![0; size], records.concat()].concat();
    let mut sums = vec![0; size];
    for row in 0..count {
        add_records(&windows.fields, |level| flags[row] >> level & 1 == 1, &mut sums, &records[row]);
        records[row] = sums.clone();
    }
    records.insert(0, vec![0; size]);
    if size > 0 {
        let mut before = vec![0; size];
        for part in cut(count, random) {
            let mut last = before.clone();
            for writes in [false, true] {
                last = before.clone();
                state = WindowState { first: part.start as u64, before: last.as_mut_ptr(), ..state };
                let kernel = WindowKernel::AddUp { fields: windows.fields.clone(), writes };
                run_windows(&kernel, &mut own_records, (part.start + 1) * size, part.len(), &mut state, vec![range(&own_flags), range(&last)], random);
                if !writes {
                    let mut simple = before.clone();
                    let own = own_records[(part.start + 1) * size..(part.end + 1) * size].chunks_exact(size);
                    own.zip(part.clone()).for_each(|(record, row)| add_records(&windows.fields, |level| flags[row] >> level & 1 == 1, &mut simple, record));
                    assert_eq!(same_nan(&fields, last.clone()), same_nan(&fields, simple), "{}", context());
                }
            }
            before = last;
        }
    }
    for (own, expected) in own_records.chunks_exact(size.max(1)).zip(&records) {
        assert_eq!(same_nan(&fields, own.to_vec()), same_nan(&fields, expected.clone()), "{}", context());
    }
    numbered.records = own_records.chunks_exact(size.max(1)).map(|record| record.to_vec()).collect();
    let mut own_lists = vec![];
    for list in &windows.lists {
        let (status, expected) = output(list, &numbered);
        assert_eq!(run_pipeline(list, 1, &NO_WINDOWS, &[], 0..count, random), (status, expected.concat()), "{}", context());
        own_lists.push(expected.concat().iter().map(|row| *row as u64).chain([i64::MAX as u64]).collect::<Vec<u64>>());
        numbered.lists.push(expected.concat());
    }

    let lists: Vec<*const u64> = own_lists.iter().map(|list| list.as_ptr()).collect();
    (state.first, state.records, state.lists) = (0, own_records.as_ptr().wrapping_add(size), lists.as_ptr());
    let mut memory = vec![range(&own_flags), range(&own_records), range(&lists)];
    memory.extend(own_groups.iter().chain(&own_lists).map(|numbers| range(numbers)));

    // Ends of frames that depend on the key.
    state.counts = [0; MOST_LEVELS];
    let mut own_searched = vec![];
    for Searched { rows, is_after } in &windows.searched {
        let (words, ends) = (SEARCHED + is_after.len(), is_after.len());
        let (status, input) = output(rows, &numbered);
        let own = run_pipeline(rows, words, &state, &memory, 0..count, random);
        assert_eq!(own.0, status, "{}", context());
        if status != DONE {
            return None;
        }
        assert_eq!(own.1, input.concat(), "{}", context());
        let find = |row: &Vec<i64>, end: usize| {
            let is_before = |other: &i64| input[*other as usize][0] < row[SEARCHED + end] || is_after[end] && input[*other as usize][0] == row[SEARCHED + end];
            row[1] + (row[1]..row[2]).filter(is_before).count() as i64
        };
        let found: Vec<Vec<i64>> = input.iter().map(|row| (0..ends).map(|end| find(row, end)).collect()).collect();
        let (all, mut own) = (input.concat(), vec![0u64; count * ends]);
        for part in cut(count, random).into_iter().filter(|part| !part.is_empty()) {
            // Any row before the right one is fine to start with.
            let first: Vec<u64> = found[part.start].iter().map(|row| random.pick(&[0, *row as u64])).collect();
            let own_state = SearchState { rows: all.as_ptr(), output: own.as_mut_ptr().wrapping_add(part.start * ends), ends: first.as_ptr() };
            run_with(search(is_after), all.as_ptr().wrapping_add(part.start * words).cast(), part.len(), &own_state, vec![range(&all), range(&own), range(&first)], random);
        }
        assert_eq!(own, found.concat().iter().map(|row| *row as u64).collect::<Vec<_>>(), "{}", context());
        numbered.searched.push(found);
        own_searched.push(own);
    }
    let searched: Vec<*const u64> = own_searched.iter().map(|numbers| numbers.as_ptr()).collect();
    state.searched = searched.as_ptr();
    memory.push(range(&searched));
    memory.extend(own_searched.iter().map(|numbers| range(numbers)));

    // What there is for each frame.
    let mut own_slid = vec![];
    for Slid { frames, records, of } in &windows.slid {
        let size = match of {
            OfFrame::Merged(fields) => fields.len(),
            OfFrame::Ranked(_) | OfFrame::Different { is_text: false } => 2,
            OfFrame::Different { is_text: true } => 3,
        };
        let (status, records_expected) = output(records, &numbered);
        let own = run_pipeline(records, size, &NO_WINDOWS, &[], 0..count, random);
        assert_eq!(own.0, status, "{}", context());
        if status != DONE {
            return None;
        }
        assert_eq!(own.1, records_expected.concat(), "{}", context());
        let OfFrame::Merged(fields) = of else {
            let parts: Vec<Vec<Vec<i64>>> = frames.iter().map(|frames| {
                let (status, expected) = output(frames, &numbered);
                assert_eq!(run_pipeline(frames, 2, &state, &memory, 0..count, random), (status, expected.concat()), "{}", context());
                expected
            }).collect();
            let found: Vec<Vec<i64>> = (0..count).map(|row| {
                let rows = parts.iter().flat_map(|part| part[row][0]..part[row][1]);
                of_values(of, rows.map(|row| &records_expected[row as usize][..]).filter(|record| record[size - 1] == 1))
            }).collect();
            own_slid.push(found.concat());
            numbered.slid.push(found);
            continue;
        };
        let mut records_expected = records_expected;
        find_recorded(&mut records_expected, fields.iter().copied());
        let added: Vec<AddedUp> = fields.iter().map(|merge| AddedUp { merge: *merge, level: None }).collect();
        let nan_fields: Vec<Field> = fields.iter().map(|merge| Field { offset: 0, ty: FieldType::Int64, merge: *merge }).collect();
        let all = records_expected.concat();
        let mut sums: Vec<Vec<i64>> = vec![vec![0; size]; count];
        for frames in frames {
            let (frames_status, frames_expected) = output(frames, &numbered);
            assert_eq!(run_pipeline(frames, 2, &state, &memory, 0..count, random), (frames_status, frames_expected.concat()), "{}", context());
            let pairs: Vec<[u64; 2]> = frames_expected.iter().map(|frame| [frame[0] as u64, frame[1] as u64]).collect();
            let mut own = vec![0i64; count * size];
            let mut expected = vec![];
            for part in cut(count, random).into_iter().filter(|part| !part.is_empty()) {
                let (first, last) = (&frames_expected[part.start], &frames_expected[part.end - 1]);
                assert!(frames_expected[part.clone()].windows(2).all(|pair| pair[0][0] <= pair[1][0] && pair[0][1] <= pair[1][1]), "{}", context());
                let pivot = first[0].max(first[1]) as usize;
                let middle = if random.chance(50) { pivot } else { pivot.min(last[0] as usize) };
                let mut sums = vec![0; size];
                (middle..pivot).for_each(|row| add_records(&added, |_| false, &mut sums, &records_expected[row]));
                let room = (middle - first[0] as usize).max((last[0].max(last[1]) as usize).saturating_sub(pivot)) + 1;
                let mut before = vec![0i64; room * size];
                let own_state = SlideState { records: all.as_ptr(), output: own.as_mut_ptr().wrapping_add(part.start * size), before: before.as_mut_ptr(), middle: [middle as u64, pivot as u64], sums: sums.as_ptr() };
                let memory = vec![range(&pairs), range(&all), range(&own), range(&before), range(&sums)];
                run_with(slide(fields), pairs[part.start..].as_ptr().cast(), part.len(), &own_state, memory, random);
                expected.extend(merged(&records_expected, &frames_expected[part.clone()], &added, middle..pivot));
            }
            for (row, (own, expected)) in own.chunks_exact(size).zip(&expected).enumerate() {
                assert_eq!(same_nan(&nan_fields, own.to_vec()), same_nan(&nan_fields, expected.clone()), "{}", context());
                // In any order, unless it makes a difference.
                if !fields.iter().any(|merge| matches!(merge, Merge::AddFloats | Merge::Spread(_))) {
                    let mut simple = vec![0; size];
                    (frames_expected[row][0]..frames_expected[row][1]).for_each(|other| add_records(&added, |_| false, &mut simple, &records_expected[other as usize]));
                    assert_eq!(*expected, simple, "{}", context());
                }
            }
            own.chunks_exact(size).zip(&mut sums).for_each(|(record, sums)| add_records(&added, |_| false, sums, record));
        }
        own_slid.push(sums.concat());
        numbered.slid.push(sums);
    }
    let slid: Vec<*const i64> = own_slid.iter().map(|numbers| numbers.as_ptr()).collect();
    state.slid = slid.as_ptr();
    memory.push(range(&slid));
    memory.extend(own_slid.iter().map(|numbers| range(numbers)));

    let mut result = vec![];
    for part in cut(count, random) {
        numbered.range = part.clone();
        state.first = part.start as u64;
        for (level, count) in state.counts.iter_mut().take(levels).enumerate() {
            *count = flags[..part.start].iter().filter(|flag| *flag >> level & 1 == 1).count() as u64;
        }
        let (status, expected) = output(&order.output, &numbered);
        let (own_status, own) = run_pipeline(&order.output, width, &state, &memory, part, random);
        assert_eq!(own_status, status, "{}", context());
        if status != DONE {
            return None;
        }
        assert_eq!(own, expected.concat(), "{}", context());
        result.extend(expected);
    }
    Some(result)
}

/// What a window function should be, going through the rows of its partition one after the other. Only for some of them.
fn simple_window(function: &WindowFunction, levels: &dyn Fn(usize) -> Vec<usize>, row: usize) -> Option<i64> {
    let (partitions, places) = (levels(function.partition), levels(function.order));
    let rows: Vec<usize> = (0..partitions.len()).filter(|other| partitions[*other] == partitions[row]).collect();
    let before = rows.iter().filter(|other| **other < row).count() as i64;
    let first = rows.iter().filter(|other| places[**other] < places[row]).count() as i64;
    match &function.value {
        WindowValue::RowNumber => Some(before + 1),
        WindowValue::Rank => Some(first + 1),
        WindowValue::DenseRank => {
            let mut places: Vec<usize> = rows.iter().filter(|other| places[**other] <= places[row]).map(|other| places[*other]).collect();
            places.dedup();
            Some(places.len() as i64)
        }
        WindowValue::Ntile(parts) => {
            // The size of each part, one after the other.
            let (count, mut end) = (rows.len() as i64, 0);
            (0..*parts).find(|part| {
                end += count / parts + (*part < count % parts) as i64;
                before < end
            }).map(|part| part + 1)
        }
        WindowValue::Aggregate(Aggregate::CountRows, Frame { units, start, end, excluded }) => {
            let distinct: Vec<usize> = places.iter().copied().collect::<std::collections::BTreeSet<usize>>().into_iter().collect();
            let number = |other: usize| distinct.iter().position(|place| *place == places[other]).unwrap() as i64;
            let distance = |other: usize| match units {
                FrameUnits::Rows => other as i64 - row as i64,
                _ => number(other) - number(row),
            };
            if matches!(start, FrameEnd::Limit(_)) || matches!(end, FrameEnd::Limit(_)) {
                return None;
            }
            let is_after = |other: usize| if let FrameEnd::Offset(offset) = start { distance(other) >= *offset } else { true };
            let is_before = |other: usize| if let FrameEnd::Offset(offset) = end { distance(other) <= *offset } else { true };
            let is_excluded = |other: usize| match excluded {
                Excluded::Nothing => false,
                Excluded::CurrentRow => other == row,
                Excluded::Group => places[other] == places[row],
                Excluded::Ties => places[other] == places[row] && other != row,
            };
            Some(rows.iter().filter(|other| is_after(**other) && is_before(**other) && !is_excluded(**other)).count() as i64)
        }
        _ => None,
    }
}

/// Says what it was about if the interpreter finds a mistake, because it doesn't know that.
struct PrintedIfItFails<'a>(&'a dyn Fn() -> String);

impl Drop for PrintedIfItFails<'_> {
    fn drop(&mut self) {
        if std::thread::panicking() {
            eprintln!("{}", self.0());
        }
    }
}

#[test]
fn window_functions() {
    let (mut failed, mut simple, mut wide, mut levels, mut texts, mut searched, mut slid) = (0, 0, 0, 0, 0, 0, 0);
    for seed in 0..4000 {
        let random = &mut Random(seed);
        let schema = with_types(schema(random), &[Type::Text], random);
        let mut table = Expressions::over_table(random, &schema);
        let input = scan(&mut table, &schema);
        let plan = window_plan(&mut table, input);
        let pipelines = Pipelines::new(&plan, Hashing::default()).unwrap();
        let Kind::Rows(select) = &pipelines.kind else { panic!() };
        let Select { rows, output } = &**select;
        let order = output.order.as_ref().unwrap();
        let windows = order.windows.as_ref().unwrap();
        let printed = |pipelines: &mut dyn Iterator<Item = &Pipeline>| pipelines.map(|pipeline| pipeline.to_string()).collect::<Vec<_>>().join("list or records:\n");
        let context = || format!("seed {seed}\n{pipelines}{:?}\nrecords:\n{}", windows.levels, printed(&mut windows.records.iter().chain(&windows.lists)));
        let _printed = PrintedIfItFails(&context);
        let batch = Batch::new(&pipelines.scan.columns, &schema, random.chance(50), random);
        let mut results = Results::default();
        if batch.interpret(&rows.all, &mut results) != DONE {
            failed += 1;
            continue;
        }
        results.output.iter_mut().for_each(|row| find_texts(row, output));
        results.output.sort_by(|a, b| compare(order, a, b));
        let sorted = results.output;
        let Some(result) = check_windows(order, windows, output.width, sorted.clone(), random, &context) else {
            failed += 1;
            continue;
        };
        wide += (order.words > 2) as usize;
        levels += (windows.levels.len() > 2) as usize;
        texts += windows.levels.iter().any(|level| level.texts > 0) as usize;
        searched += !windows.searched.is_empty() as usize;
        slid += !windows.slid.is_empty() as usize;

        // Some of the functions are in the result as they are.
        let Plan::Project { input, columns } = &plan else { panic!() };
        let Plan::Window { input, kept, functions, keys } = &**input else { continue };
        // The number of the first row with the same first keys.
        let same_keys = |count: usize| -> Vec<usize> {
            let end = end_of_keys(input, keys, count);
            let is_same = |a: &[i64], b: &[i64]| key(a, end.bits) == key(b, end.bits) && order.texts[..end.texts].iter().all(|text| found(&a[text.at..]) == found(&b[text.at..]));
            (0..sorted.len()).map(|row| (0..=row).find(|other| is_same(&sorted[*other], &sorted[row])).unwrap()).collect()
        };
        for (column, place) in columns.iter().zip(&output.columns) {
            let ExprKind::Column(number) = column.kind else { continue };
            let Some(function) = number.checked_sub(kept.len()).map(|number| &functions[number]) else { continue };
            for row in 0..sorted.len() {
                if let Some(expected) = simple_window(function, &same_keys, row) {
                    assert_eq!(result[row][place.value], expected, "row {row} of {function:?}\n{}", context());
                    simple += 1;
                }
            }
        }
    }
    println!("{failed} failed, {simple} values compared, {wide} with large rows, {levels} with several levels, {texts} with text, {searched} with limits, {slid} with merged frames");
    assert!((200..2000).contains(&failed) && simple > 8000 && wide > 700 && levels > 250 && texts > 250 && searched > 200 && slid > 350);
}

/// How many bits and texts these first keys have, going by another function for the same rows.
fn end_of_keys(input: &Plan, keys: &[SortKey], count: usize) -> KeyEnd {
    let functions = vec![WindowFunction { partition: count, order: count, value: WindowValue::RowNumber }];
    let window = Plan::Window { input: Box::new(input.clone()), kept: vec![], keys: keys.to_vec(), functions };
    let plan = Plan::Project { input: Box::new(window), columns: vec![Expr::column(0, Type::Int64)] };
    let Kind::Rows(select) = Pipelines::new(&plan, Hashing::default()).unwrap().kind else { panic!() };
    select.output.order.unwrap().windows.unwrap().levels[0]
}

const PARTITIONS: usize = 64;

/// The same error, wherever it is now. Each pipeline has its own constants, so it can have several addresses.
fn found_error(address: i64) -> i64 {
    static ERRORS: Mutex<Vec<&[u8]>> = Mutex::new(vec![]);
    if address == 0 {
        return 0;
    }
    let bytes = unsafe { error_bytes(address as u64) };
    let mut all = ERRORS.lock().unwrap();
    let known = all.iter().position(|error| *error == bytes).unwrap_or_else(|| {
        all.push(bytes.to_vec().leak());
        all.len() - 1
    });
    all[known].as_ptr() as i64
}

/// Makes sure that the texts in rows of the output don't need the batch anymore.
fn find_texts(rows: &mut [i64], output: &Output) {
    let columns = output.columns.iter().filter(|column| column.ty == Type::Text).map(|column| column.value);
    let (width, texts) = output.order.as_ref().map_or_else(|| (output.width, columns.collect()), |order| (order.words, order.strings.clone()));
    for row in rows.chunks_exact_mut(width) {
        for &at in &texts {
            let text = found(&row[at..]);
            row[at..at + 2].copy_from_slice(&text);
        }
        for &at in output.order.iter().flat_map(|order| &order.errors) {
            row[at] = found_error(row[at]);
        }
    }
}

/// The numbers of the rows in a batch where none were filtered out.
static ALL_ROWS: [u32; 40] = {
    let (mut rows, mut row) = ([0; _], 0);
    while row < 40 {
        rows[row] = row as u32;
        row += 1;
    }
    rows
};

/// Everything that a `GroupState` points to.
struct Memory {
    layout: Layout,
    table: Vec<u8>,
    partitions: Vec<Vec<u8>>,
    partition_rooms: Vec<PartitionRoom>,
    hashes: Vec<u32>,
    rows: Vec<u32>,
    output: Vec<i64>,
    bound: Vec<u64>,
    new_texts: Vec<NewText>,
    better_texts: Vec<*mut Bytes>,
    text_rooms: Vec<TextRoom>,
    /// What the rooms point to.
    copies: Vec<Vec<u8>>,
    /// Those for which there was no room in the ones above.
    more_copies: Vec<Vec<u8>>,
    pieces: Vec<Vec<u64>>,
    state: Vec<GroupState>,
}

impl Memory {
    /// With room for this many groups in every place.
    fn new(layout: &Layout, cells: usize, room: usize, random: &mut Random) -> Memory {
        // Sometimes the first slots are also the only ones that hashes are mapped to.
        let bits = (room + 1).next_power_of_two().ilog2() as usize + random.below(3);
        let mut memory = Memory {
            layout: layout.clone(),
            table: vec![0; layout.size << bits],
            partitions: vec![vec![0; room * layout.size]; PARTITIONS],
            partition_rooms: vec![],
            hashes: vec![0; 48],
            // Also for the slots of a hash table.
            rows: vec![0; 2048],
            output: vec![0; room * cells],
            bound: vec![u64::MAX; cells + 8],
            new_texts: vec![],
            better_texts: vec![],
            text_rooms: vec![],
            copies: (0..4).map(|_| vec![0; random.pick(&[0, 100, 20_000]) + TEXT_SLACK]).collect(),
            more_copies: vec![],
            pieces: vec![],
            state: vec![],
        };
        let list = 40 * layout.texts.len() + 1;
        memory.new_texts = vec![NewText { text: null_mut(), room: null_mut() }; list];
        memory.better_texts = vec![null_mut(); list];
        let room = |bytes: &mut Vec<u8>| TextRoom { next: bytes.as_mut_ptr(), end: unsafe { bytes.as_mut_ptr_range().end.sub(TEXT_SLACK) } };
        memory.text_rooms = memory.copies.iter_mut().map(room).collect();
        memory.partition_rooms = memory.partitions.iter_mut().map(|groups| PartitionRoom { next: groups.as_mut_ptr(), end: groups.as_mut_ptr() }).collect();
        memory.state.push(GroupState {
            slots: memory.table.as_mut_ptr(),
            slots_end: memory.table.as_mut_ptr_range().end,
            shift: (32 - bits - random.below(8)) as u64,
            mask: (1 << bits) - 1,
            used: 0,
            strides: [0; 3],
            partitions: memory.partition_rooms.as_mut_ptr(),
            full: NOT_FULL,
            start: 0,
            partition: 0,
            partition_shift: random.pick(&[0, 7, 20, 26, 29, 31, 32]),
            partition_mask: PARTITIONS as u64 - 1,
            hashes: memory.hashes.as_mut_ptr(),
            rows: memory.rows.as_mut_ptr(),
            first: any_bound(random),
            buffered: 0,
            passed: 0,
            output: memory.output.as_mut_ptr(),
            bound: memory.bound.as_ptr(),
            text: [0; _],
            new_texts: memory.new_texts.as_mut_ptr(),
            new_text_count: 0,
            better_texts: memory.better_texts.as_mut_ptr(),
            better_text_count: 0,
            text_rooms: memory.text_rooms.as_mut_ptr(),
            text_shift: random.pick(&[30, 32]),
            strings: null_mut(),
            valid: null_mut(),
            place: 7 << PLACES_IN_MORSEL | 1000,
            left: ALL_ROWS.as_ptr(),
            pieces: null_mut(),
            pieces_end: null_mut(),
            far_pieces: null_mut(),
            piece_shift: PLACES_IN_MORSEL as u64,
            windows: null_mut(),
        });
        memory
    }

    /// Runs a pipeline that changes this. `others` is all other memory that it can use. If a partition is full, it gets some more room, and the pipeline goes on.
    fn run<I>(&mut self, pipeline: &Pipeline, nulls: bool, input: &[I], rows: usize, others: &[Range<usize>], random: &mut Random) -> u64 {
        loop {
            self.start_pieces(rows, random);
            let ranges = [others, &self.ranges()].concat();
            let status = run(pipeline, nulls, input, rows, &mut self.state, ranges, random);
            if status != DONE || self.state[0].full == NOT_FULL {
                self.state[0].start = 0;
                return status;
            }
            assert!(self.state[0].start < rows.max(self.state[0].buffered as usize) as u64);
            let partition = std::mem::replace(&mut self.state[0].full, NOT_FULL) as usize;
            let room = &mut self.partition_rooms[partition];
            assert_eq!(room.next, room.end);
            let left = (self.partitions[partition].as_ptr_range().end as usize - room.end as usize) / self.layout.size;
            assert!(left > 0, "there's room for all of them together");
            let most = random.pick(&[1, 4, 50]);
            room.end = unsafe { room.end.add((1 + random.below(most)).min(left) * self.layout.size) };
            self.keep_texts();
        }
    }

    /// Makes room for the pieces of texts that this many rows or groups can add.
    fn start_pieces(&mut self, count: usize, random: &mut Random) {
        let fields = self.layout.fields.iter().filter(|field| field.merge == Merge::Pieces).count();
        if fields > 0 {
            let (least, more) = ((fields * count * pieces::least_room(SEPARATOR.len())).div_ceil(8), random.pick(&[0, 100, 2000]));
            self.pieces.push(vec![0x5555_5555_5555_5555; least + more]);
            let start = self.pieces.last_mut().unwrap().as_mut_ptr();
            (self.state[0].pieces, self.state[0].pieces_end) = (start.cast(), unsafe { start.add(more) }.cast());
        }
    }

    /// Copies what generated code has left, as the runtime does.
    fn keep_texts(&mut self) {
        let GroupState { new_text_count, better_text_count, .. } = &mut self.state[0];
        let (new, better) = (std::mem::take(new_text_count) as usize, std::mem::take(better_text_count) as usize);
        for text in self.new_texts[..new].iter().map(|new| new.text).chain(self.better_texts[..better].iter().copied()) {
            let text = unsafe { &mut *text };
            self.more_copies.push([unsafe { text.bytes() }, &[0xef; TEXT_SLACK]].concat());
            *text = Bytes::new(&self.more_copies.last().unwrap()[..text.len()]);
        }
    }

    /// The settings that the interpreter needs as well.
    fn results(&self) -> Results {
        let GroupState { partition, partition_shift, partition_mask, place, first, .. } = self.state[0];
        Results { partition, partition_shift, partition_mask, place, bound: self.bound.clone(), first: Some(first), ..Default::default() }
    }

    /// What was appended to the output.
    fn written(&self) -> &[i64] {
        &self.output[..(self.state[0].output as usize - self.output.as_ptr() as usize) / 8]
    }

    fn ranges(&self) -> Vec<Range<usize>> {
        let all = [
            range(&self.table), range(&self.partition_rooms), range(&self.hashes), range(&self.rows), range(&self.output), range(&self.bound),
            range(&self.new_texts), range(&self.better_texts), range(&self.text_rooms), range(&ALL_ROWS),
        ];
        let others = self.partitions.iter().chain(&self.copies).chain(&self.more_copies);
        all.into_iter().chain(others.map(|memory| range(memory))).chain(self.pieces.iter().map(|memory| range(memory))).collect()
    }

    fn slots(&self) -> usize {
        self.table.len() / self.layout.size
    }

    /// The groups in the hash table, with their key.
    fn groups(&self) -> BTreeMap<Vec<i64>, Vec<i64>> {
        let groups = read(&self.layout, &self.table).into_iter().filter(|g| g[self.layout.marker] != 0).map(|g| with_found(g, &self.layout));
        let groups: Vec<_> = groups.map(|g| same_nan(&self.layout.fields, g)).map(|mut g| { let state = g.split_off(self.layout.keys); (g, state) }).collect();
        assert_eq!(groups.len(), self.state[0].used as usize);
        let map: BTreeMap<_, _> = groups.iter().cloned().collect();
        assert_eq!(map.len(), groups.len(), "a group is in several slots");
        map
    }

    fn partitions(&self) -> BTreeMap<usize, Vec<Vec<i64>>> {
        let filled = |(p, memory): (usize, &Vec<u8>)| {
            let len = self.partition_rooms[p].next as usize - memory.as_ptr() as usize;
            (len > 0).then(|| (p, read(&self.layout, &memory[..len]).into_iter().map(|g| same_nan(&self.layout.fields, with_found(g, &self.layout))).collect()))
        };
        self.partitions.iter().enumerate().filter_map(filled).collect()
    }
}

fn read(layout: &Layout, groups: &[u8]) -> Vec<Vec<i64>> {
    let field = |group: &[u8], field: &Field| {
        let bytes = &group[field.offset..];
        match field.ty {
            FieldType::Int32 => i32::from_le_bytes(*bytes.first_chunk().unwrap()) as i64,
            FieldType::Unsigned32 => u32::from_le_bytes(*bytes.first_chunk().unwrap()) as i64,
            FieldType::Int64 => i64::from_le_bytes(*bytes.first_chunk().unwrap()),
        }
    };
    groups.chunks_exact(layout.size).map(|group| layout.fields.iter().map(|f| field(group, f)).collect()).collect()
}

fn write(layout: &Layout, groups: &[Vec<i64>]) -> Vec<u8> {
    let mut bytes = vec![0; groups.len() * layout.size];
    for (group, to) in groups.iter().zip(bytes.chunks_exact_mut(layout.size)) {
        for (value, field) in group.iter().zip(&layout.fields) {
            to[field.offset..][..field.ty.width()].copy_from_slice(&value.to_le_bytes()[..field.ty.width()]);
        }
    }
    bytes
}

fn sorted(mut groups: Vec<Vec<i64>>) -> Vec<Vec<i64>> {
    groups.sort();
    groups
}

fn rows(table: &BTreeMap<Vec<i64>, Vec<i64>>) -> Vec<Vec<i64>> {
    table.iter().map(|(key, state)| [&key[..], state].concat()).collect()
}

/// What was added to a grouping: by machine code, and by the interpreter.
struct Added<'a> {
    grouping: &'a Grouping,
    /// Where the constants of all pipelines are, because groups can have their addresses.
    constants: &'a [Range<usize>],
    memory: Memory,
    expected: Results,
}

impl Added<'_> {
    fn new<'a>(grouping: &'a Grouping, constants: &'a [Range<usize>], random: &mut Random) -> Added<'a> {
        let memory = Memory::new(&grouping.merge.layout, 0, 200, random);
        let expected = memory.results();
        Added { grouping, constants, memory, expected }
    }

    /// Runs the other pipelines of the grouping, and returns the groups that are complete afterwards. `is_only` says whether the stage
    /// has no other groupings. Those would have the same keys in other partitions, so then it's always all of them.
    fn merged(self, is_only: bool, random: &mut Random, context: &dyn Fn() -> String) -> BTreeMap<Vec<i64>, Vec<i64>> {
        let Added { grouping: Grouping { partition_groups, merge, .. }, constants, memory, mut expected } = self;
        let layout = &merge.layout;
        let same_partitions = |partitions: BTreeMap<usize, Vec<Vec<i64>>>| -> BTreeMap<usize, Vec<Vec<i64>>> {
            partitions.into_iter().map(|(p, groups)| (p, groups.into_iter().map(|group| same_nan(&layout.fields, with_found(group, layout))).collect())).collect()
        };
        // From here on, none of these texts are constants of a pipeline.
        (expected.table, expected.partitions) = (same_nans(layout, &expected.table), same_partitions(expected.partitions));
        assert_eq!(memory.groups(), expected.table, "{}", context());
        assert_eq!(memory.partitions(), expected.partitions, "{}", context());

        // From the table to other partitions.
        let mut emptied = Memory::new(layout, 0, 200, random);
        let mut expected_emptied = emptied.results();
        partition_groups.interpret(Rows::Groups(&rows(&expected.table)), &mut expected_emptied).unwrap();
        let others = [constants, &memory.ranges()].concat();
        assert_eq!(emptied.run(partition_groups, false, &memory.table, memory.slots(), &others, random), DONE);
        assert_eq!([emptied.state[0].new_text_count, emptied.state[0].better_text_count], [0; 2]);
        let sort = |partitions: BTreeMap<usize, Vec<Vec<i64>>>| partitions.into_iter().map(|(p, g)| (p, sorted(g))).collect::<BTreeMap<_, _>>();
        assert_eq!(sort(emptied.partitions()), sort(same_partitions(expected_emptied.partitions)), "{}", context());

        // One partition of both, merged into another table.
        let mut merged = Memory::new(layout, 0, 400, random);
        // If the partition's number was cut off by the mask, all of the groups instead.
        let first = expected.partitions.keys().next().map_or(0, |p| *p as u64);
        let shift = memory.state[0].partition_shift;
        let whole = is_only && shift < 32 && u32::MAX as u64 >> shift < PARTITIONS as u64;
        (merged.state[0].partition, merged.state[0].partition_shift) = if whole { (first, shift) } else { (0, 32) };
        let mut expected_merged = merged.results();
        let mut inputs: Vec<(Vec<u8>, Vec<Vec<i64>>)> = vec![(memory.table.clone(), rows(&expected.table))];
        inputs.extend(expected.partitions.values().map(|groups| (write(layout, groups), groups.clone())));
        for (bytes, groups) in &inputs {
            merge.interpret(Rows::Groups(groups), &mut expected_merged).unwrap();
            merged.start_pieces(bytes.len() / layout.size, random);
            let ranges = [constants, &[range(bytes)], &texts_memory(), &memory.ranges(), &merged.ranges()].concat();
            assert_eq!(run(merge, false, bytes, bytes.len() / layout.size, &mut merged.state, ranges, random), DONE);
        }
        let result = same_nans(layout, &expected_merged.table);
        assert_eq!(merged.groups(), result, "{}", context());
        result
    }
}

fn constant_texts(grouped: &Grouped) -> Vec<Range<usize>> {
    let ways = grouped.groupings.iter().flat_map(|grouping| &grouping.next).filter_map(|(_, next)| if let Next::Rows(ways) = next { Some(ways) } else { None });
    let steps = ways.flat_map(|ways| [&ways.aggregate, &ways.aggregate_new, &ways.partition_rows]).flat_map(|pipeline| &pipeline.loops).flat_map(|l| &l.steps);
    steps.filter_map(|step| if let Step::Text { text, .. } = step { Some(text.memory()) } else { None }).collect()
}

#[test]
fn groups() {
    let (mut tested, mut with_stages, mut with_sets, mut with_texts, mut with_pieces, mut with_best, mut by_text, mut failed, mut failed_between, mut failed_later) = (0, 0, 0, 0, 0, 0, 0, 0, 0, 0);
    'queries: for seed in 0..6000 {
        let mut random = Random(seed);
        let random = &mut random;
        let schema = schema(random);
        let schema = with_types(schema, &[Type::Text], random);
        // With few different hashes, most groups aren't in their own slot.
        let mask = random.pick(&[u32::MAX, u32::MAX, 0x8010_0000, 0]);
        let plan = plan(random, &schema, true);
        let hashing = Hashing { seed: random.pick(&[0, 1, 0x9e37_79b9]), mask };
        let Ok((pipelines, schema)) = pipelines(random, &plan, &schema, hashing) else { continue };
        // If items are sorted, they have to be made first, which is up to the runtime.
        if pipelines.scan.columns.iter().any(|column| column.made.is_some()) {
            continue;
        }
        tested += 1;
        let Kind::Groups(grouped) = &pipelines.kind else { panic!() };
        let Grouped { scan, groupings, output, .. } = &**grouped;
        let stages = groupings.last().unwrap().stage + 1;
        with_stages += (stages > 1) as usize;
        with_sets += (groupings.iter().map(|grouping| grouping.rows.len()).sum::<usize>() > 1) as usize;
        with_best += groupings.iter().any(|grouping| grouping.merge.layout.fields.iter().any(|field| field.merge == Merge::Best)) as usize;
        with_pieces += groupings.iter().any(|grouping| !grouping.texts.is_empty()) as usize;
        with_texts += groupings.iter().any(|grouping| !grouping.merge.layout.texts.is_empty()) as usize;
        by_text += output.order.as_ref().is_some_and(|order| !order.texts.is_empty()) as usize;
        let context = || format!("seed {seed}, {:?}\n{pipelines}", groupings.iter().map(|grouping| &grouping.merge.layout).collect::<Vec<_>>());
        let _printed = PrintedIfItFails(&context);

        // Some batches into the tables, and the same ones into partitions.
        let constants = constant_texts(grouped);
        let mut added: Vec<Added> = groupings.iter().map(|grouping| Added::new(grouping, &constants, random)).collect();
        for _ in 0..random.below(5) {
            let nulls = random.below(2) == 0;
            let batch = Batch::new(&pipelines.scan.columns, &schema, nulls, random);
            for (Added { memory, expected, .. }, ways) in added.iter_mut().zip(scan) {
                for pipeline in [random.pick(&[&ways.aggregate, &ways.aggregate_new]), &ways.partition_rows] {
                    let status = batch.interpret(&pipeline.all, expected);
                    // Filtering first has the same result, as long as there's no bound for the first groups.
                    let left = if random.chance(50) { None } else { Some(batch.filtered(&pipelines, nulls, &[u64::MAX], random)) };
                    let actual = match &left {
                        None => memory.run(&pipeline.all, nulls, &batch.columns, batch.rows, &batch.memory(), random),
                        Some(Ok(left)) => {
                            memory.state[0].left = left.left.as_ptr();
                            let others = [left.memory(), vec![range(&left.left)]].concat();
                            memory.run(&pipeline.left, nulls, &left.columns, left.rows, &others, random)
                        }
                        Some(Err(status)) => *status,
                    };
                    assert_eq!(actual, status, "{}", context());
                    if status != DONE {
                        failed += 1;
                        continue 'queries;
                    }
                    memory.keep_texts();
                }
                // The next batch comes after this one in the table.
                (memory.state[0].place, expected.place) = (memory.state[0].place + 40, expected.place + 40);
            }
        }

        // At one of the stages, the sums become much larger.
        // A later one may rely on a total being a single row.
        let has_total = groupings[..groupings.len() - 1].iter().any(|grouping| grouping.is_total);
        let (large, times) = (if has_total { 0 } else { random.below(stages) }, times(random, schema.facts.most_rows));
        for (number, grouping) in groupings.iter().enumerate() {
            let layout = &grouping.merge.layout;
            let is_only = groupings.iter().filter(|other| other.stage == grouping.stage).count() == 1;
            let times = if grouping.stage == large { times } else { 1 };
            // Others only get groups from those before them.
            let groups = added.remove(0).merged(is_only, random, &context);
            let groups: Vec<_> = rows(&groups).iter().map(|group| with_whole_texts(repeated(group, layout, &[], times), layout)).collect();
            for rows in &grouping.rows {
                failed_later += !check_output(rows, output, &groups, random, &context) as usize;
            }
            for (to, way) in &grouping.next {
                let Added { memory, expected, grouping, .. } = &mut added[to - number - 1];
                let Next::Rows(ways) = way else {
                    // That's up to the runtime.
                    assert!(grouping.is_total);
                    continue;
                };
                // Some of them into the table, and the others into partitions.
                for groups in groups.chunks(1 + random.below(40)) {
                    let pipeline = random.pick(&[&ways.aggregate, &ways.aggregate_new, &ways.partition_rows]);
                    let status = status(pipeline.interpret(Rows::Groups(groups), expected));
                    // With empty slots in between.
                    let mut slots = groups.to_vec();
                    for _ in 0..random.below(80) {
                        slots.insert(random.below(slots.len() + 1), vec![0; layout.fields.len()]);
                    }
                    let bytes = write(layout, &slots);
                    let others = [&constants[..], &[range(&bytes)], &texts_memory()].concat();
                    assert_eq!(memory.run(pipeline, false, &bytes, slots.len(), &others, random), status, "{}", context());
                    if status != DONE {
                        failed_between += 1;
                        continue 'queries;
                    }
                    assert_eq!(memory.state[0].buffered as usize, groups.len());
                    // The texts stay where they are.
                    assert_eq!([memory.state[0].new_text_count, memory.state[0].better_text_count], [0; 2]);
                }
            }
        }
    }
    println!(
        "{tested} queries, {with_stages} with several stages, {with_sets} with several sets of keys, {with_texts} with texts, {with_pieces} that put them together, {with_best} with a best row, {by_text} that sort by them, {failed} that failed, {failed_between} \
         between two stages, and {failed_later} at the end"
    );
    assert!(tested > 3000 && with_stages > 1000 && with_sets > 500 && with_texts > 500 && with_pieces > 200 && with_best > 500 && by_text > 200 && (400..3000).contains(&failed) && failed_between > 50 && failed_later > 100);
}

/// Values and counts only take 32 bits, and sums a single number, if the table's statistics prove that it's enough.
#[test]
fn layouts() {
    let types = |rows, max, sql: &str| {
        let column = |nullable, max: i64| Column::new(Type::Int64, Bounds { min: -max, max, nullable });
        let columns = vec![column(false, i64::MAX), column(true, max), column(false, max), Column::any(Type::Text, false), Column::any(Type::Text, true)];
        let schema = Schema::new(["k", "n", "v", "s", "t"], Facts::exact(rows, columns));
        let query = parse(sql, |_| Ok::<_, Error>(schema.clone())).unwrap();
        let pipelines = Pipelines::new(&query.plan, Hashing::default())?;
        let Kind::Groups(grouped) = &pipelines.kind else { panic!() };
        let layout = &grouped.groupings.last().unwrap().merge.layout;
        Ok::<_, Error>((layout.fields.iter().map(|f| f.ty).collect::<Vec<_>>(), layout.size))
    };
    use FieldType::{Int32, Int64, Unsigned32};
    let sql = "SELECT k, sum(v), count(*) FROM t GROUP BY k";
    let (few, many) = (u32::MAX as usize, 1 << 32);
    assert_eq!(types(few, 1 << 31, sql).unwrap(), (vec![Int64, Int64, Unsigned32], 24));
    assert_eq!(types(few, (1 << 31) + 1, sql).unwrap(), (vec![Int64, Int64, Int64, Unsigned32], 32));
    assert_eq!(types(many, (1 << 31) - 1, sql).unwrap(), (vec![Int64, Int64, Int64], 24));
    assert!(matches!(types(many, 1 << 31, sql), Err(Error::Unsupported(_))));
    // A tag is needed for keys that can be null, and to tell whether a slot is taken.
    assert_eq!(types(few, 1, "SELECT n, count(*) FROM t GROUP BY n").unwrap(), (vec![Unsigned32, Int32, Unsigned32], 12));
    assert_eq!(types(few, 1, "SELECT k, sum(n) FROM t GROUP BY k").unwrap(), (vec![Unsigned32, Int64, Unsigned32, Int64], 24));
    // Unless the filter removes the nulls.
    assert_eq!(types(few, 1, "SELECT n, sum(n) FROM t WHERE n <> 0 GROUP BY n").unwrap(), (vec![Unsigned32, Int32, Int64], 16));
    // Keys that can be calculated from others aren't stored, and several aggregates can share their numbers.
    assert_eq!(types(few, 9, "SELECT v - 1, v, k * v, count(*) FROM t GROUP BY v - 1, v, k * v, k").unwrap(), (vec![Int32, Int64, Unsigned32], 16));
    assert_eq!(types(few, 9, "SELECT v - 1, v - 2, count(*) FROM t GROUP BY v - 1, v - 2").unwrap(), (vec![Int32, Int32, Unsigned32], 12));
    let shared = "SELECT k, sum(v), sum(v + 1), sum(7 - 2 * v), avg(v), count(v), count(*) FROM t GROUP BY k";
    assert_eq!(types(few, 9, shared).unwrap(), (vec![Int64, Int64, Unsigned32], 24));
    let shared = "SELECT k, sum(n), avg(n * 2), count(n), count(n * v), count(5 - n) FROM t GROUP BY k";
    assert_eq!(types(few, 9, shared).unwrap(), (vec![Unsigned32, Int64, Unsigned32, Int64], 24));
    // The distance from the smallest or largest possible value also says whether there are any.
    assert_eq!(types(few, 9, "SELECT v, min(n), max(n) FROM t GROUP BY v").unwrap(), (vec![Unsigned32, Int32, Unsigned32, Unsigned32], 16));
    assert_eq!(types(few, 9, "SELECT v, max(k) FROM t GROUP BY v").unwrap(), (vec![Unsigned32, Int32, Int64], 16));
    // With text in the key, the hash comes first. The largest and smallest texts don't need a count.
    assert_eq!(types(few, 9, "SELECT s, count(*) FROM t GROUP BY s").unwrap(), (vec![Unsigned32, Int64, Int64, Unsigned32], 24));
    assert_eq!(types(few, 9, "SELECT t, v FROM t GROUP BY t, v").unwrap(), (vec![Unsigned32, Unsigned32, Int64, Int64, Int32], 32));
    assert_eq!(types(few, 9, "SELECT v, max(t), count(*) FROM t GROUP BY v").unwrap(), (vec![Int32, Int64, Int64, Int64, Unsigned32], 32));
    // The number of different values is never 0 either, unless some of them are null, or there are several counts.
    assert_eq!(types(few, 9, "SELECT v, count(DISTINCT k) FROM t GROUP BY v").unwrap(), (vec![Int32, Unsigned32], 8));
    assert_eq!(types(few, 9, "SELECT v, count(DISTINCT n) FROM t GROUP BY v").unwrap(), (vec![Unsigned32, Int32, Unsigned32], 12));
    assert_eq!(types(few, 9, "SELECT v, count(DISTINCT n), count(*) FROM t GROUP BY v").unwrap(), (vec![Int32, Unsigned32, Unsigned32], 12));
    assert_eq!(types(few, 9, "SELECT v, count(DISTINCT k), count(DISTINCT s), count(*) FROM t GROUP BY v").unwrap(), (vec![Unsigned32, Int32, Unsigned32, Unsigned32, Unsigned32], 20));
    assert_eq!(types(few, 9, "SELECT count(DISTINCT k) FROM t").unwrap(), (vec![Unsigned32, Unsigned32], 8));
}
