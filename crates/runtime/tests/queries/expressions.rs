//! Random expressions over all types, compared with DuckDB. They have to fail in exactly the same cases.
//!
//! Where we don't do the same as DuckDB, its version of the query says so explicitly.

use crate::{common::*, memory::table};
use compiler::{
    DAY,
    Error::{DivisionByZero, NotConverted, OutOfRange, SumOverflow, TooLarge},
};
use runtime::{Error::Compiler, Filtering, MemoryColumn, MemoryTable, Options, Type, Value};
use std::{
    panic::{AssertUnwindSafe, catch_unwind},
    sync::atomic::{AtomicUsize, Ordering::Relaxed},
};

const UNUSUAL: [f64; 16] = [
    0.0, -0.0, 0.1, 0.5, 1.5, 2.5, -2.5, 7.0, 1e30, -1e-30, 3e38, 2147483647.5, f64::INFINITY, f64::NEG_INFINITY, f64::NAN, -f64::NAN,
];

/// The float that a random number stands for.
fn float(name: &str, number: i64, ty: Type) -> i64 {
    let float = match &name[1..] {
        "_few" => number as f64 / 4.0,
        "_any" => number as f64 / 2f64.powi(30 + (number % 50) as i32) * if number % 3 == 0 { -1.0 } else { 1.0 },
        _ => UNUSUAL[number as usize],
    };
    if ty == Type::Float32 { (float as f32).to_bits() as i32 as i64 } else { float.to_bits() as i64 }
}

/// Columns with numbers that are small, or large enough for calculations to fail now and then, and some
/// that are as large as possible.
fn columns(rows: usize, random: &mut Random) -> Vec<TestColumn> {
    const DECIMAL: fn(u8, u8) -> Type = |digits, scale| Type::Decimal { digits, scale };
    let kinds = [
        ("i_tiny", Type::Int32, (-3, 3)),
        ("i_small", Type::Int32, (0, 2000)),
        ("i_medium", Type::Int32, (-47_000, 47_000)),
        ("i_any", Type::Int32, (i32::MIN as i64, i32::MAX as i64)),
        ("i_sorted", Type::Int32, (0, 0)),
        ("b_small", Type::Int64, (-100, 100)),
        ("b_large", Type::Int64, (1 << 35, 1 << 42)),
        ("b_any", Type::Int64, (i64::MIN, i64::MAX)),
        ("price", DECIMAL(15, 2), (1, 10_000_000)),
        ("discount", DECIMAL(15, 2), (0, 10)),
        ("dec4", DECIMAL(4, 1), (-9999, 9999)),
        ("dec9", DECIMAL(9, 3), (-999_999_999, 999_999_999)),
        ("dec18", DECIMAL(18, 4), (-999_999_999_999_999_999, 999_999_999_999_999_999)),
        ("day", Type::Date, (8000, 11_000)),
        ("time", Type::Timestamp, (8000 * DAY, 11_000 * DAY)),
        ("time_any", Type::Timestamp, (-700_000 * DAY, 2_900_000 * DAY)),
        ("nano", Type::TimestampNs, (8000 * DAY * 1000, 11_000 * DAY * 1000)),
        ("nano_any", Type::TimestampNs, (2 - i64::MAX, i64::MAX - 1)),
        ("flag", Type::Boolean, (0, 1)),
        // Numbers with few digits, whose sums are the same in any order.
        ("d_few", Type::Float64, (-4_000_000, 4_000_000)),
        ("f_few", Type::Float32, (-10_000, 10_000)),
        // Any digits, and different sizes.
        ("d_any", Type::Float64, (1, i64::MAX)),
        ("f_any", Type::Float32, (1, i64::MAX)),
        // Many of these have rules of their own.
        ("d_odd", Type::Float64, (0, UNUSUAL.len() as i64 - 1)),
        ("f_odd", Type::Float32, (0, UNUSUAL.len() as i64 - 1)),
    ];
    let mut columns = vec![];
    for (name, ty, (min, max)) in kinds {
        for nulls in [0, 20] {
            let mut value = |row: usize| {
                let extreme = random.below(rows.max(20)) == 0;
                let any = min as i128 + random.next() as i128 % (max as i128 - min as i128 + 1);
                match name {
                    "i_sorted" => row as i64 / 3,
                    _ if extreme => *random.pick(&[min, max]),
                    _ => any as i64,
                }
            };
            let values = (0..rows).map(&mut value);
            let values: Vec<i64> = values.map(|value| if ty.is_float() { float(name, value, ty) } else { value }).collect();
            let values = values.into_iter().map(|value| (random.below(100) >= nulls).then_some(value)).collect();
            columns.push(TestColumn::new(format!("{name}{}", if nulls > 0 { "_n" } else { "" }), ty, values, nulls > 0));
        }
    }
    columns
}

/// An expression for both engines.
#[derive(Clone, Debug)]
struct Sql {
    ours: String,
    duckdb: String,
    ty: Type,
    /// Whether calculating it could fail for some values.
    can_fail: bool,
    /// Whether we check for something that never happens here, such as a text of more than 1 GB. In a filter, that's the same as if it could fail: it comes after
    /// everything that can't, in the order in which it's written.
    is_checked: bool,
    /// Has 128 bits in DuckDB, because it's made from a sum.
    huge: bool,
    is_constant: bool,
    /// The columns that decide whether it's null, unless it also depends on their values.
    columns: Option<Vec<String>>,
    /// What it's made of that could fail.
    fallible_parts: Vec<Sql>,
    /// What to compare with a constant, if this is made by adding or multiplying other constants. We move these to the other side, so that only the rest can fail, and
    /// the second part says whether it could. DuckDB does that as well, but not always, so it gets this with 128 bits.
    moved: Option<(String, bool)>,
    /// Compares a moment that can fail with a constant. We move that to the other side, so it doesn't fail. DuckDB
    /// often does the same, but not if it only tries to calculate it.
    is_moved: bool,
    /// For conditions in a filter, where a row that `AND` or `OR` have decided can't fail in what comes after
    /// that. DuckDB does the same, but it may change the order.
    guarded: Option<String>,
    /// The two sides of an `AND`.
    both: Option<Box<[Sql; 2]>>,
    /// For sums, if constants are added at the end: the rest with 128 bits. Then they can't fail.
    exact: Option<String>,
    /// Whether the last digits of a float can be different in DuckDB. Then nothing else is calculated with it.
    rounded: bool,
}

impl Sql {
    fn new(text: impl Into<String>, ty: Type) -> Sql {
        let text = text.into();
        Sql { ours: text.clone(), duckdb: text, ty, can_fail: false, is_checked: false, huge: false, is_constant: false, columns: Some(vec![]), fallible_parts: vec![], moved: None, is_moved: false, guarded: None, both: None, exact: None, rounded: false }
    }

    fn column(name: &str, ty: Type) -> Sql {
        Sql { columns: Some(vec![name.into()]), ..Sql::new(name, ty) }
    }

    fn constant(text: impl Into<String>, ty: Type) -> Sql {
        Sql { is_constant: true, ..Sql::new(text, ty) }
    }

    /// Made from others by putting their text into a pattern, in place of `{}`.
    fn of(pattern: &str, parts: &[&Sql], ty: Type) -> Sql {
        let fill = |text: fn(&Sql) -> &str| parts.iter().fold(pattern.to_string(), |sql, part| sql.replacen("{}", text(part), 1));
        Sql {
            can_fail: parts.iter().any(|part| part.can_fail),
            is_checked: parts.iter().any(|part| part.is_checked),
            is_constant: parts.iter().all(|part| part.is_constant),
            huge: parts.iter().any(|part| part.huge),
            rounded: parts.iter().any(|part| part.rounded),
            columns: parts.iter().map(|part| part.columns.clone()).collect::<Option<Vec<_>>>().map(|columns| columns.concat()),
            fallible_parts: parts.iter().flat_map(|part| part.fallible()).collect(),
            ..Sql { ours: fill(|part| &part.ours), duckdb: fill(|part| &part.duckdb), ..Sql::new("", ty) }
        }
    }

    /// Makes DuckDB fail if the number doesn't fit in 64 bits with this many digits after the point.
    fn fits(self, scale: u8) -> Sql {
        let with_point = |digits: String| {
            let (whole, fraction) = digits.split_at(digits.len() - scale as usize);
            if scale == 0 { digits } else { format!("{whole}.{fraction}") }
        };
        let [min, max] = [i64::MIN, i64::MAX].map(|limit| with_point(format!("{:0>20}", limit.unsigned_abs())));
        let error = if scale > 0 || matches!(self.ty, Type::Decimal { .. }) { DECIMAL_LIMIT } else { "error('more than 64 bits')" };
        let duckdb = format!("(CASE WHEN {0} NOT BETWEEN -{min} AND {max} THEN {error} ELSE {0} END)", self.duckdb);
        Sql { duckdb, can_fail: true, ..self }
    }

    /// Where only a comparison with a constant needs it. What isn't [`moved`](Sql::moved) is calculated as it's written, also in DuckDB, because that doesn't look into
    /// lists.
    fn next_to_constant(self) -> Sql {
        match self.moved.clone() {
            Some((duckdb, can_fail)) => Sql { duckdb, can_fail, ..self },
            None if self.can_fail => Sql { duckdb: format!("([{}])[1]", self.duckdb), ..self },
            None => self,
        }
    }

    /// See [`Sql::moved`].
    fn to_compare(&self) -> (String, bool) {
        self.moved.clone().unwrap_or_else(|| (format!("({})::HUGEINT", self.duckdb), self.can_fail))
    }

    fn can_fail_or_is_checked(&self) -> bool {
        self.can_fail || self.is_checked
    }

    fn is_whole(&self) -> bool {
        matches!(self.ty, Type::Int32 | Type::Int64)
    }

    /// DuckDB prints the first kind of zero that was in a group, and we always the one without a sign.
    fn without_sign_of_zero(self) -> Sql {
        if !self.ty.is_float() {
            return self;
        }
        Sql { duckdb: format!("(CASE WHEN {0} = 0 THEN 0::{1} ELSE {0} END)", self.duckdb, self.ty), ..self }
    }

    /// Two conditions, of which the second one only matters where the first one is this.
    fn guarded(pattern: &str, [left, right]: [Sql; 2], decided: bool) -> Sql {
        let [l, r] = [&left, &right].map(|side| side.guarded.as_ref().unwrap_or(&side.duckdb));
        let guarded = if decided { format!("(CASE WHEN {l} THEN true ELSE {r} END)") } else { format!("(CASE WHEN {l} THEN {r} ELSE false END)") };
        let sql = Sql { columns: None, guarded: Some(guarded), huge: false, ..Sql::of(pattern, &[&left, &right], Type::Boolean) };
        Sql { both: (!decided).then(|| Box::new([left, right])), ..sql }
    }

    /// Splits it at every `AND` that isn't inside of something else.
    fn conjuncts(self) -> Vec<Sql> {
        match self.both {
            Some(both) => both.into_iter().flat_map(Sql::conjuncts).collect(),
            None => vec![self],
        }
    }

    /// Whether it's null. DuckDB sometimes calculates the value for that, which can fail, and we only do if we check something.
    fn is_null(&self) -> Option<String> {
        let nulls = |columns: &Vec<String>| columns.iter().map(|column| format!("{column} IS NULL OR ")).collect::<String>() + "false";
        self.columns.as_ref().map(nulls)
    }

    /// The part itself, and what it's made of, as far as it could fail.
    fn fallible(&self) -> Vec<Sql> {
        let mut all = self.fallible_parts.clone();
        if self.can_fail {
            all.push(Sql { fallible_parts: vec![], ..self.clone() });
        }
        all
    }

    /// A condition for DuckDB that says whether calculating it fails. `None` if we make it fail with a function, or if
    /// it isn't clear whether something is null because of that.
    fn fails(&self) -> Option<String> {
        let fails = |part: &Sql| {
            let is_null = part.is_null().filter(|_| !part.is_moved && !part.duckdb.contains("error("))?;
            Some(format!("(TRY({}) IS NULL AND NOT ({is_null})) OR ", part.duckdb))
        };
        self.fallible().iter().map(fails).collect::<Option<String>>().map(|all| all + "false")
    }

    /// The same as a column of a subquery. Its text stays what it's calculated from, because many rules here depend on that, but gets
    /// something that [`Input`] can find and replace with the name.
    fn named(&self, name: &str) -> Sql {
        let ours = match self.ours.strip_suffix(')') {
            Some(start) => format!("{start} /*{name}*/)"),
            None => format!("{} /*{name}*/", self.ours),
        };
        Sql { ours, both: None, ..self.clone() }
    }

    /// Whether it's just a column of the table.
    fn is_plain(&self) -> bool {
        self.columns.as_ref().is_some_and(|columns| *columns == [self.ours.clone()])
    }

    /// Whether it has a constant in it, or something that looks like one.
    fn has_constant(&self) -> bool {
        self.ours.split([' ', '(', ')']).any(|word| word.parse::<f64>().is_ok())
    }

    /// Whether several of these can be multiplied in any order without failing.
    fn is_small(&self) -> bool {
        let is_small = |name: &String| ["i_tiny", "b_small", "discount", "price"].iter().any(|small| name.starts_with(small));
        let has_large_constant = ["2147483647", "3000000000"].iter().any(|large| self.ours.contains(large));
        !has_large_constant && self.ours.matches("price").count() < 2 && self.columns.as_ref().is_some_and(|columns| columns.iter().all(is_small))
    }

    fn scale(&self) -> u8 {
        if let Type::Decimal { scale, .. } = self.ty { scale } else { 0 }
    }

    fn digits(&self) -> (u8, u8) {
        match self.ty {
            Type::Int32 => (10, 0),
            Type::Int64 => (19, 0),
            Type::Decimal { digits, scale } => (digits, scale),
            _ => panic!("{} is not a number", self.ours),
        }
    }
}

/// `FROM` and `WHERE`. In our version, some of it can be in subqueries. DuckDB always gets the query without them.
struct Input {
    /// Comes before everything else.
    with: String,
    ours: String,
    duckdb: String,
    /// The columns of subqueries, as they are in other expressions, and with their names.
    names: Vec<(String, String)>,
    has_filter: bool,
    can_fail: bool,
}

/// Puts names in place of what they stand for. Later ones can be made from earlier ones.
fn with_names(sql: &str, names: &[(String, String)]) -> String {
    names.iter().rev().fold(sql.to_string(), |sql, (text, name)| sql.replace(text, name))
}

impl Input {
    /// Our version of the whole query.
    fn finish(&self, sql: &str) -> String {
        format!("{}{}", self.with, with_names(sql, &self.names))
    }
}

/// Makes random expressions over some columns, or over the keys and aggregates of a group.
struct Expressions<'a> {
    random: &'a mut Random,
    columns: Vec<Sql>,
    /// Numbers that were used before. They are used again, also where a failure matters in other rows.
    earlier: Vec<Sql>,
}

fn is_number(ty: Type) -> bool {
    matches!(ty, Type::Int32 | Type::Int64 | Type::Decimal { .. })
}

fn left_as_float(value: Sql) -> Sql {
    Sql::of("CAST({} AS DOUBLE)", &[&value], Type::Float64)
}

impl Expressions<'_> {
    fn chance(&mut self, percent: usize) -> bool {
        self.random.below(100) < percent
    }

    fn pattern(&mut self, options: &[&'static str]) -> &'static str {
        options[self.random.below(options.len())]
    }

    fn column(&mut self, wanted: impl Fn(Type) -> bool) -> Option<Sql> {
        let columns: Vec<Sql> = self.columns.iter().filter(|c| wanted(c.ty)).cloned().collect();
        (!columns.is_empty()).then(|| self.random.pick(&columns).clone())
    }

    fn number_constant(&mut self) -> Sql {
        match self.random.below(10) {
            0 => Sql::constant("2147483647", Type::Int32),
            1 => Sql::constant("3000000000", Type::Int64),
            2 => Sql::constant("(-7)", Type::Int32),
            3 => Sql::constant("1.5", Type::Decimal { digits: 2, scale: 1 }),
            4 => Sql::constant("0.05", Type::Decimal { digits: 3, scale: 2 }),
            _ => Sql::constant(self.random.below(12).to_string(), Type::Int32),
        }
    }

    /// A column that goes through text, with or without something after it. Rarely, and only if this isn't already a part of something small.
    fn from_text(&mut self, wanted: impl Fn(Type) -> bool, depth: usize) -> Option<Sql> {
        let is_long = |ty| matches!(ty, Type::Decimal { digits: 19.., .. });
        let column = if depth > 0 && self.chance(7) { self.column(|ty| wanted(ty) && !is_long(ty)) } else { None };
        let column = column.filter(|column| !column.is_constant && !column.huge && !column.can_fail && !["_odd", "nan"].iter().any(|name| column.ours.contains(name)))?;
        let ty = column.ty;
        if self.chance(50) {
            // It never does, but nobody knows that before.
            return Some(Sql { can_fail: true, ..Sql::of(&format!("CAST(({{}}::TEXT) AS {ty})"), &[&column], ty) });
        }
        let after = self.pattern(&["", "0", "x", "7 and more that is no number", ":59"]);
        // We don't know that dates in texts are never too far away to compare them with a timestamp.
        Some(Sql { columns: None, is_checked: !ty.is_float() && !is_number(ty), ..Sql::of(&format!("TRY_CAST(({{}} || '{after}') AS {ty})"), &[&column], ty) })
    }

    fn number(&mut self, depth: usize) -> Sql {
        if !self.earlier.is_empty() && self.chance(20) {
            return self.random.pick(&self.earlier).clone();
        }
        let number = self.new_number(depth);
        self.earlier.push(number.clone());
        number
    }

    fn new_number(&mut self, depth: usize) -> Sql {
        if let Some(number) = self.from_text(is_number, depth) {
            return number;
        }
        if depth == 0 || self.chance(30) {
            let column = if self.chance(80) { self.column(is_number) } else { None };
            return column.unwrap_or_else(|| self.number_constant());
        }
        match self.random.below(21) {
            14 | 15 => self.part_of_day(depth - 1),
            18 if self.columns.iter().any(|column| column.ty == Type::Text) => {
                let (text, other) = (self.text(1), self.text(0));
                let pattern = self.pattern(&["length({})", "position('1' in {})", "strpos({}, '-')", "strpos({}, {2})"]);
                if text.is_constant || text.duckdb == other.duckdb {
                    return self.number(depth - 1);
                }
                let number = if pattern.contains("{2}") { Sql::of(&pattern.replace("{2}", "{}"), &[&text, &other], Type::Int64) } else { Sql::of(pattern, &[&text], Type::Int64) };
                Sql { huge: false, ..number }
            }
            19 => {
                let value = self.number(depth - 1);
                if value.is_constant || value.huge {
                    return value;
                }
                // It's two comparisons with 0.
                Sql::of("sign({})", &[&value.next_to_constant()], Type::Int32)
            }
            20 => {
                let [left, right] = [self.number(depth - 1), self.number(depth - 1)];
                // Others would get another type. DuckDB looks at constants before it looks at any rows.
                if left.ty != right.ty || left.huge || right.huge || left.is_constant || right.is_constant || left.ours == right.ours {
                    return left;
                }
                Sql { columns: None, can_fail: left.can_fail || right.can_fail, ..Sql::of(self.pattern(&["greatest({}, {})", "least({}, {})", "least({}, NULL, {})"]), &[&left, &right], left.ty) }
            }
            16 => {
                let value = self.number(depth - 1);
                if value.is_constant {
                    return value;
                }
                // Comparing it with a constant means two comparisons without it.
                let (moved, can_fail) = value.to_compare();
                Sql { can_fail: true, moved: value.is_whole().then(|| (format!("abs({moved})"), can_fail)), ..Sql::of("abs({})", &[&value], value.ty) }
            }
            17 => {
                let value = self.number(depth - 1);
                self.rounded(value)
            }
            0 => {
                let value = self.number(depth - 1);
                let (ty, scale) = (value.ty, value.scale());
                let (moved, can_fail) = value.to_compare();
                let result = Sql { can_fail: true, moved: value.is_whole().then(|| (format!("(-{moved})"), can_fail)), ..Sql::of("(-{})", &[&value], ty) };
                if value.huge || value.digits().0 > 18 && ty != Type::Int64 { result.fits(scale) } else { result }
            }
            1 => self.cast(depth),
            2 => {
                let (Some(day), Some(other)) = (self.column(|ty| ty == Type::Date), self.column(|ty| ty == Type::Date)) else {
                    return self.number(depth - 1);
                };
                // DuckDB doesn't calculate `day - day`, nor what's multiplied with it.
                if self.chance(50) && day.duckdb != other.duckdb {
                    return Sql::of("({} - {})", &[&day, &other], Type::Int64);
                }
                // DuckDB doesn't have this cast.
                let duckdb = format!("({} - DATE '1970-01-01')::INTEGER", day.duckdb);
                Sql { duckdb, ..Sql::of("CAST({} AS INTEGER)", &[&day], Type::Int32) }
            }
            3 => {
                let op = *self.random.pick(&["//", "%"]);
                let [left, right] = [self.number(depth - 1), if self.chance(40) { self.number_constant() } else { self.number(depth - 1) }];
                self.division(op, left, right)
            }
            4 => {
                let value = self.float(depth - 1);
                if value.is_constant {
                    return self.number(depth - 1);
                }
                let types = [("INTEGER", Type::Int32), ("BIGINT", Type::Int64), ("DECIMAL(9, 2)", Type::Decimal { digits: 9, scale: 2 }), ("DECIMAL(18, 0)", Type::Decimal { digits: 18, scale: 0 })];
                let (name, ty) = *self.random.pick(&types);
                self.maybe_null(Sql { can_fail: true, ..Sql::of(&format!("CAST({{}} AS {name})"), &[&value], ty) }, &value)
            }
            _ => {
                let op = *self.random.pick(&["+", "-", "*", "*"]);
                let left = self.number(depth - 1);
                let right = if self.chance(30) { self.number_constant() } else { self.number(depth - 1) };
                self.arithmetic(op, left, right)
            }
        }
    }

    /// With fewer digits.
    fn rounded(&mut self, value: Sql) -> Sql {
        // DuckDB's have up to 38 digits, and what we do first can have too many.
        if value.is_constant || value.huge || matches!(value.ty, Type::Decimal { digits: 19.., .. }) {
            return value;
        }
        let ((digits, scale), is_decimal) = (value.digits(), matches!(value.ty, Type::Decimal { .. }));
        let whole = if is_decimal { Type::Decimal { digits, scale: 0 } } else { value.ty };
        match self.random.below(4) {
            0 | 1 if is_decimal => Sql::of(self.pattern(&["floor({})", "ceil({})", "ceiling({})", "trunc({})"]), &[&value], whole),
            0 | 1 => Sql::of("trunc({})", &[&value], whole),
            2 if !is_decimal => Sql { ours: format!("round({})", value.ours), ..value },
            2 => Sql::of("round({})", &[&value], whole),
            _ => {
                let places = self.random.below(6) as i32 - 2;
                let kept = (places.max(0) as u8).min(scale);
                let ty = if is_decimal { Type::Decimal { digits: (digits + (scale == 0) as u8).min(38), scale: kept } } else { value.ty };
                // Multiplying by a power of 10 at the end is what can fail.
                let moved = (!is_decimal).then(|| (format!("round(({})::HUGEINT, {places})", value.duckdb), value.can_fail));
                Sql { can_fail: value.can_fail || places < 0, moved, ..Sql::of(&format!("round({{}}, {places})"), &[&value], ty) }
            }
        }
    }

    /// Fails if the right side is 0.
    fn division(&mut self, op: &str, mut left: Sql, mut right: Sql) -> Sql {
        let is_integer = |sql: &Sql| matches!(sql.ty, Type::Int32 | Type::Int64);
        // DuckDB calculates constants before it looks at any rows.
        if left.is_constant || right.ours == "0" || left.ours == right.ours || op == "//" && !(is_integer(&left) && is_integer(&right)) {
            return left;
        }
        // Together, they may have too many digits for its decimals, so it calculates with floats.
        if (left.huge || right.huge) && left.scale() != right.scale() {
            return left;
        }
        [left, right] = Self::with_same_scale([left, right]);
        let (l, r) = (left.digits(), right.digits());
        let ty = match (left.ty, right.ty) {
            (Type::Int32, Type::Int32) => Type::Int32,
            _ if is_integer(&left) && is_integer(&right) => Type::Int64,
            _ => {
                let scale = l.1.max(r.1);
                Type::Decimal { digits: (scale + (l.0 - l.1).max(r.0 - r.1)).min(38), scale }
            }
        };
        Sql { can_fail: true, ..Sql::of(&format!("({{}} {op} {{}})"), &[&left, &right], ty) }
    }

    /// One that has the same bits in DuckDB.
    fn float(&mut self, depth: usize) -> Sql {
        if let Some(float) = self.from_text(|ty| ty.is_float(), depth) {
            return float;
        }
        if depth == 0 || self.chance(30) {
            let column = if self.chance(85) { self.column(|ty| ty.is_float()) } else { None };
            return column.unwrap_or_else(|| self.float_constant());
        }
        let boolean = |sql: &Sql| sql.ty == Type::Boolean;
        match self.random.below(14) {
            10 if self.chance(30) => {
                let number = self.number(depth - 1);
                if number.is_constant || number.huge || !matches!(number.ty, Type::Int32 | Type::Int64) {
                    return self.float(depth - 1);
                }
                Sql::of(self.pattern(&["floor({})", "ceil({})"]), &[&number], Type::Float64)
            }
            10 => {
                let value = self.float(depth - 1);
                Sql::of(self.pattern(&["abs({})", "floor({})", "ceil({})", "trunc({})", "round({})"]), &[&value], value.ty)
            }
            12 | 13 => {
                let [left, right] = [self.float(depth - 1), self.float(depth - 1)];
                if left.ty != right.ty || left.is_constant || right.is_constant || left.ours == right.ours {
                    return left;
                }
                // For 32 bits, DuckDB forgets the sign of a zero. PostgreSQL doesn't, and neither do we.
                Sql { columns: None, ..Sql::of(self.pattern(&["(greatest({}, {}) + 0)", "(least({}, {}) + 0)"]), &[&left, &right], left.ty) }
            }
            11 => {
                let (value, places) = (self.float(depth - 1), self.random.below(9) as i32 - 3);
                let sql = Sql::of(&format!("round({{}}, {places})"), &[&value], value.ty);
                // If there's no room for that many digits, it still calculates, and the last digit can be wrong. That can also happen with numbers that are so large
                // that all of them are whole.
                let size = format!("abs({}::DOUBLE)", value.duckdb);
                let has_room = format!("{size} {} 1e{} < 9007199254740992", if places < 0 { "/" } else { "*" }, places.abs());
                let exact = format!("WHEN {size} >= 9007199254740992 THEN round({}::HUGEINT, {places})::{}", value.duckdb, value.ty);
                let duckdb = format!("(CASE WHEN NOT ({has_room}) THEN {} {} ELSE {} END)", value.duckdb, if places < 0 { &exact } else { "" }, sql.duckdb);
                Sql { duckdb, ..sql }
            }
            0 => {
                let value = self.float(depth - 1);
                Sql::of("(-{})", &[&value], value.ty)
            }
            1 => {
                let value = if self.chance(50) { self.float(depth - 1) } else { self.number_for_floats() };
                Sql::of("CAST({} AS DOUBLE)", &[&value], Type::Float64)
            }
            2 => {
                let value = if self.chance(50) { self.float(depth - 1) } else { self.number_for_floats() };
                self.maybe_null(Sql { can_fail: value.can_fail || value.ty == Type::Float64, ..Sql::of("CAST({} AS FLOAT)", &[&value], Type::Float32) }, &value)
            }
            3 => {
                let [left, right] = [self.number_for_floats(), self.number_for_floats()];
                // With decimals, we only round once.
                let rounded = [&left, &right].iter().any(|side| side.scale() > 0 || boolean(side));
                if rounded || left.is_constant && right.is_constant { left_as_float(left) } else { Sql::of("({} / {})", &[&left, &right], Type::Float64) }
            }
            _ => {
                let op = *self.random.pick(&["+", "-", "*", "/", "%"]);
                let float = self.float(depth - 1);
                let other = if self.chance(60) { self.float(depth - 1) } else { self.number_for_floats() };
                let ty = if [float.ty, other.ty].contains(&Type::Float64) { Type::Float64 } else { Type::Float32 };
                // DuckDB doesn't calculate `x - x`, and doesn't look at any rows for constants.
                if float.ours == other.ours || float.is_constant && other.is_constant {
                    return float;
                }
                // Neither does it for `x * 0`, `x * 1` and so on.
                if ["0", "1", "0.0"].contains(&&other.ours[..]) {
                    return float;
                }
                let sides = if self.chance(50) { [&float, &other] } else { [&other, &float] };
                Sql::of(&format!("({{}} {op} {{}})"), &sides, ty)
            }
        }
    }

    fn float_constant(&mut self) -> Sql {
        let constants = [
            ("1e3", Type::Float64), ("0.1", Type::Decimal { digits: 2, scale: 1 }), ("2.5e0", Type::Float64), ("CAST('nan' AS DOUBLE)", Type::Float64), ("1e-30", Type::Float64),
            ("CAST(2.5 AS FLOAT)", Type::Float32), ("CAST('-inf' AS FLOAT)", Type::Float32),
        ];
        let (text, ty) = *self.random.pick(&constants);
        if ty.is_float() { Sql::constant(text, ty) } else { Sql::constant(format!("CAST({text} AS DOUBLE)"), Type::Float64) }
    }

    /// Both engines convert these to the same floats, also to those with 32 bits.
    fn number_for_floats(&mut self) -> Sql {
        let names = ["i_tiny", "i_small", "i_medium", "b_small", "discount", "dec4"];
        let columns: Vec<Sql> = self.columns.iter().filter(|column| names.iter().any(|name| column.ours.trim_end_matches("_n") == *name)).cloned().collect();
        if columns.is_empty() || self.chance(30) { Sql::constant(self.random.below(12).to_string(), Type::Int32) } else { self.random.pick(&columns).clone() }
    }

    /// Those that may be rounded differently as well.
    fn any_float(&mut self, depth: usize) -> Sql {
        if self.chance(70) {
            return self.float(depth);
        }
        if self.chance(40) {
            let number = self.number_for_floats();
            if !number.is_constant {
                let patterns = ["exp({} / 100e0)", "ln(abs({}) + 1)", "log10(abs({}) + 0.5)", "sqrt(abs({}))", "power(abs({}) + 1, 0.3)", "power({} / 50e0, 3)", "pow(1.01, {} % 1000)"];
                return Sql { rounded: true, ..Sql::of(self.pattern(&patterns), &[&number], Type::Float64) };
            }
        }
        let [left, right] = [self.number(1), self.number(1)];
        if left.is_constant && right.is_constant || left.ours == right.ours {
            return self.float(depth);
        }
        Sql { rounded: true, ..Sql::of("({} / {})", &[&left, &right], Type::Float64) }
    }

    fn arithmetic(&mut self, op: &str, mut left: Sql, mut right: Sql) -> Sql {
        // DuckDB may calculate the first ones even if there are no rows, and `x - x` never.
        if left.is_constant && right.is_constant || left.ours == right.ours {
            return left;
        }
        // DuckDB changes the order of products, and adds constants to each other first. Then other parts can fail.
        let is_nested = left.ours.contains('*') || right.ours.contains('*');
        if op == "*" && is_nested && !(left.is_small() && right.is_small() && left.ours.matches("price").count() + right.ours.matches("price").count() < 2) {
            return left;
        }
        if op != "*" && (left.is_constant && right.has_constant() || right.is_constant && left.has_constant()) {
            return if left.is_constant { right } else { left };
        }
        // Not all types have that many digits after the point.
        if op == "*" && left.scale() + right.scale() > 18 {
            return left;
        }
        // It also turns `x * 10 * 10` into `x * 100`, which can fail even if x is 0, and never calculates x for
        // `x * 0` and `x * 1`. And for us, a large constant fails if it needs many digits after the point, even if the other side is null.
        let (constant, other) = if left.is_constant { (&left, &right) } else { (&right, &left) };
        let is_large = constant.is_constant && constant.ours.len() > 3;
        let is_special = if op == "*" { is_large || ["0", "1"].contains(&&constant.ours[..]) } else { is_large && other.scale() > 8 };
        if is_special {
            return other.clone();
        }
        if op != "*" {
            [left, right] = Self::with_same_scale([left, right]);
        }
        let is_integer = |sql: &Sql| !matches!(sql.ty, Type::Decimal { .. });
        let (l, r) = (left.digits(), right.digits());
        let ty = match (left.ty, right.ty) {
            (Type::Int32, Type::Int32) => Type::Int32,
            _ if is_integer(&left) && is_integer(&right) => Type::Int64,
            _ if op == "*" => {
                let (digits, scale) = (l.0 + r.0, l.1 + r.1);
                Type::Decimal { digits: digits.min(38), scale }
            }
            _ => {
                let scale = l.1.max(r.1);
                Type::Decimal { digits: (scale + (l.0 - l.1).max(r.0 - r.1) + 1).min(38), scale }
            }
        };
        let mut result = Sql { can_fail: true, ..Sql::of(&format!("({{}} {op} {{}})"), &[&left, &right], ty) };
        let is_wide = matches!(ty, Type::Decimal { digits: 19.., .. });
        if op == "*" && is_wide && l.0.max(r.0) <= 18 {
            // There, it would only have 18 digits.
            result.duckdb = format!("({}::DECIMAL(38, {}) * {})::{ty}", left.duckdb, l.1, right.duckdb);
        }
        if is_wide || result.huge {
            result = result.clone().fits(result.scale());
        }
        if is_integer(&result) {
            result.moved = match (left.is_constant, right.is_constant) {
                (_, true) => Some(left.to_compare()).map(|(rest, can_fail)| (format!("({rest} {op} {})", right.duckdb), can_fail)),
                (true, _) => Some(right.to_compare()).map(|(rest, can_fail)| (format!("({} {op} {rest})", left.duckdb), can_fail)),
                _ => None,
            };
        }
        if is_integer(&result) && op != "*" {
            let exact = |sql: &Sql| sql.exact.clone().unwrap_or(format!("{}::HUGEINT", sql.duckdb));
            result.exact = match (left.is_constant, right.is_constant) {
                (_, true) => Some(format!("({} {op} {})", exact(&left), right.duckdb)),
                (true, _) if op == "+" => Some(format!("({} + {})", left.duckdb, exact(&right))),
                _ => None,
            };
        }
        result
    }

    /// We add and compare numbers after giving them the same scale, and that has to fit in 64 bits as well.
    fn with_same_scale(sides: [Sql; 2]) -> [Sql; 2] {
        let scale = sides[0].scale().max(sides[1].scale());
        sides.map(|side| if side.scale() < scale && !side.is_constant { side.fits(scale) } else { side })
    }

    fn cast(&mut self, depth: usize) -> Sql {
        let value = if self.chance(15) { self.condition_as_value(0) } else { self.number(depth - 1) };
        let decimal = |digits, scale| Type::Decimal { digits, scale };
        let types = [Type::Int32, Type::Int64, decimal(18, 3), decimal(9, 2), decimal(5, 0), decimal(18, 6)];
        let ty = *self.random.pick(&types);
        let name = match ty {
            Type::Int32 => "INTEGER".to_string(),
            Type::Int64 => "BIGINT".to_string(),
            Type::Decimal { digits, scale } => format!("DECIMAL({digits}, {scale})"),
            _ => unreachable!(),
        };
        let to = if let Type::Decimal { scale, .. } = ty { scale } else { 0 };
        // Not more digits than what fits in 64 bits.
        if value.scale() > to + 18 {
            return value;
        }
        let pattern = if self.chance(80) { format!("CAST({{}} AS {name})") } else { format!("({{}}::{name})") };
        // Then there's nothing to do.
        let (exact, moved) = if value.ty == ty { (value.exact.clone(), value.moved.clone()) } else { (None, None) };
        self.maybe_null(Sql { can_fail: true, huge: false, exact, moved, ..Sql::of(&pattern, &[&value], ty) }, &value)
    }

    /// Half of the casts are null instead of failing. They can still fail if the value itself does.
    fn maybe_null(&mut self, cast: Sql, value: &Sql) -> Sql {
        if !cast.ours.starts_with("CAST(") || value.is_constant || self.chance(50) {
            return cast;
        }
        let [ours, duckdb] = [&cast.ours, &cast.duckdb].map(|sql| format!("TRY_{sql}"));
        Sql { ours, duckdb, columns: None, exact: None, ..cast }
    }

    /// Something about a date or a timestamp that is a number.
    fn part_of_day(&mut self, depth: usize) -> Sql {
        let mut value = self.any_day(depth);
        if value.ty == Type::TimestampNs {
            // DuckDB takes nanoseconds for microseconds if it compares these parts with something.
            value = Self::without_nanos(&value);
        }
        let parts = ["year", "quarter", "month", "week", "day", "dow", "isodow", "doy", "hour", "minute", "second"];
        let part = *self.random.pick(&parts);
        let pattern = if self.chance(50) { format!("extract({part} FROM {{}})") } else { format!("date_part('{part}', {{}})") };
        Sql::of(&pattern, &[&value], Type::Int64)
    }

    /// A date or any kind of timestamp.
    fn any_day(&mut self, depth: usize) -> Sql {
        match self.random.below(3) {
            0 => self.day(depth),
            1 => self.moment(depth),
            _ => self.nano(depth),
        }
    }

    /// A timestamp with nanoseconds.
    fn nano(&mut self, depth: usize) -> Sql {
        if let Some(nano) = self.from_text(|ty| ty == Type::TimestampNs, depth) {
            return nano;
        }
        let column = self.column(|ty| ty == Type::TimestampNs).unwrap_or(Sql::constant("TIMESTAMP_NS '1996-02-29 10:20:30.000000005'", Type::TimestampNs));
        match self.random.below(if depth == 0 { 4 } else { 9 }) {
            0 => {
                let text = *self.random.pick(&["1996-02-29 23:59:59.999999999", "1969-12-31T23:59:59.9999999", "1994-01-01 00:00:00.000000001"]);
                let ours = self.pattern(&["TIMESTAMP_NS '{}'", "timestamp '{}'", "'{}'::TIMESTAMP_NS", "CAST('{}' AS TIMESTAMP(9))", "TIMESTAMP(9) '{}'"]).replace("{}", text);
                // It doesn't look at how many digits a constant has.
                Sql { duckdb: format!("TIMESTAMP_NS '{text}'"), ..Sql::constant(ours, Type::TimestampNs) }
            }
            1..4 => column,
            4 => {
                let time = self.column(|ty| ty == Type::Timestamp).filter(|c| !c.ours.contains("any"));
                let value = if self.chance(50) { self.day(0) } else { time.unwrap_or(self.day(0)) };
                let pattern = self.pattern(&["CAST({} AS TIMESTAMP_NS)", "coalesce({}, TIMESTAMP_NS '1996-02-29 00:00:00.000000001')"]);
                let sql = Sql::of(pattern, &[&value], Type::TimestampNs);
                // They can be too far away, but not if it's compared with a constant.
                let moved = pattern.starts_with("CAST").then(|| (Self::exact_nanos(&value), value.can_fail));
                // The second one is never null.
                Sql { can_fail: true, columns: sql.columns.clone().filter(|_| moved.is_some()), moved, ..sql }
            }
            5 => {
                let Some(number) = self.column(|ty| ty == Type::Int64).filter(|c| !c.ours.contains("b_any")) else { return column };
                let sql = Sql::of("make_timestamp_ns({})", &[&number], Type::TimestampNs);
                Sql { duckdb: format!("make_timestamp_ns(CAST({} AS BIGINT))", number.duckdb), can_fail: true, ..sql }
            }
            _ => {
                let intervals = ["INTERVAL '1' MONTH", "INTERVAL '13' MONTH", "INTERVAL '1' DAY", "INTERVAL 90 MINUTE", "INTERVAL '1 year -40 days 5 hours'", "INTERVAL '-7' MICROSECOND"];
                let (interval, op) = (*self.random.pick(&intervals), *self.random.pick(&["+", "-"]));
                // Without months, it can move to the other side of a comparison.
                let nanos = match interval {
                    "INTERVAL '1' DAY" => Some(DAY * 1000),
                    "INTERVAL 90 MINUTE" => Some(DAY / 16 * 1000),
                    "INTERVAL '-7' MICROSECOND" => Some(-7000),
                    _ => None,
                };
                let moved = nanos.map(|nanos| (format!("({} {op} ({nanos}))", Self::exact_nanos(&column)), false));
                Sql { can_fail: true, moved, ..Sql::of(&format!("({{}} {op} {interval})"), &[&column], Type::TimestampNs) }
            }
        }
    }

    /// What it is in microseconds, which are always rounded down. DuckDB rounds to the closest one, also for `date_trunc` and
    /// for dates, so that the end of a day can be on the next one.
    fn without_nanos(sql: &Sql) -> Sql {
        let nanos = format!("epoch_ns({})", sql.duckdb);
        Sql { duckdb: format!("make_timestamp((({nanos}::HUGEINT - ({nanos} % 1000 + 1000) % 1000) // 1000)::BIGINT)"), ..sql.clone() }
    }

    /// What it is in nanoseconds, as a number with 128 bits.
    fn exact_nanos(moment: &Sql) -> String {
        match moment.ty {
            Type::TimestampNs => format!("epoch_ns({})::HUGEINT", moment.duckdb),
            _ => format!("epoch_us(({})::TIMESTAMP)::HUGEINT * 1000", moment.duckdb),
        }
    }

    /// Compares two moments. If only one of them has nanoseconds, DuckDB fails if the other one is too far away. The same goes for a cast next to a constant.
    fn compared_moments(op: &str, left: &Sql, right: &Sql) -> Sql {
        let sides = [(left, right), (right, left)].map(|(side, other)| match &side.moved {
            Some((exact, can_fail)) if other.is_constant => (Sql { can_fail: *can_fail, ..side.clone() }, exact.clone()),
            _ => (side.clone(), Self::exact_nanos(side)),
        });
        let sql = Sql::of(&format!("({{}} {op} {{}})"), &[&sides[0].0, &sides[1].0], Type::Boolean);
        let sql = Sql { huge: false, columns: sql.columns.clone().filter(|_| !op.contains("DISTINCT")), ..sql };
        let is_moved = left.is_constant && right.moved.is_some() || right.is_constant && left.moved.is_some();
        if !is_moved && (left.ty == right.ty || ![left.ty, right.ty].contains(&Type::TimestampNs)) {
            return sql;
        }
        Sql { duckdb: format!("({} {op} {})", sides[0].1, sides[1].1), ..sql }
    }

    /// A timestamp.
    fn moment(&mut self, depth: usize) -> Sql {
        if let Some(moment) = self.from_text(|ty| ty == Type::Timestamp, depth) {
            return moment;
        }
        let column = self.column(|ty| ty == Type::Timestamp).unwrap_or(Sql::constant("TIMESTAMP '1996-02-29 10:20:30.5'", Type::Timestamp));
        match self.random.below(if depth == 0 { 3 } else { 11 }) {
            0 => Sql::constant(*self.random.pick(&["TIMESTAMP '1996-02-29 23:59:59.999999'", "TIMESTAMP '1969-12-31T01:02'", "'1994-01-01'::TIMESTAMP"]), Type::Timestamp),
            1 | 2 => column,
            3 => Sql::of("CAST({} AS TIMESTAMP)", &[&self.day(depth - 1)], Type::Timestamp),
            10 => Sql::of("CAST({} AS TIMESTAMP)", &[&Self::without_nanos(&self.nano(depth - 1))], Type::Timestamp),
            4 | 5 => {
                let intervals = [
                    "INTERVAL '1' MONTH", "INTERVAL '13' MONTH", "INTERVAL '1' DAY", "INTERVAL 90 MINUTE", "INTERVAL '1 year -40 days 5 hours'", "INTERVAL '2 weeks 7 seconds'",
                ];
                let (interval, op) = (*self.random.pick(&intervals), *self.random.pick(&["+", "-"]));
                let value = if self.chance(70) { column } else { self.moment(depth - 1) };
                Sql::of(&format!("({{}} {op} {interval})"), &[&value], Type::Timestamp)
            }
            6 => {
                let Some(number) = self.column(|ty| ty == Type::Int64).filter(|c| !c.ours.contains("b_any")) else { return column };
                let sql = Sql::of(self.pattern(&["epoch_ms({})", "make_timestamp({})"]), &[&number], Type::Timestamp);
                // Sums have 128 bits.
                Sql { duckdb: sql.duckdb.replacen('(', "(CAST(", 1).replace(&format!("{})", number.duckdb), &format!("{} AS BIGINT))", number.duckdb)), can_fail: true, ..sql }
            }
            _ => {
                let unit = *self.random.pick(&["year", "quarter", "month", "week", "day", "hour", "minute", "second", "milliseconds"]);
                let value = match self.any_day(depth - 1) {
                    nano if nano.ty == Type::TimestampNs => Self::without_nanos(&nano),
                    // For hours and less of a date, DuckDB's optimizer makes `d >= date_trunc('hour', d)` false.
                    day if day.ty == Type::Date => Sql { duckdb: format!("({})::TIMESTAMP", day.duckdb), ..day },
                    other => other,
                };
                Sql::of(&format!("date_trunc('{unit}', {{}})"), &[&value], Type::Timestamp)
            }
        }
    }

    fn day(&mut self, depth: usize) -> Sql {
        let is_day = |ty| ty == Type::Date;
        if let Some(day) = self.from_text(is_day, depth) {
            return day;
        }
        let column = self.column(is_day).unwrap_or(Sql::constant("DATE '1996-02-29'", Type::Date));
        // A date plus an interval is a date, while it's a timestamp in DuckDB.
        let moved = |pattern: &str, day: &Sql| {
            let sql = Sql::of(pattern, &[day], Type::Date);
            Sql { duckdb: format!("({}::DATE)", sql.duckdb), can_fail: true, ..sql }
        };
        match self.random.below(if depth == 0 { 3 } else { 8 }) {
            7 => Sql::of("CAST({} AS DATE)", &[&Self::without_nanos(&self.nano(depth - 1))], Type::Date),
            6 => Sql::of("CAST({} AS DATE)", &[&self.moment(depth - 1)], Type::Date),
            0 => Sql::constant(*self.random.pick(&["DATE '1996-02-29'", "DATE '1994-01-01'", "CAST('1998-12-31' AS DATE)"]), Type::Date),
            1 | 2 => column,
            3 => {
                let days = Sql::constant(self.random.below(1000).to_string(), Type::Int32);
                let days = if self.chance(30) { self.column(|ty| ty == Type::Int32).filter(|c| c.ours.starts_with("i_small")).unwrap_or(days) } else { days };
                Sql { can_fail: true, ..Sql::of(self.pattern(&["({} + {})", "({} - {})"]), &[&column, &days], Type::Date) }
            }
            4 => {
                let constant = Sql::constant("DATE '1994-01-31'", Type::Date);
                let intervals = ["INTERVAL '1' MONTH", "INTERVAL '1' YEAR", "INTERVAL 3 DAY", "INTERVAL '2 months 1 day'"];
                let op = *self.random.pick(&["+", "-"]);
                moved(&format!("({{}} {op} {})", self.random.pick(&intervals)), &constant)
            }
            _ if self.chance(70) => {
                let intervals = ["({} + INTERVAL '10' DAY)", "({} - INTERVAL '2 weeks')", "({} + INTERVAL '1' MONTH)", "({} - INTERVAL '14' MONTH)", "({} + INTERVAL '1 year -3 days')"];
                moved(self.pattern(&intervals), &column)
            }
            _ => {
                let Some(days) = self.column(|ty| ty == Type::Int32).filter(|c| c.ours.starts_with("i_s")) else { return column };
                // DuckDB doesn't have this cast either.
                Sql { duckdb: format!("(DATE '1970-01-01' + {})", days.duckdb), can_fail: true, ..Sql::of("CAST({} AS DATE)", &[&days], Type::Date) }
            }
        }
    }

    /// A value that is compared with a constant.
    fn compared(&mut self) -> Sql {
        self.number(1).next_to_constant()
    }

    /// Something to compare the value with. If that could fail, an integer is only compared with one of the same
    /// type. All others can be too large for it, and then nothing has to be calculated.
    fn constant_for(&mut self, value: &Sql) -> Sql {
        loop {
            let constant = self.number_constant();
            let is_like_value = constant.ty == Type::Int32 || constant.ty == value.ty;
            if is_like_value || value.scale() > 0 || !value.can_fail {
                return constant;
            }
        }
    }

    /// Two constants, first the smaller one.
    fn constants_for(&mut self, value: &Sql) -> [Sql; 2] {
        let number = |sql: &Sql| sql.ours.trim_matches(['(', ')']).parse::<f64>().unwrap();
        let [a, b] = [self.constant_for(value), self.constant_for(value)];
        if number(&a) <= number(&b) { [a, b] } else { [b, a] }
    }

    /// Always has a column, because DuckDB leaves out what a constant decides.
    fn condition(&mut self, depth: usize) -> Sql {
        loop {
            let condition = self.any_condition(depth);
            if !condition.is_constant {
                return condition;
            }
        }
    }

    /// One of which all parts are calculated. If the statistics decide one side of an `AND` or `OR`, DuckDB
    /// doesn't calculate the other one, so these can't fail.
    fn condition_as_value(&mut self, depth: usize) -> Sql {
        let condition = self.condition(depth);
        if condition.columns.is_none() && condition.can_fail { self.condition_as_value(0) } else { condition }
    }

    fn any_condition(&mut self, depth: usize) -> Sql {
        let op = *self.random.pick(&["=", "<>", "<", "<=", ">", ">=", "IS DISTINCT FROM", "IS NOT DISTINCT FROM"]);
        let boolean = |pattern: &str, parts: &[&Sql]| {
            let sql = Sql::of(pattern, parts, Type::Boolean);
            // Some are never null.
            Sql { huge: false, columns: sql.columns.clone().filter(|_| !pattern.contains("DISTINCT")), ..sql }
        };
        match self.random.below(if depth == 0 { 10 } else { 16 }) {
            _ if !self.has_others() => boolean("({} > '2')", &[&self.text(0)]),
            _ if self.chance(8) => {
                let (text, other) = (self.text(1), self.text(1));
                match self.random.below(4) {
                    0 => boolean(self.pattern(&["({} LIKE '%1%')", "({} > '2')", "({} = '1')", "(length({}) > 5)", "({} NOT LIKE '-%')"]), &[&text]),
                    1 => boolean("(regexp_replace({}, '[0-9]+', 'N') LIKE '%N')", &[&text]),
                    // DuckDB doesn't calculate `x = x`.
                    _ if text.duckdb == other.duckdb => boolean("({} <> '')", &[&text]),
                    _ => boolean(&format!("({{}} {op} {{}})"), &[&text, &other]),
                }
            }
            _ if self.chance(20) => {
                let left = self.float(1);
                let right = if self.chance(50) { self.float(1) } else { self.number_for_floats() };
                match self.random.below(6) {
                    0 if !right.is_constant => {
                        let [low, high] = [self.float_constant(), self.float_constant()];
                        boolean("({} BETWEEN {} AND {})", &[&left, &low, &high])
                    }
                    1 => boolean("({} IN (1.5, {}, 7))", &[&left, &self.float_constant()]),
                    2 => {
                        let number = self.number_for_floats();
                        let constant = Sql::constant(*self.random.pick(&["1e0", "2.5e0", "-1e9", "1e30", "0.1e0", "5e-2", "CAST(0.05 AS FLOAT)"]), Type::Float64);
                        boolean(&format!("({{}} {op} {{}})"), &[&number, &constant])
                    }
                    _ if left.duckdb == right.duckdb => boolean("({} > 0.1)", &[&left]),
                    _ => boolean(&format!("({{}} {op} {{}})"), &[&left, &right]),
                }
            }
            0 => {
                let [left, right] = [(); 2].map(|()| self.any_day(1));
                Self::compared_moments(op, &left, &right)
            }
            1 => {
                let day = self.any_day(1);
                if day.moved.is_some() {
                    return Self::compared_moments(op, &day, &Sql::constant("TIMESTAMP_NS '1995-06-01 10:20:30.123456789'", Type::TimestampNs));
                }
                let sql = boolean(self.pattern(&["({} >= '1995-06-01')", "('1996-01-01' > {})", "({} BETWEEN '1993-01-01' AND DATE '1997-01-01')", "({} IN ('1994-02-28', '1994-03-01'))"]), &[&day]);
                Sql { is_moved: day.can_fail, ..sql }
            }
            2 => self.column(|ty| ty == Type::Boolean).unwrap_or(Sql::constant("true", Type::Boolean)),
            3 => {
                let value = if self.chance(70) { self.number(1) } else { self.day(1) };
                let Some(duckdb) = value.is_null().filter(|_| !value.is_checked) else { return self.condition(0) };
                let not = *self.random.pick(&["", "NOT "]);
                let sql = boolean(&format!("({{}} IS {not}NULL)"), &[&value]);
                Sql { duckdb: format!("({not}({duckdb}))"), can_fail: false, fallible_parts: vec![], columns: None, ..sql }
            }
            4 => {
                // Constants don't move here.
                let (value, constants) = (Sql { moved: None, ..self.number(1) }.next_to_constant(), [self.number_constant(), self.number_constant()]);
                boolean(self.pattern(&["({} IN ({}, {}, 7))", "({} NOT IN ({}, {}))"]), &[&value, &constants[0], &constants[1]])
            }
            5 => {
                let value = self.compared();
                // We may be able to check one of the two without calculating the value, and then that comes first.
                if value.can_fail {
                    return self.condition(0);
                }
                let [low, high] = self.constants_for(&value);
                let not = self.pattern(&["", "NOT "]);
                let sql = boolean(&format!("({{}} {not}BETWEEN {{}} AND {{}})"), &[&value, &low, &high]);
                // For us, this is the same as two comparisons.
                Sql { duckdb: format!("({not}({0} >= {1} AND {0} <= {2}))", value.duckdb, low.duckdb, high.duckdb), columns: None, ..sql }
            }
            6 => {
                let [mut left, mut right] = [self.number(1), self.number(1)];
                // DuckDB knows that `x <= x` is true without calculating it. Constants have their own cases.
                if left.duckdb == right.duckdb || left.is_constant || right.is_constant {
                    return self.condition(0);
                }
                [left, right] = Self::with_same_scale([left, right]);
                boolean(&format!("({{}} {op} {{}})"), &[&left, &right])
            }
            7..10 => {
                let value = self.compared();
                let constant = self.constant_for(&value);
                let sides = if self.chance(70) { [&value, &constant] } else { [&constant, &value] };
                boolean(&format!("({{}} {op} {{}})"), &sides)
            }
            10 => {
                let inner = self.condition_as_value(depth - 1);
                let pattern = self.pattern(&["(NOT {})", "(NOT {})", "({} IS TRUE)", "({} IS NOT TRUE)", "({} IS FALSE)", "({} IS NOT FALSE)"]);
                let sql = boolean(pattern, &[&inner]);
                // The others are never null.
                Sql { columns: sql.columns.clone().filter(|_| pattern.starts_with("(NOT")), ..sql }
            }
            11 => {
                let [left, right] = [self.condition_as_value(0), self.condition_as_value(0)];
                boolean(&format!("({{}} {op} {{}})"), &[&left, &right])
            }
            12 | 13 => {
                let [left, right] = [self.condition(depth - 1), self.condition(depth - 1)];
                Sql::guarded("({} OR {})", [left, right], true)
            }
            _ => {
                let [left, right] = [self.condition(depth - 1), self.condition(depth - 1)];
                Sql::guarded("({} AND {})", [left, right], false)
            }
        }
    }

    /// One of two values, or null.
    fn case(&mut self, depth: usize) -> Sql {
        // DuckDB can calculate the parts of a condition in another order. If all columns can fail, there's no condition that can't.
        let Some(condition) = (0..100).map(|_| self.condition(1)).find(|condition| !condition.can_fail) else { return self.column(|_| true).unwrap() };
        let kind = self.random.below(6);
        let mut value = || match kind {
            5 => self.text(depth + 1),
            0 => self.day(depth),
            1 => self.moment(depth),
            2 => self.float(depth),
            3 => self.nano(depth),
            _ => self.number(depth),
        };
        let [then, otherwise] = [value(), value()];
        let ty = match (then.ty, otherwise.ty) {
            (a, b) if a == b => a,
            (a, b) if a.is_float() && b.is_float() => Type::Float64,
            (Type::Int32 | Type::Int64, Type::Int32 | Type::Int64) => Type::Int64,
            _ => {
                let ((a, scale), (b, other)) = (then.digits(), otherwise.digits());
                let scale_of_both = scale.max(other);
                Type::Decimal { digits: scale_of_both + (a - scale).max(b - other), scale: scale_of_both }
            }
        };
        // Not more than 64 bits.
        if then.huge || otherwise.huge || matches!(ty, Type::Decimal { digits: 19.., .. }) {
            return then;
        }
        let sql = match self.random.below(4) {
            0 => Sql::of("CASE WHEN {} THEN {} END", &[&condition, &then], then.ty),
            1 => {
                // DuckDB can calculate the second one for nothing.
                let duckdb = format!("CASE WHEN {0} IS NOT NULL THEN {0} ELSE {1} END", then.duckdb, otherwise.duckdb);
                Sql { duckdb, ..Sql::of("coalesce({}, {})", &[&then, &otherwise], ty) }
            }
            _ => Sql::of("CASE WHEN {} THEN {} ELSE {} END", &[&condition, &then, &otherwise], ty),
        };
        Sql { columns: None, is_constant: false, ..sql }
    }

    /// Text that's made from other values.
    fn text(&mut self, depth: usize) -> Sql {
        if depth == 0 || self.chance(20) {
            return self.column(|ty| ty == Type::Text).unwrap_or_else(|| self.as_text(0));
        }
        let texts: Vec<Sql> = (0..2 + self.random.below(3)).map(|_| match self.random.below(4) {
            0 => Sql::constant(format!("'{}'", self.pattern(&["", "-", " and ", "more than 16 bytes in one part"])), Type::Text),
            1 => self.text(depth - 1),
            // Both convert them on their own.
            2 => self.value_for_text(depth - 1),
            _ => self.as_text(depth - 1),
        }).collect();
        let parts: Vec<&Sql> = texts.iter().collect();
        if parts.iter().all(|part| part.is_constant) {
            return self.as_text(depth - 1);
        }
        match self.random.below(10) {
            0 => self.as_text(depth - 1),
            5 => {
                let text = self.text(depth - 1);
                let patterns = [
                    "upper({})", "lower({})", "trim({})", "ltrim({}, '-1')", "trim(both 'e0-' from {})", "rtrim({}, '0')", "replace({}, '0', 'zero')", "replace({}, '-', '')", "replace({}, '1', 'I')", "left({}, 3)",
                    "left({}, -2)", "right({}, 4)", "right({}, -1)", "lpad({}, 12, 'xy')", "rpad({}, 5, '0')", "repeat({}, 2)", "split_part({}, '-', 2)", "split_part({}, '0', -1)", "substring({}, 2, 5)",
                ];
                let pattern = self.pattern(&patterns);
                Sql { is_checked: text.is_checked || pattern.contains("repeat("), ..Sql::of(pattern, &[&text], Type::Text) }
            }
            6 | 7 => {
                let (text, other, number) = (self.text(depth - 1), self.text(depth - 1), self.few());
                let patterns = [
                    "left({}, {})", "right({}, {})", "substring({}, {})", "substring({}, {}, 3)", "substring({}, 3, abs({}))", "repeat({}, {})", "repeat('*', {1})", "lpad({}, {}, 'ab')", "rpad({}, {}, '-')", "split_part({}, '0', abs({}) + 1)",
                    "replace({}, {2}, 'x')", "replace({}, '0', {2})", "split_part({}, {2} || '-', 1)",
                ];
                let pattern = self.pattern(&patterns);
                let is_checked = ["repeat(", "pad(", "abs("].iter().any(|part| pattern.contains(part));
                let second = if pattern.contains("{2}") { &other } else { &number };
                let pattern = pattern.replace("{2}", "{}");
                let result = match pattern.contains("{1}") {
                    true => Sql::of(&pattern.replace("{1}", "{}"), &[&number], Type::Text),
                    false => Sql::of(&pattern, &[&text, second], Type::Text),
                };
                Sql { is_checked: is_checked || result.is_checked, ..result }
            }
            8 => {
                let [left, right] = [self.text(depth - 1), self.text(depth - 1)];
                Sql { columns: None, ..Sql::of(self.pattern(&["greatest({}, {})", "least({}, {})", "greatest({}, NULL, {}, '5')"]), &[&left, &right], Type::Text) }
            }
            9 => {
                let separator = self.pattern(&["', '", "''", "'é'"]);
                Sql { columns: None, ..Sql::of(&format!("concat_ws({separator}, {})", vec!["{}"; parts.len()].join(", ")), &parts, Type::Text) }
            }
            // Null is an empty string there.
            1 => Sql { columns: None, ..Sql::of(&format!("concat({})", vec!["{}"; parts.len()].join(", ")), &parts, Type::Text) },
            // Two numbers would be an error in DuckDB.
            _ => Sql::of(&format!("('' || {})", vec!["{}"; parts.len()].join(" || ")), &parts, Type::Text),
        }
    }

    /// A small whole number, which can be negative.
    fn few(&mut self) -> Sql {
        match self.column(|ty| matches!(ty, Type::Int32 | Type::Int64)) {
            Some(column) if !column.huge && !column.can_fail => Sql::of("CAST({} % 9 AS INTEGER)", &[&column], Type::Int32),
            _ => Sql::constant(self.random.below(9).to_string(), Type::Int32),
        }
    }

    fn as_text(&mut self, depth: usize) -> Sql {
        let value = self.value_for_text(depth);
        Sql::of(self.pattern(&["CAST({} AS VARCHAR)", "({}::TEXT)"]), &[&value], Type::Text)
    }

    /// Something that DuckDB prints in the same way.
    fn value_for_text(&mut self, depth: usize) -> Sql {
        for _ in 0..4 {
            let value = match self.random.below(8) {
                // Conditions can have text themselves.
                0 if depth > 0 && self.has_others() => self.condition_as_value(0),
                1 => self.day(depth),
                2 => self.moment(depth),
                3 => self.nano(depth),
                4 => self.float(depth),
                _ => self.number(depth),
            };
            // It has more digits than necessary for some floats with 32 bits, and only keeps one kind of NaN in a file.
            // Dividing by 0 can make one with another sign.
            let is_odd = value.ty == Type::Float32 || ["_odd", "nan"].iter().any(|name| value.ours.contains(name)) || value.ty == Type::Float64 && value.ours.contains(['/', '%']);
            if !is_odd && !value.is_constant {
                return Sql { huge: false, exact: None, moved: None, guarded: None, both: None, is_moved: false, ..value };
            }
        }
        self.column(|ty| !ty.is_float()).unwrap_or_else(|| Sql::constant("'x'", Type::Text))
    }

    /// Whether there's anything but text.
    fn has_others(&self) -> bool {
        self.columns.iter().any(|column| column.ty != Type::Text)
    }

    fn any(&mut self, depth: usize) -> Sql {
        if depth > 0 && self.chance(15) {
            return self.case(depth - 1);
        }
        if self.chance(12) {
            return self.text(depth);
        }
        match self.random.below(10) {
            0 => self.condition_as_value(depth),
            1 => self.day(depth),
            2 => if self.chance(50) { self.moment(depth) } else { self.nano(depth) },
            3..6 => self.float(depth),
            _ => self.number(depth),
        }
    }

    /// The parts of a filter, of which at most one can fail or is checked.
    fn conditions(&mut self, most: usize) -> Vec<Sql> {
        let mut parts: Vec<Sql> = (0..self.random.below(most + 1)).flat_map(|_| self.condition(2).conjuncts()).collect();
        parts.sort_by_key(Sql::can_fail_or_is_checked);
        while parts.len() > 1 && parts[parts.len() - 2].can_fail_or_is_checked() {
            parts.pop();
        }
        parts
    }

    /// Our version of a filter, in any order.
    fn joined(&mut self, parts: &[Sql]) -> String {
        let first = self.random.below(parts.len().max(1));
        parts.iter().cycle().skip(first).take(parts.len()).map(|part| &part.ours[..]).collect::<Vec<_>>().join(" AND ")
    }

    /// DuckDB's version. We calculate the part that can fail last, wherever it is.
    fn guarded(mut parts: Vec<Sql>) -> Option<Sql> {
        parts.sort_by_key(Sql::can_fail_or_is_checked);
        let all = parts.into_iter().reduce(|left, right| Sql::guarded("{} AND {}", [left, right], false))?;
        Some(Sql { duckdb: all.guarded.clone().unwrap_or(all.duckdb), ..all })
    }

    fn filter(&mut self) -> Option<Sql> {
        let parts = self.conditions(3);
        let ours = self.joined(&parts);
        Self::guarded(parts).map(|all| Sql { ours, ..all })
    }

    /// The rows of the table `t` that pass a filter, sometimes through subqueries that also add columns.
    fn input(&mut self) -> Input {
        let (mut with, mut from, mut names, mut conditions) = (vec![], "t".to_string(), vec![], vec![]);
        let mut add = |new: Vec<Sql>| {
            let has_one = conditions.iter().any(Sql::can_fail_or_is_checked);
            let new: Vec<Sql> = new.into_iter().filter(|part| !has_one || !part.can_fail_or_is_checked()).collect();
            conditions.extend(new.iter().cloned());
            new
        };
        let mut all_columns: Vec<String> = self.columns.iter().map(|column| column.ours.clone()).collect();
        for level in 0..*self.random.pick(&[0, 0, 1, 1, 2]) {
            let parts = add(self.conditions(1));
            let filter = if parts.is_empty() { String::new() } else { format!(" WHERE {}", with_names(&self.joined(&parts), &names)) };
            let mut outputs = vec![];
            for number in 0..1 + self.random.below(2) {
                let output = self.any(2);
                if !output.rounded && !output.is_plain() {
                    outputs.push((with_names(&output.ours, &names), format!("y{level}{number}"), output));
                }
            }
            let list = |outputs: Vec<String>| outputs.join(", ");
            // With names inside, or for all columns at once, or a mix of both.
            let (columns, columns_of_alias) = match self.random.below(3) {
                0 => {
                    let columns = all_columns.iter().cloned().chain(outputs.iter().map(|(sql, ..)| sql.clone())).collect();
                    let names = all_columns.iter().cloned().chain(outputs.iter().map(|(_, name, _)| name.clone())).collect();
                    (list(columns), format!(" ({})", list(names)))
                }
                kind => {
                    let columns = if kind == 1 { "*".into() } else { list(all_columns.iter().rev().cloned().collect()) };
                    (outputs.iter().fold(columns, |all, (sql, name, _)| format!("{all}, {sql} AS {name}")), String::new())
                }
            };
            let query = format!("SELECT {columns} FROM {from}{filter}");
            from = match self.random.below(3) {
                0 => {
                    with.push(format!("s{level}{columns_of_alias} AS ({query})"));
                    format!("s{level}")
                }
                1 if columns_of_alias.is_empty() => format!("({query})"),
                _ => format!("({query}) AS s{level}{columns_of_alias}"),
            };
            for (_, name, output) in outputs {
                let column = output.named(&name);
                names.push((column.ours.clone(), name.clone()));
                all_columns.push(name);
                self.columns.push(column);
            }
        }
        let parts = add(self.conditions(3));
        let ours = if parts.is_empty() { from } else { format!("{from} WHERE {}", self.joined(&parts)) };
        let filter = Self::guarded(conditions);
        Input {
            with: if with.is_empty() { String::new() } else { format!("WITH {} ", with.join(", ")) },
            ours,
            duckdb: filter.as_ref().map_or("t".into(), |filter| format!("t WHERE {}", filter.duckdb)),
            names,
            has_filter: filter.is_some(),
            can_fail: filter.is_some_and(|filter| filter.can_fail),
        }
    }

    fn aggregate(&mut self) -> Sql {
        let (value, number) = (self.any(2), self.number(2));
        let sum_type = |ty| match ty {
            Type::Decimal { scale, .. } => Type::Decimal { digits: 38, scale },
            _ => Type::Int64,
        };
        match self.random.below(13) {
            10 => Sql::of("count(DISTINCT {})", &[&value], Type::Int64),
            11 if self.chance(30) => Sql { rounded: true, ..Sql::of("avg(DISTINCT {})", &[&number], Type::Float64) },
            11 => Sql { huge: true, ..Sql::of("sum(DISTINCT {})", &[&number], sum_type(number.ty)) }.fits(number.scale()),
            12 => Sql::of(self.pattern(&["min(DISTINCT {})", "max(DISTINCT {})"]), &[&value], value.ty).without_sign_of_zero(),
            2 if !value.is_checked && let Some(is_null) = value.is_null() => {
                Sql { duckdb: format!("count(CASE WHEN {is_null} THEN NULL ELSE 1 END)"), can_fail: false, ..Sql::of("count({})", &[&value], Type::Int64) }
            }
            2 if !value.can_fail => Sql::of("count({})", &[&value], Type::Int64),
            0..3 => Sql::new("count(*)", Type::Int64),
            3 => Sql::of("min({})", &[&value], value.ty).without_sign_of_zero(),
            4 => Sql::of("max({})", &[&value], value.ty).without_sign_of_zero(),
            5 | 6 if self.chance(40) => self.float_sum(),
            5 => {
                let average = Sql { rounded: true, ..Sql::of("avg({})", &[&number], Type::Float64) };
                number.exact.as_ref().map_or(average.clone(), |exact| Sql { duckdb: format!("avg({exact})"), ..average })
            }
            _ => {
                let sum = Sql { huge: true, ..Sql::of("sum({})", &[&number], sum_type(number.ty)) };
                number.exact.as_ref().map_or(sum.clone(), |exact| Sql { duckdb: format!("sum({exact})"), ..sum }).fits(number.scale())
            }
        }
    }
}

impl Expressions<'_> {
    /// Texts of all rows. Only the same ones can be at the same place of the order, because the one of the table isn't known in DuckDB.
    fn text_of_rows(&mut self) -> Option<Sql> {
        let text = Some(self.text(1)).filter(|text| !text.is_constant && !text.can_fail)?;
        let number = self.column(|ty| matches!(ty, Type::Int32 | Type::Int64)).filter(|number| number.is_plain())?;
        let patterns = [
            "string_agg({}, ', ' ORDER BY {})", "string_agg({}, '' ORDER BY {} DESC)", "string_agg(DISTINCT {}, ',' ORDER BY {})", "string_agg(DISTINCT {}, ' and ' ORDER BY {} DESC NULLS FIRST)",
            "string_agg({}, ',' ORDER BY {n} DESC, {})", "string_agg({}, ',' ORDER BY {}) FILTER (WHERE {n} > 0)",
        ];
        let pattern = self.pattern(&patterns).replace("{n}", &number.ours);
        Some(Sql { columns: None, ..Sql::of(&pattern, &[&text, &text], Type::Text) })
    }

    /// The sum or average of floats, or something else that isn't as common.
    fn float_sum(&mut self) -> Sql {
        if self.chance(20) && let Some(texts) = self.text_of_rows() {
            return texts;
        }
        if self.chance(20) {
            let is_simple = |column: &&Sql| {
                let of_numbers = ["_few", "i_tiny", "i_small", "b_small", "price", "discount"].iter().any(|name| column.ours.contains(name)) && column.ty != Type::Float32;
                column.is_plain() && (of_numbers || matches!(column.ty, Type::Date | Type::Text))
            };
            let simple: Vec<Sql> = self.columns.iter().filter(is_simple).cloned().collect();
            if !simple.is_empty() {
                let (value, distinct) = (self.random.pick(&simple).clone(), self.pattern(&["", "", "DISTINCT "]));
                let ty = match value.ty {
                    Type::Text => Type::Text,
                    Type::Date => Type::Timestamp,
                    _ => Type::Float64,
                };
                // For decimals, DuckDB rounds to the same number of digits.
                let cast = if ty == Type::Float64 { "::DOUBLE" } else { "" };
                let duckdb = format!("median({distinct}{}{cast})", value.duckdb);
                return Sql { columns: None, rounded: ty == Type::Float64, duckdb, ..Sql::of(&format!("median({distinct}{{}})"), &[&value], ty) };
            }
        }
        if self.chance(25) {
            // They are close to 0, so DuckDB's results have hardly any errors.
            let small: Vec<Sql> = self.columns.iter().filter(|column| column.is_plain() && ["_few", "i_tiny", "discount"].iter().any(|name| column.ours.contains(name))).cloned().collect();
            if !small.is_empty() {
                let function = self.pattern(&["stddev({})", "stddev_samp({})", "stddev_pop({})", "variance({})", "var_samp({})", "var_pop({})", "stddev(DISTINCT {})", "var_pop(DISTINCT {})"]);
                return Sql { columns: None, rounded: true, ..Sql::of(function, &[self.random.pick(&small)], Type::Float64) };
            }
        }
        let function = self.pattern(&["sum({})", "avg({})", "sum(DISTINCT {})", "avg(DISTINCT {})"]);
        let few: Vec<Sql> = self.columns.iter().filter(|column| column.is_plain() && column.ours.contains("_few")).cloned().collect();
        if few.is_empty() {
            return Sql::new("count(*)", Type::Int64);
        }
        let value = self.random.pick(&few).clone();
        let other = self.random.pick(&few).clone();
        let value = match self.random.below(5) {
            0 if value.ours != other.ours && value.ty == Type::Float64 => Sql::of("({} - {})", &[&value, &other], Type::Float64),
            1 => Sql::of("({} * 3)", &[&value], value.ty),
            2 => Sql::of("({} + 0.5)", &[&value], value.ty),
            // Only positive ones, so that rounding makes hardly any difference.
            3 => {
                let value = Sql::of("({} * {})", &[&value, &value], value.ty);
                return Sql { rounded: true, ..Sql::of(function, &[&value], Type::Float64) };
            }
            _ => value,
        };
        Sql::of(function, &[&value], Type::Float64)
    }

    /// Averages of these are the same in both engines, to the last bit.
    fn sortable_aggregate(&mut self) -> Sql {
        if self.chance(25) {
            let small = |column: &&Sql| column.is_plain() && ["i_tiny", "i_small", "b_small"].iter().any(|name| column.ours.starts_with(name));
            let small: Vec<Sql> = self.columns.iter().filter(small).cloned().collect();
            return Sql::of("avg({})", &[self.random.pick(&small)], Type::Float64);
        }
        loop {
            let aggregate = self.aggregate();
            // DuckDB calculates the values of these even if nothing uses the aggregate.
            let always_fails = aggregate.ours.contains("DISTINCT") && !aggregate.fallible_parts.is_empty();
            if !aggregate.rounded && !always_fails {
                return aggregate;
            }
        }
    }

    /// Something for the result where DuckDB can tell which rows fail.
    fn output(&mut self) -> Sql {
        loop {
            let output = if self.chance(30) { self.column(|_| true).unwrap() } else { self.any(2) };
            if output.fails().is_some() {
                return output;
            }
        }
    }
}

/// Leaves out keys that could fail, but only depend on other ones, because DuckDB doesn't calculate them.
fn independent(keys: Vec<Sql>) -> Vec<Sql> {
    let is_key = |name: &String| keys.iter().any(|key| key.ours == *name);
    let depends = |key: &Sql| key.columns.as_ref().is_none_or(|columns| columns.iter().all(is_key));
    keys.iter().filter(|key| !key.can_fail || !depends(key)).cloned().collect()
}

/// A query for both engines.
#[derive(Clone)]
struct Query {
    ours: String,
    duckdb: String,
}

fn query(random: &mut Random, columns: &[TestColumn], keys: usize) -> Query {
    let columns = columns.iter().map(|c| Sql::column(&c.name, c.ty)).collect();
    let mut table = Expressions { random, columns, earlier: vec![] };
    let input = table.input();
    if keys == 0 && table.chance(15) {
        return distinct_rows(&mut table, &input);
    }
    let mut group = vec![];
    for _ in 0..keys {
        let key = if table.chance(50) { table.column(|_| true).unwrap() } else { table.any(2) };
        // A number would be the position of a column.
        if !key.is_constant {
            group.push(key.without_sign_of_zero());
        }
    }
    let group = independent(group);
    let aggregates = (0..1 + table.random.below(4)).map(|_| table.aggregate());
    let mut outputs: Vec<Sql> = group.iter().cloned().chain(aggregates).collect();
    // DuckDB doesn't recognize a key with `AND` or `OR` if it's part of a larger one.
    let is_merged = |sql: &Sql| sql.ty == Type::Boolean && (sql.duckdb.contains(" AND ") || sql.duckdb.contains(" OR "));
    let is_usable = |sql: &&Sql| !sql.rounded && !is_merged(sql);
    if !outputs.iter().any(|output| is_usable(&output)) {
        outputs.push(Sql::new("count(*)", Type::Int64));
    }
    let numbers = outputs.iter().filter(is_usable);
    let numbers = numbers.map(|output| Sql { columns: Some(vec![output.duckdb.clone()]), exact: None, moved: None, is_constant: false, guarded: None, both: None, ..output.clone() }).collect();
    let mut groups = Expressions { random, columns: numbers, earlier: vec![] };
    // What comes before `HAVING` can fail here for groups that it removes, but not in DuckDB.
    let can_fail = input.can_fail || outputs.iter().any(|sql| sql.can_fail);
    let having = if groups.chance(30) && !can_fail { groups.filter() } else { None };
    // DuckDB may check it for rows that the other filter removes.
    let having = having.filter(|having| !input.has_filter || !having.can_fail);
    let extra = if groups.chance(70) { groups.any(1) } else { groups.any_float(1) };
    outputs.push(extra);
    let is_distinct = groups.chance(20) && outputs.iter().all(|output| !output.rounded);
    let select = if is_distinct { "SELECT DISTINCT" } else { "SELECT" };
    if is_distinct {
        // Otherwise, DuckDB returns any of the zeros.
        outputs = outputs.into_iter().map(Sql::without_sign_of_zero).collect();
    }
    let text = |text: fn(&Sql) -> &str, from: &str| {
        let list = |all: &[Sql]| all.iter().map(text).collect::<Vec<_>>().join(", ");
        let mut sql = format!("{select} {} FROM {from}", list(&outputs));
        if !group.is_empty() {
            sql += &format!(" GROUP BY {}", list(&group));
        }
        sql + &having.as_ref().map_or(String::new(), |having| format!(" HAVING {}", text(having)))
    };
    Query { ours: input.finish(&text(|sql| &sql.ours, &input.ours)), duckdb: text(|sql| &sql.duckdb, &input.duckdb) }
}

/// The distinct ones of all rows that pass the filter.
fn distinct_rows(table: &mut Expressions, input: &Input) -> Query {
    let mut outputs: Vec<Sql> = vec![];
    for _ in 0..1 + table.random.below(3) {
        let output = if table.chance(50) { table.column(|_| true).unwrap() } else { table.any(2) };
        if !output.rounded {
            outputs.push(output.without_sign_of_zero());
        }
    }
    if outputs.is_empty() {
        outputs.push(Sql::constant("5", Type::Int32));
    }
    let text = |text: fn(&Sql) -> &str, from: &str| format!("SELECT DISTINCT {} FROM {from}", outputs.iter().map(text).collect::<Vec<_>>().join(", "));
    Query { ours: input.finish(&text(|sql| &sql.ours, &input.ours)), duckdb: text(|sql| &sql.duckdb, &input.duckdb) }
}

/// A query for rows or groups that are sorted, limited, both or neither.
fn ordered(random: &mut Random, columns: &[TestColumn], keys: usize) -> RowQuery {
    let rows = columns[0].values.len();
    let columns = columns.iter().map(|c| Sql::column(&c.name, c.ty)).collect();
    let mut table = Expressions { random, columns, earlier: vec![] };
    let rows_before = table.input();
    let (mut ours, mut from) = (format!(" FROM {}", rows_before.ours), rows_before.duckdb.clone());
    let mut input = table;
    let mut sums: Vec<(String, String, String)> = vec![];
    if keys > 0 {
        let mut group: Vec<Sql> = (0..keys).map(|_| if input.chance(50) { input.column(|_| true).unwrap() } else { input.any(2) }).collect();
        group.retain(|key| !key.is_constant);
        group = independent(group).into_iter().map(Sql::without_sign_of_zero).collect();
        if group.is_empty() {
            // The names of subqueries can stand for constants.
            let columns: Vec<Sql> = input.columns.iter().filter(|column| !column.is_constant).cloned().collect();
            group.push(input.random.pick(&columns).clone().without_sign_of_zero());
        }
        let aggregates = (0..1 + input.random.below(3)).map(|_| input.sortable_aggregate());
        let all: Vec<Sql> = group.iter().cloned().chain(aggregates).collect();
        let narrowed = |sql: &Sql| format!("{}{}", sql.duckdb, if sql.huge && sql.ty == Type::Int64 { "::BIGINT" } else { "" });
        let named = all.iter().enumerate().map(|(i, sql)| format!("{} AS c{i}", narrowed(sql)));
        let list = |all: &mut dyn Iterator<Item = String>| all.collect::<Vec<_>>().join(", ");
        from = format!("(SELECT {} FROM {from} GROUP BY {})", list(&mut { named }), list(&mut group.iter().map(|key| key.duckdb.clone())));
        ours += &format!(" GROUP BY {}", list(&mut group.iter().map(|key| key.ours.clone())));
        let columns = all.iter().enumerate().map(|(i, sql)| Sql { ours: sql.ours.clone(), huge: sql.huge && sql.ty != Type::Int64, can_fail: sql.can_fail, ..Sql::column(&format!("c{i}"), sql.ty) });
        sums.extend(all[group.len()..].iter().zip(group.len()..).filter(|(sql, _)| sql.can_fail).map(|(sql, i)| (sql.ours.clone(), narrowed(sql), format!("c{i}"))));
        input = Expressions { random: input.random, columns: columns.collect(), earlier: vec![] };
        // What comes before `HAVING` can fail here for groups that it removes, but not in DuckDB.
        if input.chance(30) && !rows_before.can_fail && !all.iter().any(|sql| sql.can_fail) && let Some(having) = input.filter() {
            ours += &format!(" HAVING {}", having.ours);
            from += &format!(" WHERE {}", having.duckdb);
        }
    }

    let outputs: Vec<Sql> = (0..1 + input.random.below(3)).map(|_| input.output()).collect();
    let (mut sort, mut order, mut sort_keys) = (vec![], vec![], vec![]);
    for _ in 0..if input.chance(80) { 1 + input.random.below(3) } else { 0 } {
        let output = input.random.below(outputs.len());
        let (key, text) = match input.random.below(6) {
            0 => (outputs[output].clone(), format!("{}", output + 1)),
            1 => (outputs[output].clone(), format!("x{output}")),
            2..4 => (input.any(2), String::new()),
            _ => (input.column(|_| true).unwrap(), String::new()),
        };
        if key.is_constant {
            continue;
        }
        let options = format!("{}{}", input.pattern(&["", " DESC"]), input.pattern(&["", " NULLS FIRST", " NULLS LAST"]));
        sort.push(format!("{}{options}", if text.is_empty() { &key.ours } else { &text }));
        order.push(format!("{}{options}", key.duckdb));
        sort_keys.push(format!(", {}", key.duckdb));
    }
    let sizes = [0, 1, 10, 100, 2048, rows / 2, rows, rows + 5];
    let limit = input.chance(60).then(|| *input.random.pick(&sizes));
    let offset = if input.chance(20) { *input.random.pick(&sizes) } else { 0 };

    let list = |values: Vec<String>| values.join(", ");
    ours = format!("SELECT {}{ours}", list(outputs.iter().enumerate().map(|(i, output)| format!("{} AS x{i}", output.ours)).collect()));
    let sorts = !sort.is_empty();
    if sorts {
        ours += &format!(" ORDER BY {}", list(sort));
    }
    let value = |output: &Sql| if output.can_fail { format!("TRY({})", output.duckdb) } else { output.duckdb.clone() };
    // All aggregates in the query are calculated, but DuckDB leaves out those that make no difference. This does. And it can still calculate those that
    // aren't used.
    let (used, unused): (Vec<_>, Vec<_>) = sums.iter().partition(|(sum, ..)| ours.contains(sum));
    unused.iter().for_each(|(_, sum, name)| from = from.replace(&format!("{sum} AS {name}"), &format!("NULL AS {name}")));
    let used = used.iter().map(|(.., name)| format!("coalesce({name}::VARCHAR, '') = 'x'"));
    let fails: Vec<String> = outputs.iter().filter_map(Sql::fails).chain(used).collect();
    let mut all = format!("SELECT {}, {}{} FROM {from}", list(outputs.iter().map(value).collect()), fails.join(" OR "), sort_keys.concat());
    if sorts {
        all += &format!(" ORDER BY {}", list(order));
    }
    ours += &limit.map_or(String::new(), |limit| format!(" LIMIT {limit}"));
    ours += &if offset > 0 { format!(" OFFSET {offset}") } else { String::new() };
    RowQuery { sql: rows_before.finish(&ours), all, outputs: outputs.len(), sorts, grouped: keys > 0, offset, limit }
}

/// Runs something for each query and each engine, on several threads. It goes on after a failure, so that all of them are printed.
fn for_each<Q: Sync>(queries: &[Q], engines: &[(&str, InTime)], run: impl Fn(usize, &str, &InTime) + Sync) {
    let (next, wrong) = (AtomicUsize::new(0), AtomicUsize::new(0));
    std::thread::scope(|scope| {
        for _ in 0..6 {
            scope.spawn(|| {
                while let i = next.fetch_add(1, Relaxed)
                    && i < queries.len()
                {
                    let result = catch_unwind(AssertUnwindSafe(|| engines.iter().for_each(|(name, engine)| run(i, name, engine))));
                    wrong.fetch_add(result.is_err() as usize, Relaxed);
                }
            });
        }
    });
    let wrong = wrong.into_inner();
    assert!(wrong == 0, "{wrong} of {} queries are wrong", queries.len());
}

/// What DuckDB runs for a decimal that doesn't fit in 64 bits. We may calculate it with 128 bits, but don't have to yet.
const DECIMAL_LIMIT: &str = "error('a decimal with more than 64 bits')";

/// The query without that limit, which is right for all results that we return.
fn without_decimal_limits(duckdb: &str) -> String {
    duckdb.replace(&format!("THEN {DECIMAL_LIMIT}"), &format!("AND false THEN {DECIMAL_LIMIT}"))
}

/// Runs queries in several engines, and returns how many failed.
fn compare(queries: &[Query], setup: &str, engines: &[(&str, InTime)]) -> usize {
    let theirs: Vec<String> = queries.iter().map(|query| query.duckdb.clone()).collect();
    let (expected, too_large) = (results(setup, &theirs), AtomicUsize::new(0));
    let is_large = |result: &Result<Vec<Row>, String>| result.as_ref().is_err_and(|error| error.contains("a decimal with"));
    let again: Vec<String> = queries.iter().zip(&expected).map(|(query, result)| if is_large(result) { without_decimal_limits(&query.duckdb) } else { "SELECT 1".into() }).collect();
    let without_limits = results(setup, &again);
    for_each(queries, engines, |i, name, engine| {
        let query = format!("{}\n-- in DuckDB: {}\n-- {name}", queries[i].ours, queries[i].duckdb);
        let ours = engine.query(&queries[i].ours);
        let is_large = ours.is_ok() && is_large(&expected[i]);
        match (ours, if is_large { &without_limits[i] } else { &expected[i] }) {
            (Ok(ours), Ok(expected)) => check_any_order(&query, &ours, expected),
            // Not even DuckDB can calculate that one.
            (Ok(_), Err(error)) if is_large && !error.contains("more than 64 bits") => {}
            // The last one is for a cast of a decimal with 128 bits.
            (Err(Compiler(OutOfRange | SumOverflow | DivisionByZero | NotConverted(_) | compiler::Error::NoResult(_))), Err(_)) => {}
            (Err(Compiler(TooLarge)), _) => _ = too_large.fetch_add(1, Relaxed),
            (Err(error), Ok(_)) => panic!("{query}: {error}, but not in DuckDB"),
            // What's added up doesn't have to fit in the type that it has on its own.
            (Ok(_), Err(error)) if error.contains("Overflow in") && queries[i].ours.contains("sum(") => {}
            (Ok(_), Err(error)) => panic!("{query}: should have failed with {error}"),
            (Err(error), Err(expected)) => panic!("{query}: {error} instead of {expected}"),
        }
    });
    check_too_large(too_large, queries.len() * engines.len());
    expected.iter().filter(|result| result.is_err()).count()
}

/// Some conditions are too deep within each other to plan them. They must stay rare.
fn check_too_large(count: AtomicUsize, all: usize) {
    let count = count.into_inner();
    assert!(count <= 5 + all / 50, "{count} of {all} are too large");
}

/// Returns how many could fail for some row.
fn compare_ordered(queries: &[RowQuery], setup: &str, engines: &[(&str, InTime)]) -> usize {
    let expected = expected_in_order(setup, queries);
    let again: Vec<RowQuery> = queries.iter().map(|query| RowQuery { all: without_decimal_limits(&query.all), ..query.clone() }).collect();
    let without_limits = expected_in_order(setup, &again);
    let too_large = AtomicUsize::new(0);
    for_each(queries, engines, |i, name, engine| match engine.query(&queries[i].sql) {
        Err(Compiler(TooLarge)) => _ = too_large.fetch_add(1, Relaxed),
        Ok(ours) => check_rows(name, &again[i], Ok(ours), &without_limits[i]),
        ours => check_rows(name, &queries[i], ours, &expected[i]),
    });
    check_too_large(too_large, queries.len() * engines.len());
    expected.iter().filter(|result| result.is_err()).count()
}

fn compare_in_memory(rows: usize, count: usize, grouped: bool) {
    let mut random = Random(rows as u64);
    let columns = columns(rows, &mut random);
    let queries: Vec<Query> = (0..count).map(|_| {
        let keys = if grouped { 1 + random.below(3) } else { 0 };
        query(&mut random, &columns, keys)
    }).collect();
    let mut engines = grouping_engines();
    engines.iter_mut().for_each(|(_, engine)| engine.add("t", table(&columns)));
    let directory = Directory::new(&format!("expressions-test-{rows}-{grouped}"));
    let setup = create_table(&columns, &directory.0);
    // The engines only differ in how they group rows.
    let (with_groups, others): (Vec<Query>, Vec<Query>) = queries.into_iter().partition(|query| grouped || query.ours.contains("DISTINCT"));
    let failed = compare(&with_groups, &setup, &engines) + compare(&others, &setup, &engines[..1]);
    println!("{count} queries over {rows} rows, {} of them with groups, {failed} of them failed", with_groups.len());
}

/// Rows or groups, sorted by up to three expressions, or limited, or both.
#[test]
fn sorted_and_limited() {
    for (rows, count) in [(0, 50), (9, 400), (3000, 250), (20_000, 50)] {
        let mut random = Random(rows as u64 + 1);
        let columns = columns(rows, &mut random);
        let queries: Vec<RowQuery> = (0..count).map(|i| ordered(&mut random, &columns, i % 3)).collect();
        let directory = Directory::new(&format!("expressions-test-sorted-{rows}"));
        let mut engines = sorting_engines();
        engines.push(all_grouping_engines().swap_remove(3));
        engines.iter_mut().for_each(|(_, engine)| engine.add("t", table(&columns)));
        let failed = compare_ordered(&queries, &create_table(&columns, &directory.0), &engines);
        println!("{count} queries over {rows} rows, {failed} of them failed for some row");
    }
}

/// With small row groups, so that some of them can be skipped. That must not change what fails.
#[test]
fn files() {
    let mut random = Random(5);
    let columns: Vec<TestColumn> = columns(9000, &mut random).into_iter().filter(|c| c.ty != Type::Boolean).collect();
    let queries: Vec<Query> = (0..300).map(|i| query(&mut random, &columns, i % 3)).collect();
    let sorted: Vec<RowQuery> = (0..150).map(|i| ordered(&mut random, &columns, i % 3)).collect();
    let directory = Directory::new("expressions-test-files");
    let setup = create_table(&columns, &directory.0);
    let engines = ["v1", "v2"].map(|version| {
        let path = directory.0.join(format!("{version}.parquet"));
        duckdb(&format!("{setup}COPY t TO '{}' (FORMAT parquet, PARQUET_VERSION {version}, ROW_GROUP_SIZE 2048);\n", path.display()));
        let mut engine = engine();
        engine.add("t", engine.open(&[&path]).unwrap());
        (version, engine.into())
    });
    let failed = compare(&queries, &setup, &engines);
    println!("{} queries over files, {failed} of them failed", queries.len());
    compare_ordered(&sorted, &setup, &engines);
}

#[test]
fn totals() {
    for (rows, count) in [(0, 100), (1, 200), (9, 300), (2049, 500), (30_000, 500)] {
        compare_in_memory(rows, count, false);
    }
}

#[test]
fn groups() {
    for (rows, count) in [(0, 50), (9, 200), (3000, 150)] {
        compare_in_memory(rows, count, true);
    }
}

/// The query's only row, over a table with these columns.
fn row(columns: &[(&str, MemoryColumn)], sql: &str) -> runtime::Result<Vec<String>> {
    let columns = columns.iter().map(|(name, column)| (name.to_string(), column.clone())).collect();
    let mut engine = engine();
    engine.add("t", MemoryTable::new(columns));
    let result = engine.query(sql)?;
    let row = result.rows.iter().next().expect("there is a row");
    Ok(row.map(|value| value.map_or("NULL".into(), |value: Value| value.to_string())).collect())
}

/// What only matters for rows that are filtered out can't fail, wherever it is in the query.
#[test]
fn only_rows_that_pass_can_fail() {
    let values = [1, i32::MAX as i64, 5];
    let columns = [("k", MemoryColumn::typed(Type::Int32, &[1, 2, 3])), ("i", MemoryColumn::typed(Type::Int32, &values)), ("b", MemoryColumn::int64(&values.map(|v| v << 32)))];
    let run = |sql: &str| row(&columns, sql);
    for sql in [
        "SELECT max(i + 1) FROM t",
        "SELECT max(i * i) FROM t WHERE k > 1",
        "SELECT max(CAST(b AS INTEGER)) FROM t WHERE k = 1",
        // The largest number of days stands for infinity in DuckDB.
        "SELECT max(CAST(i AS DATE)) FROM t",
        "SELECT count(*) FROM t WHERE i * i > 0",
        "SELECT count(*) FROM t WHERE i * i > 0 OR k = 2",
        "SELECT count(*) FROM t WHERE k = 1 OR i * i > 0",
        // Conditions are only decided from left to right in a filter.
        "SELECT count(k <> 2 AND i * i > 0), max(k <> 2 AND i * i > 0) FROM t",
        "SELECT k, i + 1 FROM t GROUP BY k, i + 1",
        "SELECT k, max(i + 1) FROM t GROUP BY k HAVING min(k) <> 2",
        "SELECT max(i) + 1 FROM t",
        "SELECT max(x) FROM (SELECT i + 1 AS x FROM t)",
        "SELECT count(*) FROM (SELECT k, i * i AS x FROM t WHERE k > 1) WHERE x > 0",
        // If several conditions could fail, they run in the order that they're written in. The text could be too long.
        "SELECT count(*) FROM t WHERE i * i > 0 AND repeat(k || '', k) <> '22'",
    ] {
        let error = run(sql).unwrap_err();
        assert!(matches!(error, Compiler(OutOfRange)), "{sql}: {error}");
        assert_eq!(error.to_string(), "the result of a calculation or a cast is out of range for its type");
    }
    for (sql, expected) in [
        ("SELECT max(i * i) FROM t WHERE k <> 2", "25"),
        ("SELECT max(CAST(k AS DECIMAL(38, 19))) FROM t", "3.0000000000000000000"),
        ("SELECT count(*) FROM t WHERE k <> 2 AND i * i > 0", "2"),
        ("SELECT count(*) FROM t WHERE i * i > 0 AND k <> 2", "2"),
        ("SELECT count(*) FROM t WHERE k = 2 OR i * i > 0", "3"),
        ("SELECT count(*) FROM t WHERE (k <> 2 AND i * i > 0) OR k = 2", "3"),
        // The same goes for what's wrong as soon as one side is, or once both are.
        ("SELECT count(*) FROM t WHERE NOT (k <> 2 AND i * i > 100)", "3"),
        ("SELECT count(*) FROM t WHERE NOT (k = 2 OR i * i > 10)", "1"),
        ("SELECT count(*) FROM t WHERE k > 0 AND NOT (NOT (k = 2 OR i * i > 10))", "2"),
        ("SELECT count(*) FROM t WHERE NOT (CASE WHEN k = 2 THEN k = 2 OR i * i > 10 ELSE i > 100 END)", "2"),
        ("SELECT count(*) FROM t WHERE NOT (CASE WHEN k = 2 THEN k <> 2 AND i * i > 10 ELSE i > 4 END)", "2"),
        // The text is only made for rows that pass the first condition, so it depends on that as well.
        ("SELECT count(*) FROM t WHERE (k = 2 OR i * i > 100) AND '' || (k * 1000000000) <> 'x'", "1"),
        // In subqueries as well, wherever the filter is, and if nothing uses the column.
        ("SELECT max(x) FROM (SELECT k, i * i AS x FROM t) WHERE k <> 2", "25"),
        ("SELECT max(x) FROM (SELECT i * i AS x FROM t WHERE k <> 2)", "25"),
        ("SELECT count(*) FROM (SELECT k, i * i AS x FROM t) WHERE x > 0 AND k <> 2", "2"),
        ("SELECT count(*) FROM (SELECT * FROM (SELECT k, i * i AS x FROM t) WHERE x > 0) WHERE k <> 2", "2"),
        ("SELECT max(k) FROM (SELECT k, i * i AS x, 1 // (k - k) AS y FROM t)", "3"),
        // Groups that a condition about keys removes aren't even there.
        ("SELECT max(n) FROM (SELECT k, max(i + 1) AS n FROM t GROUP BY k HAVING k <> 2)", "6"),
        // Here, no value has to be calculated.
        ("SELECT count(i + 1) FROM t", "3"),
        ("SELECT count(i * i BETWEEN 5 AND 10) FROM t", "3"),
        ("SELECT count(*) FROM t WHERE (i + 1) IS NULL", "0"),
        // Also if the first key is calculated from the second one.
        ("SELECT count(*) FROM t GROUP BY (i * i) IS NULL, i HAVING max(k) = 2", "1"),
        ("SELECT count(*) FROM t WHERE i + 1 < 10", "2"),
        ("SELECT count(*) FROM t WHERE i * 8 < 10", "1"),
        ("SELECT count(*) FROM t WHERE 10 < i * -8 + 20", "1"),
        ("SELECT count(*) FROM t WHERE i * 8 IS DISTINCT FROM 10", "3"),
        // Neither can these conditions, so they rule out the row before that.
        ("SELECT count(*) FROM t WHERE i * i > 0 AND split_part(k || ',b', ',', 1) <> '2'", "2"),
        ("SELECT count(*) FROM t WHERE i * i > 0 AND substring(k || 'b', k, 2) <> 'b'", "2"),
        ("SELECT count(*) FROM t WHERE repeat(k || '', k) <> '22' AND i * i > 0", "2"),
        // The sum is exact.
        ("SELECT sum(i + 1) FROM t", "2147483656"),
        ("SELECT sum(i - 7) - 1 FROM t", "2147483631"),
    ] {
        assert_eq!(run(sql).unwrap(), [expected], "{sql}");
    }
}

/// If no date of the table is late enough for a result, that's only an error if a row needs it. The first date after these is the number 0.
#[test]
fn dates_that_are_all_too_early() {
    let columns = [("k", MemoryColumn::typed(Type::Int32, &[1, 2, 3])), ("d", MemoryColumn::typed(Type::Date, &[-3, -2, -1]))];
    let earlier = "(d - INTERVAL '187788083 months')";
    // No row passes this, but that isn't known before.
    assert_eq!(row(&columns, &format!("SELECT count(*), max({earlier}) FROM t WHERE k * k = 3")).unwrap(), ["0", "NULL"]);
    assert_eq!(row(&columns, &format!("SELECT max(CASE WHEN k * k = 3 THEN {earlier} END) FROM t")).unwrap(), ["NULL"]);
    for k in 1..=3 {
        assert!(matches!(row(&columns, &format!("SELECT max({earlier}) FROM t WHERE k * k = {}", k * k)), Err(Compiler(OutOfRange))));
    }
}

/// Without its sign, the smallest number with 32 bits needs more of them.
#[test]
fn the_smallest_number_without_its_sign() {
    let columns = [("i", MemoryColumn::typed(Type::Int32, &[5, i32::MIN as i64, -5, 0, 7, -7, 1, i32::MAX as i64, i32::MIN as i64]))];
    for (sql, expected) in [
        ("SELECT count(*), max(abs(i::BIGINT)) FROM t WHERE abs(i::BIGINT) > i", ["4", "2147483648"]),
        ("SELECT count(*), sum(abs(i::BIGINT)) FROM t WHERE abs(i::BIGINT) < i::BIGINT + 1", ["5", "2147483660"]),
        ("SELECT count(*), max(-(i::BIGINT)) FROM t WHERE -(i::BIGINT) > i", ["4", "2147483648"]),
    ] {
        assert_eq!(row(&columns, sql).unwrap(), expected, "{sql}");
    }
    let error = row(&columns, "SELECT max(abs(i)) FROM t").unwrap_err();
    assert!(matches!(error, Compiler(OutOfRange)), "{error}");
}

/// Constants are only added at the end, so the sum can be larger than if each row had the largest number of its type.
/// If its bounds said otherwise, `HAVING` could be wrong, and sorted rows wouldn't have enough bits for it.
#[test]
fn sums_beyond_the_limits_of_their_type() {
    let columns = |value: i32| [("k", MemoryColumn::typed(Type::Int32, &[7; 4])), ("i", MemoryColumn::typed(Type::Int32, &[value as i64; 4]))];
    for (value, change, expected) in [(i32::MAX, "+ 5", "8589934608"), (i32::MIN, "- 5", "-8589934612")] {
        let having = format!("HAVING sum(i {change}) = {expected}");
        for rest in ["", "ORDER BY k", "ORDER BY 1", "ORDER BY 1 DESC LIMIT 1", &having] {
            let sql = format!("SELECT sum(i {change}) FROM t GROUP BY k {rest}");
            assert_eq!(row(&columns(value), &sql).unwrap(), [expected], "{sql}");
        }
    }
}

/// What the result doesn't need can't fail, but filters, keys and sums always count. With only a limit, other rows are
/// just as good as those that fail.
#[test]
fn failures_with_limits() {
    const ROWS: i64 = 5000;
    let numbers: Vec<i64> = (0..ROWS).collect();
    let is_last = |k: &i64| *k == ROWS - 1;
    let i: Vec<i64> = numbers.iter().map(|k| if is_last(k) { i32::MAX as i64 } else { 5 }).collect();
    let b: Vec<i64> = numbers.iter().map(|k| if *k >= ROWS - 2 { i64::MAX } else { *k }).collect();
    let columns = [
        ("k", MemoryColumn::typed(Type::Int32, &numbers)),
        ("half", MemoryColumn::typed(Type::Int32, &numbers.iter().map(|k| k / 2).collect::<Vec<_>>())),
        ("i", MemoryColumn::typed(Type::Int32, &i)),
        ("b", MemoryColumn::int64(&b)),
        ("reversed", MemoryColumn::int64(&b.iter().rev().copied().collect::<Vec<_>>())),
    ];
    let mut engines = grouping_engines();
    engines.append(&mut sorting_engines());
    let columns: Vec<_> = columns.into_iter().map(|(name, column)| (name.to_string(), column)).collect();
    engines.iter_mut().for_each(|(_, engine)| engine.add("t", MemoryTable::new(columns.clone())));
    let queries = [
        ("SELECT i + 1 FROM t ORDER BY k LIMIT 4999", Some(4999)),
        ("SELECT i + 1 FROM t ORDER BY k LIMIT 5000", None),
        ("SELECT i + 1 FROM t ORDER BY k DESC LIMIT 1", None),
        ("SELECT i + 1 FROM t ORDER BY k DESC LIMIT 1 OFFSET 1", Some(1)),
        ("SELECT i + 1 FROM t ORDER BY k", None),
        ("SELECT k FROM t ORDER BY i + 1, k LIMIT 1", None),
        // The statistics say that all rows have the same key.
        ("SELECT k FROM t ORDER BY (i + 1) * 0 LIMIT 1", None),
        ("SELECT k FROM t WHERE i + i > 0 ORDER BY k LIMIT 1", None),
        ("SELECT k FROM t WHERE i + i > 0 ORDER BY k >= 0 LIMIT 1", None),
        ("SELECT k FROM t GROUP BY k HAVING max(i) + max(i) > 0 ORDER BY k >= 0 LIMIT 1", None),
        // Only the last row fails.
        ("SELECT i + 1 FROM t LIMIT 1", Some(1)),
        ("SELECT i + 1 FROM t LIMIT 4999", Some(4999)),
        ("SELECT i + 1 FROM t LIMIT 1 OFFSET 4998", Some(1)),
        ("SELECT i + 1 FROM t LIMIT 1 OFFSET 4999", None),
        ("SELECT i + 1 FROM t LIMIT 5000", None),
        // Here, it's the first two.
        ("SELECT reversed + 1 FROM t LIMIT 1", None),
        ("SELECT reversed + 1 FROM t LIMIT 1 OFFSET 1", None),
        ("SELECT reversed + 1 FROM t LIMIT 1 OFFSET 2", Some(1)),
        ("SELECT reversed + 1 FROM t OFFSET 2", Some(4998)),
        ("SELECT reversed || (reversed + 1), k FROM t LIMIT 3 OFFSET 2", Some(3)),
        ("SELECT CAST(CAST(reversed AS VARCHAR) AS INTEGER) FROM t WHERE k % 2 = 0 LIMIT 3 OFFSET 1", Some(3)),
        ("SELECT sum(x) FROM (SELECT reversed + 1 AS x FROM t LIMIT 3 OFFSET 2) AS q", Some(1)),
        // Whether these are skipped depends on the filter.
        ("SELECT k FROM t WHERE reversed + reversed > 0 LIMIT 1 OFFSET 2", None),
        ("SELECT CAST(reversed AS INTEGER) FROM t LIMIT 1", None),
        ("SELECT i + 1 FROM t", None),
        ("SELECT k FROM t WHERE i + i > 0 LIMIT 4999", Some(4999)),
        ("SELECT k FROM t WHERE i + i > 0 LIMIT 5000", None),
        ("SELECT k, max(i) + 1 FROM t GROUP BY k LIMIT 4999", Some(4999)),
        ("SELECT k, max(i) + 1 FROM t GROUP BY k LIMIT 1 OFFSET 4999", None),
        ("SELECT k, 5 // (max(k) - 4999) FROM t GROUP BY k LIMIT 4999", Some(4999)),
        ("SELECT k, 5 // (max(k) - 4999) FROM t GROUP BY k LIMIT 5000", None),
        ("SELECT k, max(i) + 1 FROM t GROUP BY k LIMIT 5000", None),
        ("SELECT k, max(i) + 1 FROM t GROUP BY k ORDER BY k LIMIT 4999", Some(4999)),
        ("SELECT k, max(i) + 1 FROM t GROUP BY k ORDER BY k DESC LIMIT 1", None),
        ("SELECT k FROM t GROUP BY k ORDER BY max(i) + 1 LIMIT 1", None),
        ("SELECT k, max(i + 1) FROM t GROUP BY k LIMIT 1", None),
        // Only the last group is too large.
        ("SELECT half, sum(b) FROM t GROUP BY half ORDER BY half DESC LIMIT 1", None),
        ("SELECT half, sum(b) * 0 FROM t GROUP BY half ORDER BY half DESC LIMIT 1", None),
        // The key fills a word of the row, so the sum isn't needed to tell which rows are the best.
        ("SELECT half, sum(b) FROM t GROUP BY half ORDER BY max(b) LIMIT 1", None),
        ("SELECT i + 1 FROM t ORDER BY k LIMIT 0", Some(0)),
    ];
    for (sql, expected) in queries {
        for (name, engine) in &engines {
            match (engine.query(sql), expected) {
                (Ok(result), Some(rows)) => assert_eq!(result.rows.len(), rows, "{sql} -- {name}"),
                (Err(Compiler(OutOfRange | SumOverflow | DivisionByZero | NotConverted(_))), None) => {}
                (result, _) => panic!("{sql} -- {name}: {:?}", result.map(|result| result.rows.len())),
            }
        }
    }
    // Here, it's outside of the limit. So it only fails if its rows weren't skipped.
    let without_large_group = [
        "SELECT half, sum(b) FROM t GROUP BY half LIMIT 1",
        "SELECT half, sum(b) * 0 FROM t GROUP BY half LIMIT 1",
        "SELECT half, sum(b) FROM t GROUP BY half ORDER BY half LIMIT 1",
        "SELECT half FROM t GROUP BY half ORDER BY half, sum(b) LIMIT 1",
    ];
    for sql in without_large_group {
        for (name, engine) in &engines {
            match engine.query(sql) {
                Ok(result) => assert_eq!(result.rows.len(), 1, "{sql} -- {name}"),
                Err(error) => assert!(matches!(error, Compiler(SumOverflow)), "{sql} -- {name}: {error}"),
            }
        }
    }
}

/// The sides of a `UNION ALL` are often read in place. What they calculate still only has to work for rows of the result.
#[test]
fn failures_in_sides_with_limits() {
    const ROWS: i64 = 3000;
    let numbers: Vec<i64> = (0..ROWS).collect();
    let texts: Vec<Option<String>> = numbers.iter().map(|k| Some(if k % 1000 < 2 { "none".into() } else { k.to_string() })).collect();
    let mut engines = sorting_engines();
    engines.push(("filters together", make_engine(Options { threads: 3, filtering: Filtering::Together, ..Default::default() }).into()));
    let columns = || vec![("k".to_string(), MemoryColumn::typed(Type::Int32, &numbers)), ("s".to_string(), MemoryColumn::text(&texts))];
    engines.iter_mut().for_each(|(_, engine)| engine.add("t", MemoryTable::new(columns())));
    // The first one fails where `k` is large, and the second one for two of 1,000 rows. The others do the same, but never fail.
    let sides = "SELECT 1 AS side, k, 2147483647 - 2000 + k AS x, 'at ' || (2147483647 - 2000 + k) AS y FROM t WHERE k % 3 > 0 UNION ALL SELECT 2, k, CAST(s AS INTEGER), s FROM t UNION ALL SELECT 3, k, 5, NULL FROM t";
    let safe = sides.replace("2147483647", "CAST(2147483647 AS BIGINT)").replace("CAST(s AS INTEGER)", "TRY_CAST(s AS INTEGER)");
    let queries = [
        ("side, x FROM u ORDER BY k, side LIMIT 20 OFFSET 7", true),
        ("side, x FROM u ORDER BY k, side LIMIT 20 OFFSET 3", false),
        ("side, y, x FROM u WHERE k > 5 ORDER BY k, side LIMIT 500", true),
        ("x + side, x || '!', y || x FROM u WHERE k BETWEEN 990 AND 1100 AND side <> 2 ORDER BY k, side LIMIT 50", true),
        ("x, k FROM u ORDER BY k DESC, side LIMIT 2", false),
        ("x, k FROM u ORDER BY k DESC, side LIMIT 2 OFFSET 2", false),
        ("x, k FROM u WHERE side > 1 ORDER BY k DESC, side LIMIT 2", true),
        ("k, x FROM u WHERE k BETWEEN 900 AND 1500 QUALIFY row_number() OVER (PARTITION BY side ORDER BY k) = 3 ORDER BY side", true),
        ("k, y || x FROM u WHERE k BETWEEN 999 AND 1500 QUALIFY row_number() OVER (PARTITION BY side ORDER BY k) = 3", false),
        ("side, sum(x) OVER (ORDER BY k, side) FROM u ORDER BY k, side LIMIT 2 OFFSET 20", false),
        ("k, x FROM u WHERE x > 5 ORDER BY k, side LIMIT 5", false),
        ("k, x FROM u ORDER BY x LIMIT 5", false),
        ("max(x) FROM u LIMIT 5", false),
    ];
    for (query, works) in queries {
        let sql = |sides: &str| format!("WITH u AS ({sides}) SELECT {query}");
        for (name, engine) in &engines {
            let safe = cells(&engine.query(&sql(&safe)).unwrap());
            match engine.query(&sql(sides)) {
                Ok(result) if works => assert_eq!(cells(&result), safe, "{query} -- {name}"),
                Err(Compiler(OutOfRange | NotConverted(_))) if !works => {}
                result => panic!("{query} -- {name}: {:?}", result.map(|result| cells(&result))),
            }
        }
    }
}

/// Without an order, an error in a filter counts if its row comes before the last one that's needed. In the result, it only counts for rows that `OFFSET` doesn't
/// skip.
#[test]
fn failures_after_the_first_rows() {
    const ROWS: i64 = 20_000;
    let directory = Directory::new("expressions-test-first-rows");
    let path = directory.0.join("t.parquet");
    let mut random = Random(11);
    for round in 0..12 {
        // These rows fail, unless another condition rules them out.
        let bad: Vec<i64> = (0..1 + round % 4).map(|_| random.below(ROWS as usize) as i64).collect();
        let list = bad.iter().map(|k| k.to_string()).collect::<Vec<_>>().join(", ");
        let select = format!("SELECT range::INTEGER AS k, (range IN ({list}))::INTEGER AS bad, 'row number ' || range % 7 AS s FROM range({ROWS})");
        duckdb(&format!("COPY ({select}) TO '{}' (FORMAT parquet, ROW_GROUP_SIZE {});\n", path.display(), 2048 * (1 + round)));
        let mut engines = vec![("default", engine())];
        for (name, filtering) in [("filters first", Filtering::First), ("in any order", Filtering::AnyOrder), ("together", Filtering::Together)] {
            engines.push((name, make_engine(Options { threads: 1 + round % 4, filtering, ..Default::default() })));
        }
        engines.iter_mut().for_each(|(_, engine)| engine.add("t", engine.open(&[&path]).unwrap()));
        for (filter, passes) in [
            ("TRUE", (|_| true) as fn(i64) -> bool),
            ("k % 3 = 0", |k| k % 3 == 0),
            ("s LIKE '%5'", |k| k % 7 == 5),
            ("s LIKE '%5' AND k % 100 < 50 AND s <> 'x'", |k| k % 7 == 5 && k % 100 < 50),
        ] {
            let needed: Vec<i64> = (0..ROWS).filter(|k| passes(*k)).collect();
            // The error is in the filter, or in the result, or in a branch that only some of the rows take. Those have to give the
            // same strings as well, although the kernel runs more than once.
            let branch = "CASE WHEN k % 2 = 0 THEN 5 // (1 - bad) ELSE 5 END";
            let text = "regexp_replace(s, '([a-z]+) ([0-9])', '\\2 of the \\1s')";
            for (list, condition, is_taken) in [
                ("k", "5 // (1 - bad) = 5", (|_| true) as fn(i64) -> bool),
                ("k * (5 // (1 - bad))", "TRUE", |_| true),
                ("k", &format!("{branch} = 5"), |k| k % 2 == 0),
                (&format!("k * ({branch}), {text}"), "TRUE", |k| k % 2 == 0),
                ("k", "CASE WHEN k % 2 = 0 THEN 5 ELSE 5 // (1 - bad) END = 5", |k| k % 2 == 1),
                // The condition is null for odd numbers.
                ("k * CASE WHEN nullif(k % 2, 1) = 0 THEN 5 ELSE 5 // (1 - bad) END", "TRUE", |k| k % 2 == 1),
                (&format!("k, CASE WHEN {branch} = 5 THEN {text} END"), &format!("{text} <> 'x'"), |k| k % 2 == 0),
            ] {
                let fails = |k: &i64| bad.contains(k) && is_taken(*k);
                let before = needed.iter().position(fails).unwrap_or(usize::MAX);
                for needed_rows in [1, before.saturating_sub(1), before, before.saturating_add(1), needed.len()] {
                    let end = needed_rows.min(needed.len());
                    let offset = random.below(end + 1);
                    let sql = format!("SELECT {list} FROM t WHERE {filter} AND {condition} LIMIT {} OFFSET {offset}", end - offset);
                    let counts = if list.contains("bad") { &needed[offset..end] } else { &needed[..end] };
                    let should_fail = end > offset && counts.iter().any(fails);
                    for (name, engine) in &engines {
                        let context = format!("{sql} -- {name}, {bad:?} are bad");
                        match engine.query(&sql) {
                            Ok(result) => {
                                assert!(!should_fail, "{context}: it should fail");
                                let factor = if list.starts_with("k *") { 5 } else { 1 };
                                let number = |k: &i64| Some(Cell::Number((k * factor) as i128));
                                let text = |k: &i64| list.contains("regexp").then(|| Some(Cell::Text(format!("row {} of the numbers", k % 7))));
                                let expected: Vec<Vec<_>> = needed[offset..end].iter().map(|k| [number(k)].into_iter().chain(text(k)).collect()).collect();
                                assert_eq!(cells(&result), expected, "{context}");
                            }
                            Err(Compiler(DivisionByZero)) => assert!(should_fail, "{context}: it should not fail"),
                            Err(error) => panic!("{context}: {error}"),
                        }
                    }
                }
            }
        }
    }
}

/// Whether a query fails must not depend on what the statistics say about the rest of it.
#[test]
fn statistics_do_not_hide_failures() {
    let directory = Directory::new("expressions-test-statistics");
    let path = directory.0.join("t.parquet");
    let select = "SELECT range::INTEGER AS k, CASE WHEN range < 5000 THEN 1 ELSE 2147483647 END::INTEGER AS i FROM range(10000)";
    duckdb(&format!("COPY ({select}) TO '{}' (FORMAT parquet, ROW_GROUP_SIZE 2048);\n", path.display()));
    let mut engine = engine();
    engine.add("t", engine.open(&[&path]).unwrap());
    let count = |filter: &str| engine.query(&format!("SELECT count(*) FROM t WHERE {filter}")).map(|result| rows(&result));
    assert_eq!(count("CAST(k AS DATE) < '1970-01-05' AND i + i > 0").unwrap(), [[Some(4)]]);
    assert_eq!(count("i + i > 0 AND k < 4").unwrap(), [[Some(4)]]);
    let filters = [
        "i + i > 0",
        // Both parts could fail as far as the types say, so they are calculated in this order. But most row
        // groups can't match the second one.
        "i + i > 0 AND CAST(k AS DATE) < '1970-01-05'",
        // The second part is the same for all rows.
        "i + i > 0 OR k >= 0",
        "(i + i > 0 AND k > 100000) OR k < 5",
    ];
    for filter in filters {
        assert!(matches!(count(filter), Err(Compiler(OutOfRange))), "{filter}");
    }
}

/// Keys that can be calculated from others have other numbers in the plan than in memory.
#[test]
fn dependent_keys() {
    let mut random = Random(3);
    let columns = columns(500, &mut random);
    let queries = [
        "SELECT i_tiny + 1, b_small + 1, i_tiny, b_small, count(*) FROM t GROUP BY i_tiny + 1, b_small, i_tiny",
        "SELECT i_tiny + b_small, b_small + 1, i_tiny - 1 FROM t GROUP BY i_tiny + b_small, b_small, i_tiny HAVING i_tiny - 1 < b_small - 1",
        "SELECT i_tiny_n + 1, i_tiny_n, i_tiny_n * i_tiny_n, sum(i_tiny_n) FROM t GROUP BY i_tiny_n * i_tiny_n, i_tiny_n + 1, i_tiny_n",
        "SELECT i_tiny + 1, i_tiny + 2, max(i_tiny + 3) FROM t GROUP BY i_tiny + 1, i_tiny + 2",
        "SELECT (i_tiny + 1) * 2, i_tiny + 1, count(i_tiny_n) FROM t GROUP BY (i_tiny + 1) * 2, i_tiny + 1",
    ];
    let queries = queries.map(|sql| Query { ours: sql.into(), duckdb: sql.into() });
    let directory = Directory::new("expressions-test-keys");
    let mut engines = grouping_engines();
    engines.iter_mut().for_each(|(_, engine)| engine.add("t", table(&columns)));
    assert_eq!(compare(&queries, &create_table(&columns, &directory.0), &engines), 0);
}

/// Keys can be the names or positions of columns in the result, which can be expressions or even constants.
#[test]
fn names_and_positions_of_keys() {
    let mut random = Random(4);
    let columns = columns(500, &mut random);
    let queries = [
        "SELECT i_tiny + 1 AS x, count(*) AS n FROM t GROUP BY x HAVING n > 2 AND x < 3",
        "SELECT i_tiny_n * 2, sum(b_small) AS s FROM t GROUP BY 1 HAVING s > 0 OR s IS NULL",
        "SELECT i_tiny > 0 AS positive, day_n IS NULL, avg(i_small) FROM t GROUP BY positive, 2",
        "SELECT 7, i_tiny, count(*) FROM t GROUP BY 1, i_tiny",
        "SELECT 7, count(*) FROM t GROUP BY 1",
        "SELECT 7, count(*) FROM t WHERE i_tiny > 5 GROUP BY 1",
        "SELECT max(i_tiny) + 1 AS largest FROM t HAVING largest > 0",
    ];
    let mut queries = queries.map(|sql| Query { ours: sql.into(), duckdb: sql.into() }).to_vec();
    // DuckDB doesn't find these keys in a larger condition.
    for (key, having, theirs) in [
        ("i_tiny > 0 AND flag", "(i_tiny > 0 AND flag) AND count(*) > 5", "k AND n > 5"),
        ("i_tiny > 0 AND flag", "(i_tiny > 0 AND flag) OR count(*) < 0", "k OR n < 0"),
        ("i_tiny_n > 0 AND flag_n", "((i_tiny_n > 0 AND flag_n)) IS NOT NULL AND NOT (i_tiny_n > 0 AND flag_n)", "NOT k"),
        ("i_tiny > 0 OR flag", "(i_tiny > 0 OR flag) AND count(*) > 5", "k AND n > 5"),
    ] {
        queries.push(Query { ours: format!("SELECT {key}, count(*) FROM t GROUP BY {key} HAVING {having}"), duckdb: format!("SELECT * FROM (SELECT {key} AS k, count(*) AS n FROM t GROUP BY 1) WHERE {theirs}") });
    }
    let directory = Directory::new("expressions-test-names");
    let mut engine = engine();
    engine.add("t", table(&columns));
    assert_eq!(compare(&queries, &create_table(&columns, &directory.0), &[("default", engine.into())]), 0);
}

/// `x IN (...)` with a few and with many constants of each type, close together and far apart. Some of them are values of the column.
#[test]
fn long_lists() {
    let mut random = Random(8);
    // Infinity and NaN have no short name.
    let columns: Vec<TestColumn> = columns(9000, &mut random).into_iter().filter(|c| c.ty != Type::Boolean && !c.name.contains("odd")).collect();
    let mut queries = vec![];
    for (number, column) in columns.iter().enumerate() {
        let name = &column.name;
        for count in [2, 5, 11, 40, 300, 3000] {
            let mut value = || {
                let value = random.pick(&column.values).unwrap_or(0);
                let (min, max) = limits(column.ty);
                // Floats next to each other print differently in DuckDB.
                let is_near = !column.ty.is_float() && random.below(3) == 0;
                if is_near { value.saturating_add(random.below(9) as i64 - 4).clamp(min, max) } else { value }
            };
            let mut list: Vec<String> = (0..count).map(|_| constant(value(), column.ty)).collect();
            if number % 5 == 0 {
                list.push("NULL".into());
            }
            let list = list.join(", ");
            let other = columns[random.below(columns.len())].name.clone();
            queries.extend([
                format!("SELECT count(*), sum(i_sorted), max({other}) FROM t WHERE {name} IN ({list})"),
                format!("SELECT count(*), sum(i_sorted) FROM t WHERE {name} NOT IN ({list}) AND i_small < 1500"),
                format!("SELECT {name} IN ({list}) AS y, i_tiny, count(*) FROM t GROUP BY y, i_tiny"),
                format!("SELECT i_small, max({name}) FROM t WHERE i_medium > 0 OR {name} IN ({list}) GROUP BY i_small HAVING max({name}) IN ({list})"),
                format!("SELECT sum(CASE WHEN {name} NOT IN ({list}) THEN i_medium ELSE 1 END), count(*) FILTER (WHERE {name} IN ({list})) FROM t"),
            ]);
        }
    }
    let queries: Vec<Query> = queries.into_iter().map(|sql| Query { ours: sql.clone(), duckdb: sql }).collect();
    let directory = Directory::new("expressions-test-lists");
    let setup = create_table(&columns, &directory.0);
    let path = directory.0.join("t.parquet");
    duckdb(&format!("{setup}COPY t TO '{}' (FORMAT parquet, ROW_GROUP_SIZE 2048);\n", path.display()));
    let mut engines = [("in memory, together", Filtering::Together), ("in memory, filters first", Filtering::First)].map(|(name, filtering)| {
        let mut engine = make_engine(Options { threads: 3, filtering, ..Default::default() });
        engine.add("t", table(&columns));
        (name, engine.into())
    }).into_iter().collect::<Vec<(_, InTime)>>();
    let mut in_files = engine();
    in_files.add("t", in_files.open(&[&path]).unwrap());
    engines.push(("in files", in_files.into()));
    assert_eq!(compare(&queries, &setup, &engines), 0);
}

/// There's no limit for how many constants there can be.
#[test]
fn huge_lists() {
    let numbers: Vec<i64> = (0..200_000).map(|i| i * 7).collect();
    let columns = [("a", MemoryColumn::typed(Type::Int32, &numbers)), ("b", MemoryColumn::int64(&numbers.iter().map(|a| a << 35).collect::<Vec<_>>()))];
    let list = |numbers: &mut dyn Iterator<Item = i64>| numbers.map(|n| n.to_string()).collect::<Vec<_>>().join(", ");
    // One of them has 100,000 numbers that are close together, and the other one the same number that are far apart. A third and all of them are in the table.
    let sql = format!("SELECT count(*) FILTER (WHERE a IN ({})), count(*) FILTER (WHERE b NOT IN ({})) FROM t", list(&mut (0..100_000).map(|n| n * 3)), list(&mut (0..100_000).map(|n| (n * 14) << 35)));
    assert_eq!(row(&columns, &sql).unwrap(), ["14286", "100000"]);
}

#[test]
fn averages_of_huge_sums() {
    let column = |values: &[i64]| [("v", MemoryColumn::int64(values))];
    let sql = "SELECT avg(v), avg(v) > 9 FROM t";
    let (max, min) = (i64::MAX, i64::MIN);
    assert_eq!(row(&column(&[max, max, max]), sql).unwrap(), ["9.223372036854776e+18", "true"]);
    assert_eq!(row(&column(&[min, min, max, max]), sql).unwrap(), ["-0.5", "false"]);
    assert_eq!(row(&column(&[7, 10]), sql).unwrap(), ["8.5", "false"]);
    let error = row(&column(&[max, max, max]), "SELECT avg(v), sum(v) FROM t").unwrap_err();
    assert!(matches!(error, Compiler(SumOverflow)), "{error}");
}

/// There's no limit on how many there are.
#[test]
fn many_aggregates() {
    let numbers: Vec<i64> = (0..5000).collect();
    let columns = [("k", MemoryColumn::typed(Type::Int32, &numbers.iter().map(|n| n % 3).collect::<Vec<_>>())), ("a", MemoryColumn::typed(Type::Int32, &numbers))];
    let total: i64 = numbers.iter().sum();
    let squares: i64 = numbers.iter().map(|n| n * n).sum();
    for count in [1, 19, 20, 21, 90, 95, 400, 1000] {
        // The first ones only need a single sum, and the others can't share anything.
        let sums: Vec<String> = (0..count).map(|i| format!("sum(a + {i}), sum(a * a - a * {i})")).collect();
        let expected: Vec<String> = (0..count).flat_map(|i| [total + 5000 * i, squares - total * i]).map(|sum| sum.to_string()).collect();
        assert_eq!(row(&columns, &format!("SELECT {} FROM t WHERE a >= 0", sums.join(", "))).unwrap(), expected, "{count}");
        // Three groups that add up to the same.
        let sums: Vec<String> = (0..count).map(|i| format!("sum(a * a - a * {i})")).collect();
        if count > 400 {
            continue;
        }
        let mut engine = engine();
        engine.add("t", MemoryTable::new(columns.iter().map(|(name, column)| (name.to_string(), column.clone())).collect()));
        let result = engine.query(&format!("SELECT {} FROM t GROUP BY k", sums.join(", "))).unwrap();
        let number = |value| if let Some(Value::Integer(value)) = value { value } else { panic!() };
        let mut added = vec![0; count as usize];
        for row in result.rows.iter() {
            added.iter_mut().zip(row).for_each(|(sum, value)| *sum += number(value));
        }
        let expected: Vec<i64> = (0..count).map(|i| squares - total * i).collect();
        assert_eq!(added, expected, "{count} in groups");
    }
}

/// Neither is there one on how many columns can be sorted, apart from the size of a row.
#[test]
fn many_sorted_columns() {
    let numbers: Vec<i64> = (0..5000).map(|n| n * 7919 % 5000).collect();
    let columns = vec![("k".to_string(), MemoryColumn::typed(Type::Int32, &numbers)), ("wide".into(), MemoryColumn::int64(&numbers.iter().map(|n| n << 40).collect::<Vec<_>>()))];
    let mut engine = engine();
    engine.add("t", MemoryTable::new(columns));
    for (count, limit) in [(100, 2), (400, 2), (400, 5000), (3000, 2)] {
        let list = |item: &dyn Fn(i64) -> String| (0..count).map(item).collect::<Vec<_>>().join(", ");
        for (sql, error) in [
            (format!("SELECT k, {} FROM t ORDER BY wide LIMIT {limit}", list(&|i| format!("wide + k * {i}"))), ""),
            (format!("SELECT k, {} FROM t GROUP BY k ORDER BY max(wide) LIMIT {limit}", list(&|i| format!("sum(wide + k * {i})"))), "groups with more than 1000 numbers"),
            (format!("SELECT k FROM t ORDER BY {} LIMIT {limit}", list(&|i| format!("wide + k * {i}"))), "sorting by more than 1000 keys"),
        ] {
            if count > 1000 && !error.is_empty() {
                assert_eq!(engine.query(&sql).unwrap_err().to_string(), format!("not supported: {error}"));
                continue;
            }
            let result = engine.query(&sql).unwrap();
            assert_eq!(result.rows.len(), limit);
            for (row, k) in result.rows.iter().zip(0..) {
                let row: Vec<i64> = row.map(|value| if let Some(Value::Integer(value)) = value { value } else { panic!() }).collect();
                assert!(row[0] == k && row[1..].iter().zip(0..).all(|(value, i)| *value == (k << 40) + k * i), "{sql}");
            }
        }
    }
}

/// Only whole numbers and decimals fail, and only in rows that matter.
#[test]
fn division_by_zero() {
    let floats = [0.0, 2.0, f64::NAN].map(|float| float.to_bits() as i64);
    let columns = [
        ("k", MemoryColumn::typed(Type::Int32, &[1, 2, 3])),
        ("zero", MemoryColumn::typed(Type::Int32, &[0, 5, 5])),
        ("wide", MemoryColumn::nullable(Type::Int64, &[Some(i64::MIN), None, Some(1 << 60)])),
        ("minus", MemoryColumn::int64(&[-1, 0, 3])),
        ("price", MemoryColumn::typed(Type::Decimal { digits: 9, scale: 2 }, &[0, 150, 7])),
        ("x", MemoryColumn::typed(Type::Float64, &floats)),
    ];
    let run = |sql: &str| row(&columns, sql);
    for sql in [
        "SELECT max(k // zero) FROM t",
        "SELECT max(k % zero) FROM t",
        "SELECT max(k // 0) FROM t",
        "SELECT max(price % price) FROM t",
        "SELECT count(*) FROM t WHERE k % zero < 9",
        "SELECT count(*) FROM t WHERE k > 1 OR k // zero < 9",
        "SELECT k, max(k) // max(zero) FROM t GROUP BY k",
        "SELECT k FROM t ORDER BY k % zero LIMIT 1",
        "SELECT max(wide // zero) FROM t",
    ] {
        let error = run(sql).unwrap_err();
        assert!(matches!(error, Compiler(DivisionByZero)), "{sql}: {error}");
    }
    // In loops over batches, rows and groups.
    for sql in ["SELECT max(wide // minus) FROM t", "SELECT wide // minus FROM t", "SELECT max(wide) // min(minus) FROM t WHERE k = 1"] {
        let error = run(sql).unwrap_err();
        assert!(matches!(error, Compiler(OutOfRange)), "{sql}: {error}");
    }
    for (sql, expected) in [
        ("SELECT max(k // zero) FROM t WHERE k > 1", "0"),
        ("SELECT count(*) FROM t WHERE k // zero < 9 AND zero <> 0", "2"),
        ("SELECT count(*) FROM t WHERE zero = 0 OR k // zero < 9", "3"),
        ("SELECT count(k // zero) FROM t", "3"),
        // Null divided by 0 is null.
        ("SELECT max(wide // minus) FROM t WHERE k > 1", "384307168202282325"),
        ("SELECT max(wide % minus) FROM t WHERE k <> 2", "1"),
        ("SELECT max(-7 // k) FROM t", "-2"),
        ("SELECT min(-7 % k) FROM t", "-1"),
        ("SELECT max(k / zero) FROM t", "inf"),
        ("SELECT min(-price / zero) FROM t WHERE k < 2", "nan"),
        ("SELECT min((price - 1) / zero) FROM t WHERE k < 2", "-inf"),
        ("SELECT max(k / x) FROM t WHERE k < 3", "inf"),
        ("SELECT max(k % x) FROM t WHERE k < 2", "nan"),
        ("SELECT max(5 / 2) FROM t", "2.5"),
    ] {
        assert_eq!(run(sql).unwrap(), [expected], "{sql}");
    }
}

/// DuckDB fails in the same cases, apart from rows that a condition rules out.
#[test]
fn casting_floats() {
    let floats = [2.5, 3.5, -2.5, 1e300, f64::NAN, 3.4028235677973366e38, 9223372036854774784.0, 9223372036854775808.0, 2147483647.4999998, 2147483647.5,
        -2147483648.5, -2147483649.0, -9223372036854775808.0, -9223372036854777856.0];
    let numbers: Vec<i64> = (0..floats.len() as i64).collect();
    let columns = [("k", MemoryColumn::typed(Type::Int32, &numbers)), ("x", MemoryColumn::typed(Type::Float64, &floats.map(|float| float.to_bits() as i64)))];
    for (k, ty, expected) in [
        (0, "INTEGER", Some("2")),
        (1, "INTEGER", Some("4")),
        (2, "BIGINT", Some("-2")),
        (0, "DECIMAL(3, 0)", Some("3")),
        (2, "DECIMAL(3, 0)", Some("-3")),
        (0, "DECIMAL(2, 2)", None),
        (3, "FLOAT", None),
        (3, "BIGINT", None),
        (3, "BOOLEAN", Some("true")),
        (4, "INTEGER", None),
        (4, "DECIMAL(18, 2)", None),
        (4, "FLOAT", Some("nan")),
        (4, "BOOLEAN", Some("true")),
        // Halfway between the largest float and infinity.
        (5, "FLOAT", None),
        (6, "BIGINT", Some("9223372036854774784")),
        (7, "BIGINT", None),
        (8, "INTEGER", Some("2147483647")),
        (9, "INTEGER", None),
        (10, "INTEGER", Some("-2147483648")),
        (11, "INTEGER", None),
        (12, "BIGINT", Some("-9223372036854775808")),
        (13, "BIGINT", None),
    ] {
        // In loops over batches, and over groups.
        for value in [format!("max(CAST(x AS {ty}))"), format!("CAST(max(x) AS {ty})")] {
            let sql = format!("SELECT {value} FROM t WHERE k = {k}");
            match (row(&columns, &sql), expected) {
                (Ok(row), Some(expected)) => assert_eq!(row, [expected], "{sql} of {}", floats[k]),
                (Err(Compiler(OutOfRange)), None) => {}
                (result, _) => panic!("{sql} of {}: {result:?}", floats[k]),
            }
            let sql = sql.replace("CAST", "TRY_CAST");
            assert_eq!(row(&columns, &sql).unwrap(), [expected.unwrap_or("NULL")], "{sql} of {}", floats[k]);
        }
    }
    // Only the third one doesn't rule out the number that's too large for a FLOAT.
    for (condition, expected) in [
        ("x BETWEEN -9 AND 9 AND CAST(x AS INTEGER) = 2", Some("1")),
        ("NOT (x BETWEEN -9 AND 9) OR CAST(x AS INTEGER) = 2", Some("12")),
        ("x > 1e39 OR CAST(x AS FLOAT) < 0", None),
        ("x > 3e38 OR CAST(x AS FLOAT) < 0", Some("8")),
    ] {
        match (row(&columns, &format!("SELECT count(*) FROM t WHERE {condition}")), expected) {
            (Ok(row), Some(expected)) => assert_eq!(row, [expected], "{condition}"),
            (Err(Compiler(OutOfRange)), None) => {}
            (result, _) => panic!("{condition}: {result:?}"),
        }
    }
}

/// `TRY_CAST` between all numbers and days, around the last values for which it's possible.
#[test]
fn casting_or_null() {
    let decimal = |digits, scale| Type::Decimal { digits, scale };
    let numbers = [Type::Int32, Type::Int64, decimal(4, 1), decimal(9, 2), decimal(18, 0), decimal(18, 6), Type::Float32, Type::Float64];
    // DuckDB doesn't have casts between these and numbers.
    let days = [Type::Date, Type::Timestamp, Type::TimestampNs];
    let around = |ty: Type| -> Vec<i64> {
        let powers = (0..63).flat_map(|bits| [1i64 << bits, 3 << bits >> 1]).chain((0..19).flat_map(|digits| [10i64.pow(digits), 5 * 10i64.pow(digits - digits / 18)]));
        let near: Vec<i64> = powers.flat_map(|number| [number - 1, number, number.saturating_add(1)]).flat_map(|number| [number, -number]).chain([0, i64::MAX, i64::MIN]).collect();
        match ty {
            Type::Float32 => near.iter().map(|number| (*number as f32).to_bits() as i32 as i64).chain([1e30f32, f32::MAX, f32::NAN, f32::INFINITY, -0.5, 0.05, -0.0].map(|float| float.to_bits() as i32 as i64)).collect(),
            Type::Float64 => near.iter().map(|number| *number as f64).chain([1e300, 3.4028235e38, 3.4028236e38, -1e39, f64::NAN, f64::INFINITY, f64::NEG_INFINITY, -0.5, 0.05, 999.95, 1e-300]).map(|float| float.to_bits() as i64).collect(),
            _ => near.into_iter().filter(|number| (limits(ty).0..=limits(ty).1).contains(number)).collect(),
        }
    };
    for all in [&numbers[..], &days] {
        // We round nanoseconds in another way, but they always fit.
        for from in all.iter().filter(|from| **from != Type::TimestampNs) {
            let mut values: Vec<Option<i64>> = around(*from).into_iter().map(Some).collect();
            // Some batches without any null, and some with them.
            values = values.iter().copied().cycle().take(4096).chain(values.iter().copied().flat_map(|value| [value, None])).collect();
            let column = TestColumn::new("x", *from, values, true);
            let directory = Directory::new(&format!("casting-or-null-{from}").replace(['(', ')', ',', ' '], "-"));
            let setup = create_table(std::slice::from_ref(&column), &directory.0);
            let mut engine = engine();
            engine.add("t", table(std::slice::from_ref(&column)));
            // Everything can become a `DOUBLE`, but for decimals with many digits, the last ones aren't the same as in DuckDB.
            let queries: Vec<String> = all.iter().filter(|to| **to != Type::Float64).flat_map(|to| {
                let cast = format!("TRY_CAST(x AS {})", sql_type(*to));
                [
                    format!("SELECT {cast} AS y, count(*), count({cast}) FROM t GROUP BY y"),
                    format!("SELECT count({cast}), min({cast}), max({cast}), count(*) FILTER (WHERE {cast} IS NULL) FROM t"),
                    format!("SELECT x, {cast} FROM t WHERE {cast} IS NOT NULL AND x IS NOT NULL"),
                    // A cast of a group.
                    format!("SELECT x, TRY_CAST(max(x) AS {}) FROM t GROUP BY x", sql_type(*to)),
                ]
            }).collect();
            for (query, expected) in queries.iter().zip(expected(&setup, &queries)) {
                check_any_order(query, &engine.query(query).unwrap_or_else(|error| panic!("{query} from {from}: {error}")), &expected);
            }
        }
    }
}

/// Only the cast itself can be null. And where it is, nothing fails that uses it.
#[test]
fn casts_that_are_null() {
    let columns = [("k", MemoryColumn::int64(&[1, 2, 3, 4])), ("x", MemoryColumn::int64(&[5, 3_000_000_000, i64::MAX, -7])), ("s", MemoryColumn::text(&[Some("a"), Some("b"), None, Some("d")]))];
    for (select, expected) in [
        ("sum(TRY_CAST(x AS INTEGER))", Some("-2")),
        ("count(*) FILTER (WHERE TRY_CAST(x AS INTEGER) = 5)", Some("1")),
        ("string_agg('n' || TRY_CAST(x AS INTEGER), ',' ORDER BY k)", Some("n5,n-7")),
        ("sum(coalesce(TRY_CAST(x AS INTEGER), k))", Some("3")),
        ("sum(TRY_CAST(TRY_CAST(x AS INTEGER) AS DECIMAL(2, 1)))", Some("-2.0")),
        ("sum(TRY_CAST(x // 1000 AS INTEGER))", Some("3000000")),
        ("count(TRY_CAST(x + 1 AS INTEGER))", None),
        ("count(TRY_CAST(x + 1 AS INTEGER)) FILTER (WHERE k < 3)", Some("1")),
        ("sum(TRY_CAST(3000000000 AS INTEGER)), sum(TRY_CAST(7::BIGINT AS INTEGER)), sum(TRY_CAST(NULL::BIGINT AS INTEGER))", Some("NULL,28,NULL")),
        ("(SELECT count(*) FROM t AS u JOIN t ON TRY_CAST(u.x AS INTEGER) = t.k + 1)", Some("1")),
        ("(SELECT count(*) FROM t AS u LEFT JOIN t ON t.k = TRY_CAST(u.x AS INTEGER) + 11 WHERE t.k IS NULL)", Some("3")),
    ] {
        match (row(&columns, &format!("SELECT {select} FROM t")), expected) {
            (Ok(row), Some(expected)) => assert_eq!(row.join(","), expected, "{select}"),
            (Err(Compiler(OutOfRange)), None) => {}
            (result, _) => panic!("{select}: {result:?}"),
        }
    }
}

/// Runs a query that says for each row whether something is right, and one that counts these rows, because loops over
/// batches have code of their own.
pub fn check_rows_and_batches(columns: &[(&str, MemoryColumn)], condition: &str) {
    let mut engine = engine();
    engine.add("t", MemoryTable::new(columns.iter().map(|(name, column)| (name.to_string(), column.clone())).collect()));
    let values = |sql: &str| -> Vec<String> { engine.query(sql).unwrap().rows.iter().map(|mut row| row.next().unwrap().unwrap().to_string()).collect() };
    let each = values(&format!("SELECT {condition} FROM t"));
    let wrong: Vec<usize> = (0..each.len()).filter(|row| each[*row] != "true").collect();
    assert!(wrong.is_empty(), "{condition}: wrong in rows {wrong:?}");
    assert_eq!(values(&format!("SELECT count(*) FROM t WHERE {condition}")), [each.len().to_string()], "{condition}");
}

/// Numbers around multiples of the divisor, where rounding matters the most. How large they can be decides how they are
/// divided.
#[test]
fn dividing_whole_numbers() {
    let mut random = Random(8);
    for bits in [20, 31, 49, 50, 51, 53, 60, 63] {
        let largest = i64::MAX >> (63 - bits);
        for divisor in [1, 2, 3, 7, 10, 60, 1000, 1024, 86_400, 1_000_003, 1 << 40, 999_999_999_999, i64::MAX] {
            for divisor in [divisor, -divisor] {
                let numbers: Vec<i64> = (0..400)
                    .map(|i| {
                        let any = (random.next() as i64 >> (63 - bits)).clamp(-largest, largest);
                        let multiple = any / divisor * divisor;
                        [any, multiple, multiple.saturating_add(1), multiple.saturating_sub(1), largest, -largest][i % 6].clamp(-largest, largest)
                    })
                    .collect();
                let column = |calculate: &dyn Fn(i64) -> i64| MemoryColumn::int64(&numbers.iter().map(|n| calculate(*n)).collect::<Vec<_>>());
                // The last ones make sure that the divisor isn't known while compiling.
                let columns = [
                    ("n", column(&|n| n)),
                    ("quotient", column(&|n| n / divisor)),
                    ("rest", column(&|n| n % divisor)),
                    ("divisor", MemoryColumn::int64(&[vec![divisor; 399], vec![if divisor == 1 { 2 } else { 1 }]].concat())),
                    ("row", MemoryColumn::int64(&(0..400).collect::<Vec<_>>())),
                ];
                check_rows_and_batches(&columns, &format!("n // ({divisor}) = quotient AND n % ({divisor}) = rest"));
                check_rows_and_batches(&columns, "row = 399 OR (n // divisor = quotient AND n % divisor = rest)");
            }
        }
    }
}

/// Also where the quotient is too large for a float.
#[test]
fn remainders_of_floats() {
    let mut random = Random(9);
    let mut unusual = vec![0.0, -0.0, 1.0, 0.1, f64::MAX, f64::MIN, f64::MIN_POSITIVE, 5e-324, 1e-150, 1e300, -1e-300, f64::INFINITY, f64::NEG_INFINITY, f64::NAN];
    unusual.extend((0..30).map(|i| f64::from_bits(random.next() & !(0x7ff << 52) | (i * 70) << 52)));
    let pairs: Vec<(f64, f64)> = unusual.iter().flat_map(|x| unusual.iter().map(move |y| (*x, *y))).collect();
    let bits = |float: f64| float.to_bits() as i64;
    let narrow = |float: f32| float.to_bits() as i32 as i64;
    let wide_column = |values: &dyn Fn((f64, f64)) -> f64| MemoryColumn::typed(Type::Float64, &pairs.iter().map(|pair| bits(values(*pair))).collect::<Vec<_>>());
    let narrow_column = |values: &dyn Fn((f64, f64)) -> f32| MemoryColumn::typed(Type::Float32, &pairs.iter().map(|pair| narrow(values(*pair))).collect::<Vec<_>>());
    let columns = [
        ("x", wide_column(&|(x, _)| x)),
        ("y", wide_column(&|(_, y)| y)),
        ("rest", wide_column(&|(x, y)| x % y)),
        ("f", narrow_column(&|(x, _)| x as f32)),
        ("g", narrow_column(&|(_, y)| y as f32)),
        ("small_rest", narrow_column(&|(x, y)| x as f32 % y as f32)),
    ];
    check_rows_and_batches(&columns, "x % y = rest");
    check_rows_and_batches(&columns, "f % g = small_rest");
    for divisor in unusual.iter().filter(|divisor| divisor.is_finite()) {
        let columns = [("x", wide_column(&|(x, _)| x)), ("rest", wide_column(&|(x, _)| x % divisor))];
        check_rows_and_batches(&columns, &format!("x % ({divisor:e}) = rest"));
    }
}

/// Where DuckDB fails, or rounds to the next day.
#[test]
fn nanoseconds() {
    const DAY: i64 = compiler::DAY * 1000;
    let moment = 19_783 * DAY + 36_012_123_456_000;
    let nanos = [moment + 789, moment + 1, -1, i64::MIN + 2, i64::MAX - 1, moment];
    // The last ones are in the years 9999 and 1.
    let micros = [moment / 1000, moment / 1000 + 1, 0, 2_932_896 * compiler::DAY, -719_162 * compiler::DAY, moment / 1000];
    let columns = [
        ("i", MemoryColumn::int64(&[1, 2, 3, 4, 5, 6])),
        ("t", MemoryColumn::typed(Type::TimestampNs, &nanos)),
        ("us", MemoryColumn::typed(Type::Timestamp, &micros)),
        ("d", MemoryColumn::typed(Type::Date, &micros.map(|micros| micros.div_euclid(compiler::DAY)))),
    ];
    // Which rows pass, as a sum of powers of 10.
    let passing = |condition: &str| {
        let sql = format!("SELECT sum(CASE i WHEN 1 THEN 1 WHEN 2 THEN 10 WHEN 3 THEN 100 WHEN 4 THEN 1000 WHEN 5 THEN 10000 ELSE 100000 END) FROM t WHERE {condition}");
        row(&columns, &sql).unwrap()[0].clone()
    };
    for (condition, expected) in [
        ("t = TIMESTAMP '2024-03-01 10:00:12.123456'", "100000"),
        ("t > TIMESTAMP '2024-03-01 10:00:12.123456'", "10011"),
        ("t = TIMESTAMP '2024-03-01 10:00:12.123456789'", "1"),
        ("t = '2024-03-01 10:00:12.123456001'", "10"),
        ("t <= '2024-03-01 10:00:12.123456001'", "101110"),
        ("t IN ('2024-03-01 10:00:12.123456001', TIMESTAMP '2024-03-01 10:00:12.123456', TIMESTAMP '3000-01-01', DATE '1000-01-01', '3000-01-01')", "100010"),
        ("us IN (TIMESTAMP_NS '2024-03-01 10:00:12.123456001', TIMESTAMP_NS '2024-03-01 10:00:12.123456000')", "100001"),
        ("us = TIMESTAMP '2024-03-01 10:00:12.123456001'", "NULL"),
        ("us < TIMESTAMP '2024-03-01 10:00:12.123456001'", "110101"),
        // Too far away for nanoseconds.
        ("t < TIMESTAMP '3000-01-01'", "111111"),
        ("t >= '3000-01-01'", "NULL"),
        ("t > DATE '1000-01-01'", "111111"),
        ("t <> TIMESTAMP '3000-01-01'", "111111"),
        ("t BETWEEN DATE '1000-01-01' AND '9999-12-31'", "111111"),
        ("CAST(us AS TIMESTAMP_NS) > '2000-01-01'", "101011"),
        // The same between columns.
        ("t = us", "100000"),
        ("t <> us", "11111"),
        ("t < us", "1110"),
        ("t <= us", "101110"),
        ("us < t", "10001"),
        ("us >= t", "101110"),
        ("t > d", "110011"),
        ("d = t", "NULL"),
        ("CAST(t AS DATE) = d", "100011"),
    ] {
        assert_eq!(passing(condition), expected, "{condition}");
    }
    let value = |expr: &str, i: usize| row(&columns, &format!("SELECT max({expr}) FROM t WHERE i = {i}")).map(|row| row[0].clone());
    for (expr, i, expected) in [
        ("t", 1, "2024-03-01 10:00:12.123456789"),
        ("CAST(t AS TIMESTAMP)", 1, "2024-03-01 10:00:12.123456"),
        ("CAST(t AS TIMESTAMP)", 3, "1969-12-31 23:59:59.999999"),
        ("CAST(t AS DATE)", 3, "1969-12-31"),
        ("date_trunc('second', t)", 3, "1969-12-31 23:59:59"),
        ("date_trunc('day', t)", 4, "1677-09-21 00:00:00"),
        ("date_trunc('microsecond', t)", 1, "2024-03-01 10:00:12.123456"),
        ("t + INTERVAL '1' MONTH - INTERVAL '1' MONTH", 4, "1677-09-21 00:12:43.145224194"),
        ("t - INTERVAL '1' MONTH + INTERVAL '1' MONTH", 5, "2262-04-11 23:47:16.854775806"),
        // After only the month, these would be out of range.
        ("t + INTERVAL '1 month -31 days'", 5, "2262-04-10 23:47:16.854775806"),
        ("t + INTERVAL '1 month -31 days 24 hours'", 5, "2262-04-11 23:47:16.854775806"),
        ("t - INTERVAL '1 month -31 days'", 4, "1677-09-21 00:12:43.145224194"),
        ("t - INTERVAL '1 month -30 days -24 hours'", 4, "1677-09-21 00:12:43.145224194"),
        ("CASE WHEN i = 1 THEN t ELSE us END", 1, "2024-03-01 10:00:12.123456789"),
        ("CASE WHEN i = 1 THEN us ELSE t END", 1, "2024-03-01 10:00:12.123456"),
        ("CASE WHEN i = 1 THEN t ELSE '3000-01-01' END", 1, "2024-03-01 10:00:12.123456789"),
    ] {
        assert_eq!(value(expr, i).unwrap(), expected, "{expr} of row {i}");
    }
    for (expr, i) in [
        ("CAST(us AS TIMESTAMP_NS)", 4),
        ("CAST(d AS TIMESTAMP_NS)", 5),
        ("CASE WHEN i = 1 THEN t ELSE us END", 4),
        ("CASE WHEN i = 1 THEN t ELSE '3000-01-01' END", 2),
        ("t + INTERVAL '1' SECOND", 5),
        ("t - INTERVAL '1' MONTH", 4),
        ("t + INTERVAL '1' MICROSECOND", 5),
        ("t + INTERVAL '1 month -29 days'", 5),
        ("t - INTERVAL '1 month -30 days -23 hours -59 minutes'", 4),
    ] {
        assert!(matches!(value(expr, i), Err(Compiler(OutOfRange))), "{expr} of row {i}: {:?}", value(expr, i));
    }
}
