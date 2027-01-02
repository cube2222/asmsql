//! Test data, and DuckDB to compare with.

use compiler::DAY;
pub use compiler::{Decision, GaveUp};
use ::lines::{CsvFormat, JsonFormat, LineOptions};
use extension::{GivenOption, Setting};
use parquet::{ParquetFormat, ParquetOptions};
use runtime::{
    ByCode, Cancel, ColumnType, Engine, Filtering, Folder, GroupOptions, MergeEarly, OptimizerOptions, Options, QueryResult, SortOptions, SpillOptions, Storage,
    Strategy, Table, Type, UseZstd, Value, Zone, lines_of_record,
};
pub use runtime::{Detail, EntryKind};
use std::{
    io::Write,
    ops::{Deref, DerefMut},
    panic::{AssertUnwindSafe, catch_unwind, resume_unwind},
    sync::{Arc, mpsc::{RecvTimeoutError, channel}},
    time::Duration,
    path::{Path, PathBuf},
    process::{Command, Stdio},
};

/// For engines in tests: few threads, because many tests run at once, and the time zone that DuckDB has there as well.
pub fn options() -> Options {
    Options { threads: 3, time_zone: Zone::utc(), ..Default::default() }
}

/// All tests get their engines from here, so that only this has to know how one is made, and with which formats.
pub fn make_engine(options: Options) -> Engine {
    with_formats(options, ParquetOptions::default(), LineOptions::default())
}

/// The same with options for Parquet files.
pub fn with_parquet(options: Options, parquet: ParquetOptions) -> Engine {
    with_formats(options, parquet, LineOptions::default())
}

/// The same with options for CSV and JSON.
pub fn with_lines(options: Options, lines: LineOptions) -> Engine {
    with_formats(options, ParquetOptions::default(), lines)
}

fn with_formats(options: Options, parquet: ParquetOptions, lines: LineOptions) -> Engine {
    Engine::new(options).with_format(CsvFormat { options: lines.clone() }).with_format(JsonFormat { options: lines }).with_format(ParquetFormat { options: parquet })
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum LineFormat {
    Json,
    /// With something between the values. If it's not known what, that's found out from the first rows.
    Csv { delimiter: Option<u8> },
}

/// Files with JSON or CSV as a single table.
pub fn open_lines(engine: &Engine, format: LineFormat, files: Vec<Arc<dyn Storage>>) -> runtime::Result<Table> {
    match format {
        LineFormat::Json => engine.open_storage("json", &[], files),
        LineFormat::Csv { delimiter } => {
            let options = delimiter.map(|delimiter| GivenOption { name: "delim", setting: Setting::Text((delimiter as char).to_string()) });
            engine.open_storage("csv", options.as_slice(), files)
        }
    }
}

pub fn engine() -> Engine {
    make_engine(options())
}

pub const TOO_LONG: &str = "this takes too long";

/// Runs a query that may have no end because of a mistake. After this many seconds, it's cancelled, and the test fails with it.
pub fn query_in_time(engine: &Engine, sql: &str, seconds: u64) -> runtime::Result<runtime::QueryResult> {
    let limit = Duration::from_secs(seconds);
    let (cancel, (done, wait)) = (Cancel::new(), channel::<()>());
    let to_cancel = cancel.clone();
    std::thread::scope(|scope| {
        let watcher = scope.spawn(move || {
            let has_time = || wait.recv_timeout(limit) != Err(RecvTimeoutError::Timeout);
            let is_late = !has_time();
            if is_late {
                to_cancel.cancel();
                if !has_time() {
                    eprintln!("still busy long after it was cancelled: {sql}");
                }
            }
            is_late
        });
        let result = catch_unwind(AssertUnwindSafe(|| engine.query_with(sql, &cancel)));
        drop(done);
        assert!(!watcher.join().unwrap(), "{TOO_LONG}: {sql}");
        result.unwrap_or_else(|panic| resume_unwind(panic))
    })
}

/// Engines that filter in different ways. Queries can take turns with them.
pub fn filtering_engines() -> [Engine; 4] {
    [Filtering::First, Filtering::Together, Filtering::Adaptive, Filtering::AnyOrder].map(|filtering| make_engine(Options { filtering, ..options() }))
}

/// An engine whose queries fail if they take far too long. Otherwise, nobody would notice for a long time that threads wait for each other forever, or that something is far slower than it
/// should be.
pub struct InTime(Engine);

/// How many seconds. Tests are slow while others run, so that's a lot.
const MOST_TIME: u64 = 120;

impl InTime {
    pub fn query(&self, sql: &str) -> runtime::Result<runtime::QueryResult> {
        query_in_time(&self.0, sql, MOST_TIME)
    }
}

impl From<Engine> for InTime {
    fn from(engine: Engine) -> Self {
        InTime(engine)
    }
}

impl Deref for InTime {
    type Target = Engine;

    fn deref(&self) -> &Engine {
        &self.0
    }
}

impl DerefMut for InTime {
    fn deref_mut(&mut self) -> &mut Engine {
        &mut self.0
    }
}

/// Engines that group in different ways, which are chosen so that rare cases happen all the time.
pub fn grouping_engines() -> Vec<(&'static str, InTime)> {
    random::some_of(0, all_grouping_engines())
}

pub fn all_grouping_engines() -> Vec<(&'static str, InTime)> {
    // Otherwise, most tables here would be too small for some of the ways.
    let groups = |strategy, merge_size, hash_mask| GroupOptions { look_at_slots: 0, strategy, table_size: 0, merge_size, hash_mask, many_groups: 1, few_rows: 1 << 20, large_texts: 5000, by_code: if merge_size == 1 { ByCode::Always } else { ByCode::Adaptive }, ..Default::default() };
    let (all, large) = (u32::MAX, usize::MAX);
    let options = [
        ("default", GroupOptions::default()),
        ("tiny tables", groups(Strategy::Adaptive, large, all)),
        ("tiny tables, never direct, always passes on, always split", GroupOptions { few_shared: 101, ..groups(Strategy::Aggregate, 1, all) }),
        ("always direct, always split", groups(Strategy::Partition, 1, all)),
        // Only 4 partitions, so they often turn out to be too large.
        ("large partitions", groups(Strategy::Partition, 1 << 17, 0xc0ff_ffff)),
        // Also at most 64 different slots in each.
        ("bad hashes", groups(Strategy::Adaptive, large, 0xc0fc_0000)),
        ("bad hashes, always direct", groups(Strategy::Partition, large, 0xc0fc_0000)),
        ("tiny tables, merges early", GroupOptions { merge_early: MergeEarly::Always, ..groups(Strategy::Adaptive, large, all) }),
        ("always direct, merges early", GroupOptions { merge_early: MergeEarly::Always, ..groups(Strategy::Partition, 1, all) }),
        // Groups that are passed on have texts of others that are merged after that.
        ("passes on some of them, merges early", GroupOptions { merge_early: MergeEarly::Always, few_shared: 80, ..groups(Strategy::Aggregate, large, all) }),
    ];
    let engine = |groups, filtering| InTime(make_engine(Options { groups, filtering, ..self::options() }));
    let filtering = [Filtering::Adaptive, Filtering::First, Filtering::Together].into_iter().cycle();
    let mut engines: Vec<_> = options.into_iter().zip(filtering).map(|((name, options), filtering)| (name, engine(options, filtering))).collect();
    engines.push(("only large decimals", with_large_decimals().into()));
    // With all groups on disk. The parts that are read again fit into the share of a thread, or are split some more, sometimes without any use because of bad hashes.
    let on_disk = [("on disk", large, all, 4 << 20), ("on disk, split again", 1, all, 2), ("bad hashes, on disk", large, 0xc0fc_0000, 2)];
    for (number, (name, merge_size, hash_mask, least)) in on_disk.into_iter().enumerate() {
        let strategy = [Strategy::Partition, Strategy::Adaptive][number % 2];
        engines.push((name, make_engine(Options { groups: groups(strategy, merge_size, hash_mask), spill: all_on_disk(least), ..self::options() }).into()));
    }
    // Groups that are passed on have texts of others that go to disk after that. That's with only 4 partitions, because a tiny table writes a tiny block of each one whenever it's full.
    let passes_on = GroupOptions { few_shared: 80, ..groups(Strategy::Aggregate, large, 0xc0ff_ffff) };
    engines.push(("passes on some of them, on disk", make_engine(Options { groups: passes_on, spill: all_on_disk(1), ..self::options() }).into()));
    engines
}

/// Everything goes to disk that can. A thread takes at least so much memory for what it reads again, in bytes. If that's tiny, blocks are also compressed as much as possible.
pub fn all_on_disk(least: usize) -> SpillOptions {
    let zstd = if least == 1 { UseZstd::Always } else { UseZstd::IfBusy };
    SpillOptions { to: Some(Arc::new(Folder(folder_in_memory()))), from: 0, least, block: 1..=1, zstd, limit: None }
}

/// With a block for each group, there are a million tiny ones. If other things keep a real disk busy, some of these really have to be written before they're read again, and then a query can take minutes.
fn folder_in_memory() -> PathBuf {
    let memory = PathBuf::from("/dev/shm");
    if memory.is_dir() { memory } else { std::env::temp_dir() }
}

/// One where all decimals with more than 18 digits have 128 bits, also if they're small.
pub fn with_large_decimals() -> Engine {
    let optimizer = OptimizerOptions { only_large_decimals: true, ..self::options().optimizer };
    make_engine(Options { optimizer, ..self::options() })
}

/// Engines that sort in different ways, so that rare cases happen all the time.
pub fn sorting_engines() -> Vec<(&'static str, InTime)> {
    let options = [
        ("default", SortOptions::default(), Filtering::Adaptive),
        ("tiny parts, filters first", SortOptions { part_size: 100, large_texts: 20, ..Default::default() }, Filtering::First),
        ("small digits, all of them", SortOptions { part_size: 1 << 12, digit_bits: 4, moves: 0, ..Default::default() }, Filtering::Together),
    ];
    let engine = |sort, filtering| InTime(make_engine(Options { sort, filtering, ..self::options() }));
    let mut engines: Vec<(&str, InTime)> = options.into_iter().map(|(name, options, filtering)| (name, engine(options, filtering))).collect();
    // With all rows on disk, and also if each range has to be split again.
    for (name, least, largest_range) in [("on disk", 4 << 20, usize::MAX), ("on disk, tiny ranges", 1, 1000)] {
        let sort = SortOptions { largest_range, ..Default::default() };
        engines.push((name, make_engine(Options { sort, spill: all_on_disk(least), ..self::options() }).into()));
    }
    random::some_of(0, engines)
}

pub struct Random(pub u64);

impl Random {
    pub fn next(&mut self) -> u64 {
        random::next(&mut self.0)
    }

    pub fn below(&mut self, n: usize) -> usize {
        (self.next() % n as u64) as usize
    }

    pub fn pick<'a, T>(&mut self, from: &'a [T]) -> &'a T {
        &from[self.below(from.len())]
    }
}

#[derive(Clone)]
pub struct TestColumn {
    pub name: String,
    pub ty: Type,
    /// The numbers that stand for them. If it's text, they are positions in `texts`, and for a decimal with more than 18 digits, see [`long`].
    pub values: Vec<Option<i64>>,
    pub texts: Vec<String>,
    /// Whether to declare it as nullable, not whether it has nulls.
    pub nullable: bool,
}

/// The value of a decimal with more than 18 digits, in the order of the numbers that stand for them. Small ones are the same, so that some columns fit in 64 bits.
pub fn long(number: i64, digits: u8) -> i128 {
    const SMALL: i128 = 1 << 40;
    let (size, more) = ((number as i128).abs(), 10i128.pow(digits as u32 - 18));
    let beyond = (size - SMALL).max(0);
    (size.min(SMALL) + beyond * more + beyond % more) * number.signum() as i128
}

/// The smallest and largest value that a column of this type can have in our tests.
pub fn limits(ty: Type) -> (i64, i64) {
    match ty.without_zone() {
        Type::Boolean => (0, 1),
        // DuckDB can't read its own output for years before 1 or after 9999.
        Type::Date => (-719_162, 2_932_896),
        Type::Timestamp => (-719_162 * DAY, 2_932_897 * DAY - 1),
        // Those around these stand for infinity.
        Type::TimestampNs => (2 - i64::MAX, i64::MAX - 1),
        Type::Time => (0, DAY),
        Type::TimeNs => (0, 1000 * DAY),
        Type::Decimal { digits, .. } => (1 - 10i64.pow(digits as u32), 10i64.pow(digits as u32) - 1),
        Type::LargeDecimal { .. } => limits(Type::Decimal { digits: 18, scale: 0 }),
        _ => (ty.stored().min(), ty.stored().max()),
    }
}

/// Columns with all combinations of type, distribution and share of nulls.
pub fn columns(rows: usize, seed: u64) -> Vec<TestColumn> {
    let mut random = Random(seed);
    let mut columns = vec![];
    let texts = texts(&mut random);
    let integers = [Type::Int32, Type::Int64].map(|ty| (ty, vec!["random", "small", "sorted", "repeated", "skewed", "extreme"], vec!["never", "none", "some", "runs", "most", "all"]));
    // Fewer combinations of these, because every column makes the tests longer.
    let others = [("random", "never"), ("repeated", "most"), ("extreme", "some")];
    let others = [Type::Float32, Type::Float64, Type::Text, Type::Boolean, Type::UInt64].into_iter().flat_map(|ty| others.map(|(kind, nulls)| (ty, vec![kind], vec![nulls])));
    for (ty, kinds, all_nulls) in integers.into_iter().chain(others) {
        let stored = ty.stored();
        for kind in kinds {
            for &nulls in &all_nulls {
                let mut previous = random.below(1000) as i64;
                let mut null = false;
                let values = (0..rows).map(|row| {
                    let other = match (ty, kind) {
                        (Type::Text, "repeated") => Some((row / 37 % 50 % texts.len()) as i64),
                        // Half of the rows have one of a few different ones.
                        (Type::Text, "extreme") => Some(if random.below(2) == 0 { random.below(5) } else { random.below(texts.len()) } as i64),
                        (Type::Text, _) => Some(random.below(texts.len()) as i64),
                        // The last one is hardly ever true.
                        (Type::Boolean, "random") => Some(random.below(2) as i64),
                        (Type::Boolean, "repeated") => Some((row / 37 % 2) as i64),
                        (Type::Boolean, _) => Some((random.below(1000) == 0) as i64),
                        _ if ty.is_float() => Some(random_float(kind, row, ty, &mut random)),
                        _ => None,
                    };
                    let value = match kind {
                        "random" => random.next() as i64 >> if stored == ColumnType::Int32 { 32 } else { 0 },
                        "small" => random.below(200) as i64 - 100,
                        "sorted" => {
                            previous += random.below(5) as i64;
                            previous
                        }
                        "repeated" => (row / 37 % 50) as i64 * 1001,
                        // Half of the rows have the same value.
                        "skewed" => (random.next() >> 32 >> random.below(33)) as i64 % 1_000_003,
                        _ => *random.pick(&[stored.min(), stored.min() + 1, -1, 0, 1, stored.max() - 1, stored.max()]),
                    };
                    null = match nulls {
                        "never" | "none" => false,
                        "some" => random.below(10) == 0,
                        "runs" => null ^ (random.below(300) == 0),
                        // About 7 values per batch. Kernels always decode 8 at once.
                        "most" => random.below(300) != 0,
                        _ => true,
                    };
                    (!null).then_some(other.unwrap_or(value))
                });
                let values = values.collect();
                let suffix = if ty.is_float() || matches!(ty, Type::Text | Type::Boolean | Type::UInt64) { format!("{ty}").to_lowercase() } else { (stored.width() * 8).to_string() };
                let texts = if ty == Type::Text { texts.clone() } else { vec![] };
                columns.push(TestColumn { name: format!("{kind}{suffix}_{nulls}"), ty, values, texts, nullable: nulls != "never" });
            }
        }
    }
    columns
}

/// Strings with all kinds of lengths. Many of them have the same start or the same length as others.
fn texts(random: &mut Random) -> Vec<String> {
    let mut texts: Vec<String> = ["", "a", "a ", "ab", "exactly 12 b", "exactly 13 by", "exactly 16 bytes", "it's, \"quoted\"", "äöü€😀", "NUL"].map(String::from).to_vec();
    for i in 0..200 {
        let most = *random.pick(&[5, 13, 30, 300]);
        let len = random.below(most);
        let start = random.pick(&texts).clone();
        let start: String = if i % 2 == 0 { start.chars().take(random.below(30)).collect() } else { String::new() };
        texts.push(start + &(0..len).map(|_| *random.pick(&['a', 'b', 'c', 'x', ' ', '%', '_', 'ß'])).collect::<String>());
    }
    texts
}

fn random_float(kind: &str, row: usize, ty: Type, random: &mut Random) -> i64 {
    let unusual = [0.0, -0.0, 1.5, -2.25, f64::INFINITY, f64::NEG_INFINITY, f64::NAN, 1e30, 1e-30];
    let float = match kind {
        // Few enough digits that both engines print the same ones.
        "random" => (random.below(2_000_001) as f64 - 1_000_000.0) / 4.0,
        "repeated" => (row / 37 % 50) as f64 / 4.0,
        _ => *random.pick(&unusual),
    };
    if ty == Type::Float32 { (float as f32).to_bits() as i32 as i64 } else { float.to_bits() as i64 }
}

/// A constant in SQL, from the number that is stored for it. Not for text.
pub fn constant(number: i64, ty: Type) -> String {
    if let Type::LargeDecimal { digits, scale } = ty {
        return Value::LargeDecimal(long(number, digits), scale).to_string();
    }
    let value = Value::new(number, ty);
    match ty {
        Type::Date => format!("DATE '{value}'"),
        Type::Timestamp => format!("TIMESTAMP '{value}'"),
        Type::TimestampNs => format!("TIMESTAMP_NS '{value}'"),
        Type::Time => format!("TIME '{value}'"),
        Type::TimeNs => format!("TIME_NS '{value}'"),
        Type::TimestampTz(_) => format!("TIMESTAMPTZ '{value}'"),
        Type::TimestampTzNs(_) => format!("TIMESTAMPTZ_NS '{value}'"),
        _ => value.to_string(),
    }
}

/// A moment as a file can have it, given how we print it in a session in UTC: with an offset, or as local time.
pub fn written_moment(text: &str, keeps_zone: bool, random: &mut Random) -> String {
    let local = text.strip_suffix("+00").expect("it's in UTC");
    local.to_string() + random.pick(if keeps_zone { &["+00", "Z"][..] } else { &["+00", "Z", "Z", "+00:00", ""] })
}

impl TestColumn {
    pub fn new(name: impl Into<String>, ty: Type, values: Vec<Option<i64>>, nullable: bool) -> Self {
        TestColumn { name: name.into(), ty, values, texts: vec![], nullable }
    }

    pub fn value(&self, row: usize) -> Option<Value<'_>> {
        self.values[row].map(|number| match self.ty {
            Type::LargeDecimal { digits, scale } => Value::LargeDecimal(long(number, digits), scale),
            ty if ty.is_text() => Value::Text(self.texts[number as usize].as_bytes()),
            ty => Value::new(number, ty),
        })
    }

    /// A constant that occurs in the column, if possible.
    fn sample(&self, random: &mut Random) -> String {
        if self.ty == Type::Text {
            return format!("'{}'", random.pick(&self.texts).replace('\'', "''"));
        }
        if self.ty.is_float() {
            return random.pick(&["0", "1.5", "-2.25", "100", "-12345.6", "0.1"]).to_string();
        }
        let number = if self.values.is_empty() { 5 } else { random.pick(&self.values).unwrap_or(1) };
        constant(number, self.ty)
    }

    /// A condition on text that the smallest and largest one of a row group can rule out, or make certain.
    fn range_of_texts(&self, random: &mut Random) -> String {
        let mut start = || {
            let len = random.below(12);
            random.pick(&self.texts).chars().take(len).collect::<String>().replace('\'', "''")
        };
        let (start, other) = (start(), start());
        let not = random.pick(&["", "NOT "]);
        if random.below(2) == 0 {
            return format!("{} {not}BETWEEN '{start}' AND '{other}'", self.name);
        }
        let start: String = start.chars().flat_map(|char| ['%', '_', '\\'].contains(&char).then_some('\\').into_iter().chain([char])).collect();
        format!("{} {not}LIKE '{start}%' ESCAPE '\\'", self.name)
    }

    /// Something to calculate with the column, and its type.
    pub fn aggregate(&self, random: &mut Random) -> (String, Type) {
        let name = &self.name;
        // DuckDB can't have more than 38 digits either.
        let is_long = matches!(self.ty, Type::LargeDecimal { digits: 34.., .. });
        let can_add = !(is_long || self.ty.is_float() && name.starts_with("extreme") || matches!(self.ty.without_zone(), Type::Text | Type::Date | Type::Timestamp | Type::TimestampNs | Type::Time | Type::TimeNs));
        match random.below(14) {
            // These aren't possible yet.
            10 | 11 if matches!(self.ty, Type::LargeDecimal { .. }) => (format!("count(DISTINCT {name})"), Type::Int64),
            10 if can_add && self.ty != Type::Boolean => (format!("avg(DISTINCT {name})"), Type::Float64),
            11 if can_add => (format!("sum(DISTINCT {name})"), self.sum_type()),
            10.. => (format!("count(DISTINCT {name})"), Type::Int64),
            0 | 1 => (format!("{}({name})", random.pick(&["min", "max"])), self.ty),
            // Sums of the others depend too much on the order.
            2..6 if self.ty.is_float() && !name.starts_with("extreme") => (format!("{}({name})", random.pick(&["sum", "avg"])), Type::Float64),
            _ if self.ty.is_float() || self.ty == Type::Text => (format!("count({name})"), Type::Int64),
            2 => (format!("count({name})"), Type::Int64),
            _ if is_long => (format!("max({name})"), self.ty),
            _ if matches!(self.ty.without_zone(), Type::Date | Type::Timestamp | Type::TimestampNs | Type::Time | Type::TimeNs) => (format!("max({name})"), self.ty),
            3 if self.ty != Type::Boolean => (format!("avg({name})"), Type::Float64),
            _ => (format!("sum({name})"), self.sum_type()),
        }
    }

    fn sum_type(&self) -> Type {
        match self.ty {
            Type::Decimal { .. } | Type::LargeDecimal { .. } => self.ty,
            Type::UInt64 => Type::Decimal { digits: 38, scale: 0 },
            Type::Float32 | Type::Float64 => Type::Float64,
            _ => Type::Int64,
        }
    }
}

/// Queries that filter on every column in several ways, and calculate something with some of the others.
pub fn queries(columns: &[TestColumn], table: &str, per_column: usize, seed: u64) -> Vec<String> {
    let mut random = Random(seed);
    let mut queries = vec![format!("SELECT count(*) FROM {table}")];
    for column in columns {
        for i in 0..per_column {
            let mut outputs = vec![column.aggregate(&mut random).0, "count(*)".into()];
            for _ in 0..random.below(4) {
                let other = random.pick(columns).aggregate(&mut random).0;
                outputs.insert(random.below(outputs.len()), other);
            }
            let op = random.pick(&["=", "<>", "<", "<=", ">", ">="]);
            let (min, max) = limits(column.ty);
            let constant = match random.below(6) {
                _ if column.ty.is_float() || column.ty == Type::Text => column.sample(&mut random),
                0 => constant(0, column.ty),
                1 if matches!(column.ty, Type::Int32 | Type::Int64) => random.pick(&[i64::MIN, i64::MAX, 1 << 32, i32::MAX as i64]).to_string(),
                1 => constant(*random.pick(&[min, max]), column.ty),
                _ => column.sample(&mut random),
            };
            let filter = match i {
                0 => String::new(),
                _ if column.ty == Type::Text && random.below(2) == 0 => format!(" WHERE {}", column.range_of_texts(&mut random)),
                _ => format!(" WHERE {} {op} {constant}", column.name),
            };
            queries.push(format!("SELECT {} FROM {table}{filter}", outputs.join(", ")));
        }
    }
    queries
}

/// Queries that look for a few values of each column, which can all be missing.
pub fn searching_queries(columns: &[TestColumn], table: &str, per_column: usize, seed: u64) -> Vec<String> {
    let mut random = Random(seed);
    let mut queries = vec![];
    for column in (0..per_column).flat_map(|_| columns).filter(|column| column.ty != Type::Boolean) {
        let mut value = || {
            let some = column.sample(&mut random);
            match random.below(3) {
                0 if column.ty == Type::Text => format!("{}~'", &some[..some.len() - 1]),
                0 if !column.ty.is_float() => {
                    let number = if column.values.is_empty() { None } else { *random.pick(&column.values) };
                    constant(number.unwrap_or(7).saturating_add(1).min(limits(column.ty).1), column.ty)
                }
                _ => some,
            }
        };
        let [a, b, c] = [value(), value(), value()];
        let name = &column.name;
        let condition = match random.below(6) {
            0 | 1 => format!("{name} = {a}"),
            2 => format!("{name} IN ({a}, {b}, {c})"),
            3 => format!("({name} = {a} OR {name} = {b})"),
            4 => format!("{name} IN ({a}, {b}, {c}) AND {name} <> {c}"),
            _ => String::new(),
        };
        let other = random.pick(columns).aggregate(&mut random).0;
        queries.push(if condition.is_empty() {
            let other = if columns[0].name == "id" { "sum(id)" } else { "count(*)" };
            format!("SELECT count(*), min({name}), {other} FROM {table} JOIN (VALUES ({a}), ({b})) AS v (searched) ON {name} = searched")
        } else {
            format!("SELECT count(*), {other}, count({name}) FROM {table} WHERE {condition}")
        });
    }
    queries
}

/// Queries for nothing but the smallest and largest values of some columns. Each column is the first one of `per_column` of them.
pub fn extreme_queries(columns: &[TestColumn], table: &str, per_column: usize, seed: u64) -> Vec<String> {
    let mut random = Random(seed);
    let mut queries = vec![];
    for column in (0..per_column).flat_map(|_| columns) {
        let others = (0..random.below(3)).map(|_| random.pick(columns)).collect::<Vec<_>>();
        let outputs: Vec<String> = [column].into_iter().chain(others).map(|column| format!("{}({})", random.pick(&["min", "max"]), column.name)).collect();
        let filtered = random.pick(columns);
        let filter = match random.below(4) {
            0 => String::new(),
            1 => format!(" WHERE {} IS NOT NULL", filtered.name),
            _ if filtered.ty == Type::Text => format!(" WHERE {}", filtered.range_of_texts(&mut random)),
            _ => format!(" WHERE {} {} {}", filtered.name, random.pick(&["=", "<>", "<", ">="]), filtered.sample(&mut random)),
        };
        queries.push(format!("SELECT {} FROM {table}{filter}", outputs.join(", ")));
    }
    queries
}

/// Queries with one to three keys, some of which only return distinct rows. Each column is the first key of `per_column` of
/// them.
pub fn grouping_queries(columns: &[TestColumn], table: &str, per_column: usize, seed: u64) -> Vec<String> {
    let mut random = Random(seed);
    let mut queries = vec![];
    for first in columns {
        for _ in 0..per_column {
            let mut keys = vec![(&first.name[..], first.ty)];
            keys.extend((0..random.below(4) / 2).map(|_| random.pick(columns)).map(|column| (&column.name[..], column.ty)));
            // `HAVING` hides groups, but they still fail if their sum doesn't fit. That has its own test.
            let having = random.below(3) == 0;
            let is_small = |c: &TestColumn| c.values.iter().flatten().all(|value| value.unsigned_abs() < 1 << 32);
            let fits = |c: &&TestColumn| !having || c.ty.is_float() || is_small(c);
            let values: Vec<&TestColumn> = columns.iter().filter(fits).collect();
            let mut aggregates = vec![];
            for _ in 0..if values.is_empty() { 0 } else { random.below(4) } {
                aggregates.push(random.pick(&values).aggregate(&mut random));
            }
            if random.below(3) > 0 {
                aggregates.push(("count(*)".into(), Type::Int64));
            }
            let mut outputs: Vec<&str> = keys.iter().map(|k| k.0).filter(|_| random.below(5) > 0).collect();
            outputs.extend(aggregates.iter().map(|a| &a.0[..]));
            if outputs.is_empty() {
                outputs.push(keys[0].0);
            }
            // Averages can have other last digits, and are different from each other then.
            let distinct = if random.below(5) == 0 && outputs.iter().all(|output| !output.starts_with("avg(")) { "DISTINCT " } else { "" };
            let mut sql = format!("SELECT {distinct}{} FROM {table}", outputs.join(", "));
            if random.below(2) == 0 {
                let column = random.pick(columns);
                let op = random.pick(&["<>", "<", ">="]);
                sql += &format!(" WHERE {} {op} {}", column.name, column.sample(&mut random));
            }
            if random.below(8) == 0 {
                // The same groups as for these keys.
                let keys: Vec<&str> = keys.iter().map(|key| key.0).collect();
                queries.push(sql.replacen(&format!("SELECT {distinct}{}", outputs.join(", ")), &format!("SELECT DISTINCT {}", keys.join(", ")), 1));
                continue;
            }
            sql += &format!(" GROUP BY {}", keys.iter().map(|k| k.0).collect::<Vec<_>>().join(", "));
            if having {
                let (what, ty) = if aggregates.is_empty() { keys[0] } else {
                    let (what, ty) = random.pick(&aggregates);
                    (&what[..], *ty)
                };
                let small = random.below(20) as i64;
                let op = random.pick(&["=", "<>", "<", "<=", ">", ">="]);
                let texts: Vec<&TestColumn> = columns.iter().filter(|column| column.ty == Type::Text).collect();
                sql += &match random.below(3) {
                    _ if ty.is_float() => format!(" HAVING {what} {op} {small}"),
                    _ if ty != Type::Text => format!(" HAVING {what} {op} {}", constant(small, ty)),
                    0 => format!(" HAVING length({what}) {op} {small}"),
                    1 => format!(" HAVING {what} LIKE '%{}%'", random.pick(&["a", "b", "x", "ab", "ß"])),
                    _ => format!(" HAVING {what} {op} {}", random.pick(&texts).sample(&mut random)),
                };
            }
            queries.push(sql);
        }
    }
    queries
}

/// A query whose rows are sorted, or where only some of them are in the result.
#[derive(Clone)]
pub struct RowQuery {
    pub sql: String,
    /// DuckDB's query for all rows that the result could have, in order. After the columns of the result, a row says
    /// whether one of them can't be calculated, and then come the keys to sort by.
    pub all: String,
    pub outputs: usize,
    pub sorts: bool,
    /// Whether the rows are about groups, or distinct.
    pub grouped: bool,
    pub offset: usize,
    pub limit: Option<usize>,
}

impl RowQuery {
    /// Makes both kinds of zero the same in the keys of the rows, as well as both kinds of NaN. DuckDB prints
    /// the difference, but doesn't look at it when sorting.
    fn same_floats(&self, all: &mut [Row]) {
        for cell in all.iter_mut().flat_map(|row| &mut row[self.outputs + 1..]).flatten() {
            if let Cell::Text(text) = cell
                && (text == "-0.0" || text == "-nan")
            {
                text.remove(0);
            }
        }
    }
}

/// Queries that sort rows or groups by up to four keys, and often limit them. All columns are the first key of
/// some of them if there are enough queries.
pub fn row_queries(columns: &[TestColumn], table: &str, count: usize, seed: u64) -> Vec<RowQuery> {
    let mut random = Random(seed);
    let all: Vec<&TestColumn> = columns.iter().collect();
    let can_group: Vec<&TestColumn> = columns.iter().filter(|c| !c.ty.is_float()).collect();
    let mut query = |i: usize| {
        let sorts = random.below(5) > 0;
        let columns = if random.below(2) == 0 || can_group.is_empty() { &all } else { &can_group };
        row_query(columns, &columns[i % columns.len()].name, table, sorts, &mut random)
    };
    (0..count).map(&mut query).collect()
}

fn row_query(columns: &[&TestColumn], first: &str, table: &str, sorts: bool, random: &mut Random) -> RowQuery {
    let rows = columns[0].values.len();
    // What there is after grouping, or else the columns of the table.
    let mut available: Vec<String> = columns.iter().map(|c| c.name.clone()).collect();
    let mut rest = String::new();
    let is_integer = |c: &&TestColumn| matches!(c.ty, Type::Int32 | Type::Int64);
    let integers: Vec<&TestColumn> = columns.iter().copied().filter(is_integer).collect();
    if random.below(3) == 0 && !integers.is_empty() {
        let column = random.pick(&integers);
        let constant = if column.values.is_empty() { 5 } else { random.pick(&column.values).unwrap_or(1) };
        rest += &format!(" WHERE {} {} {constant}", column.name, random.pick(&["<>", "<", ">="]));
    }
    // DuckDB keeps the sign of zero, so rows with floats can't be compared as text.
    let can_group = columns.iter().all(|c| !c.ty.is_float());
    let grouped = random.below(3) == 0 && can_group;
    let distinct = random.below(4) == 0 && can_group;
    if grouped {
        // Sums of these always fit.
        let small: Vec<&TestColumn> = columns.iter().copied().filter(|c| c.ty == Type::Int32).collect();
        let keys: Vec<String> = (0..1 + random.below(2)).map(|i| if i == 0 { first.into() } else { random.pick(columns).name.clone() }).collect();
        rest += &format!(" GROUP BY {}", keys.join(", "));
        let sum = if small.is_empty() { "count(*)".into() } else { format!("sum({})", random.pick(&small).name) };
        available = [keys, vec!["count(*)".into(), sum]].concat();
        if random.below(4) == 0 {
            available.push(format!("count(DISTINCT {})", random.pick(columns).name));
        }
        let texts: Vec<&TestColumn> = columns.iter().copied().filter(|c| c.ty == Type::Text).collect();
        if random.below(3) == 0 && !texts.is_empty() {
            available.push(format!("{}({})", random.pick(&["min", "max"]), random.pick(&texts).name));
        }
        if random.below(3) == 0 {
            rest += &format!(" HAVING count(*) {} {}", random.pick(&["<", ">"]), random.below(5));
        }
    }

    let outputs: Vec<String> = (0..1 + random.below(5)).map(|_| random.pick(&available).clone()).collect();
    if distinct {
        // Nothing else can be used for sorting then.
        available = outputs.clone();
    }
    let is_number = |name: &&String| name.starts_with("count(") || name.starts_with("sum(") || integers.iter().any(|c| c.name == **name);
    let numbers: Vec<&String> = available.iter().filter(is_number).collect();
    let (mut keys, mut texts) = (vec![], vec![]);
    for i in 0..if sorts { 1 + random.below(4) } else { 0 } {
        let output = random.below(outputs.len());
        // The key itself, and how the query writes it.
        let (key, text) = match random.below(6) {
            0 => (outputs[output].clone(), format!("{}", output + 1)),
            1 => (outputs[output].clone(), format!("x{output}")),
            2 if !numbers.is_empty() => {
                let compared = format!("({} {} {})", random.pick(&numbers), random.pick(&["<", ">=", "="]), random.below(100));
                (compared.clone(), compared)
            }
            _ => {
                let first = available.iter().find(|a| *a == first).filter(|_| i == 0);
                let key = first.unwrap_or_else(|| random.pick(&available));
                (key.clone(), key.clone())
            }
        };
        let options = format!("{}{}", random.pick(&["", " ASC", " DESC"]), random.pick(&["", "", " NULLS FIRST", " NULLS LAST"]));
        texts.push(format!("{text}{options}"));
        keys.push((key, options));
    }

    let sizes = [0, 1, 2, 10, 100, 2048, 2049, rows / 2, rows.saturating_sub(1), rows, rows + 5];
    let limit = if random.below(3) > 0 { Some(*random.pick(&sizes)) } else { None };
    let offset = if random.below(3) == 0 { Some(*random.pick(&sizes)) } else { None };
    let named: Vec<String> = outputs.iter().enumerate().map(|(i, output)| format!("{output} AS x{i}")).collect();
    let list = |items: Vec<String>| items.join(", ");
    let select = if distinct { "SELECT DISTINCT" } else { "SELECT" };
    let mut sql = format!("{select} {} FROM {table}{rest}", list(named.clone()));
    let with_keys = [named, vec!["false".into()], keys.iter().map(|(key, _)| key.clone()).collect()].concat();
    let mut all = format!("{select} {} FROM {table}{rest}", list(with_keys));
    if sorts {
        sql += &format!(" ORDER BY {}", list(texts));
        all += &format!(" ORDER BY {}", list(keys.iter().map(|(key, options)| format!("{key}{options}")).collect()));
    }
    sql += &limit.map_or(String::new(), |limit| format!(" LIMIT {limit}"));
    sql += &offset.map_or(String::new(), |offset| format!(" OFFSET {offset}"));
    RowQuery { sql, all, outputs: outputs.len(), sorts, grouped: grouped || distinct, offset: offset.unwrap_or(0), limit }
}

/// Queries for a few of the first rows of a large table. They sort by all columns of the result, so there's only
/// one right answer, and finding it out doesn't take all rows.
pub fn first_rows(columns: &[TestColumn], table: &str, count: usize, seed: u64) -> Vec<RowQuery> {
    let mut random = Random(seed);
    let mut query = || {
        let outputs: Vec<&str> = (0..1 + random.below(4)).map(|_| &random.pick(columns).name[..]).collect();
        let keys: Vec<String> = outputs.iter().map(|key| format!("{key}{}", random.pick(&["", " DESC", " NULLS FIRST"]))).collect();
        let (limit, offset) = (random.below(1000), *random.pick(&[0, 1, 3000]));
        let (list, from) = (outputs.join(", "), format!("FROM {table} ORDER BY {}", keys.join(", ")));
        let all = format!("SELECT {list}, false, {list} {from} LIMIT {}", offset + limit);
        let sql = format!("SELECT {list} {from} LIMIT {limit} OFFSET {offset}");
        RowQuery { sql, all, outputs: outputs.len(), sorts: true, grouped: false, offset, limit: Some(limit) }
    };
    (0..count).map(|_| query()).collect()
}

/// All rows that could be in each result, in order.
pub fn expected_in_order(setup: &str, queries: &[RowQuery]) -> Vec<Result<Vec<Row>, String>> {
    let mut all = results(setup, &queries.iter().map(|query| query.all.clone()).collect::<Vec<_>>());
    queries.iter().zip(&mut all).for_each(|(query, rows)| if let Ok(rows) = rows { query.same_floats(rows) });
    all
}

/// Checks that the rows have the right keys, and that each of them exists, or whether it's right that the query fails.
/// Rows with the same keys can come in any order, and with a limit, any of them can be left out. Rows of a table that aren't
/// sorted have to come in its order.
pub fn check_rows(name: &str, query: &RowQuery, ours: runtime::Result<runtime::QueryResult>, all: &Result<Vec<Row>, String>) {
    let context = || format!("{}\n-- in DuckDB: {}\n-- {name}", query.sql, query.all);
    let takes_any = !query.sorts && query.limit.is_some();
    let mut are_floats = vec![];
    let ours = match ours {
        Ok(result) => {
            are_floats = floats(&result);
            Some(cells(&result).iter().map(|row| printed_again(row, &are_floats)).collect::<Vec<_>>())
        }
        // The last one is for a cast of a decimal with 128 bits.
        Err(runtime::Error::Compiler(compiler::Error::OutOfRange | compiler::Error::SumOverflow | compiler::Error::DivisionByZero | compiler::Error::NoResult(_))) => None,
        Err(error) => panic!("{}: {error}", context()),
    };
    let (rows, ours) = match (all, ours) {
        // Nothing has to be calculated.
        (_, Some(ours)) if query.limit == Some(0) => return assert!(ours.is_empty(), "{}", context()),
        // The filter, a sum or a key fails. That always counts, unless other groups are just as good, or there are enough rows
        // before that one.
        (Err(_), None) => return,
        // And a sum only counts if its group is needed, because the rows of others can be skipped.
        (Err(error), Some(ours)) => {
            let is_possible = takes_any || query.grouped && error.contains("more than 64 bits");
            return assert!(is_possible && query.limit == Some(ours.len()), "{}: {error}", context());
        }
        (Ok(rows), ours) => (rows.iter().map(|row| printed_again(row, &are_floats)).collect::<Vec<_>>(), ours),
    };
    let fails = |row: &&Row| row[query.outputs] == Some(Cell::Text("true".into()));
    let range = query.offset.min(rows.len())..query.limit.map_or(rows.len(), |limit| (query.offset + limit).min(rows.len()));
    if !query.sorts && !query.grouped {
        // Those that `OFFSET` skips can count as well, but don't have to.
        let (must_fail, can_fail) = (rows[range.clone()].iter().any(|row| fails(&row)), rows[..range.end].iter().any(|row| fails(&row)));
        assert!(if ours.is_some() { !must_fail } else { can_fail }, "{}: whether it fails", context());
        let expected: Vec<_> = rows[range].iter().map(|row| &row[..query.outputs]).collect();
        let Some(ours) = &ours else { return };
        let differs = ours.iter().zip(&expected).position(|(ours, theirs)| ours != theirs);
        assert!(ours.len() == expected.len() && differs.is_none(), "{}: {} rows instead of {}, and the first other one is {differs:?}", context(), ours.len(), expected.len());
        return;
    }
    // Then it's up to chance which rows are skipped, so all of them can count.
    let skips_any = rows.windows(2).all(|pair| pair[0][query.outputs + 1..] == pair[1][query.outputs + 1..]);
    let (mut start, mut must_fail, mut can_fail) = (0, false, false);
    for same in rows.chunk_by(|a, b| a[query.outputs + 1..] == b[query.outputs + 1..]) {
        let part = start.clamp(range.start, range.end)..(start + same.len()).clamp(range.start, range.end);
        start += same.len();
        // Without an order, there have to be enough rows, including those that `OFFSET` skips.
        let needed = if query.sorts { part.len() } else { range.end };
        must_fail |= same.iter().filter(|row| !fails(row)).count() < needed;
        can_fail |= (skips_any || !part.is_empty()) && same.iter().any(|row| fails(&row));
        let Some(ours) = &ours else { continue };
        assert_eq!(ours.len(), range.len(), "{}: the number of rows", context());
        let mut found = ours[part.start - range.start..part.end - range.start].to_vec();
        let mut possible: Vec<&[Option<Cell>]> = same.iter().filter(|row| !fails(row)).map(|row| &row[..query.outputs]).collect();
        found.sort();
        possible.sort();
        let mut possible = possible.into_iter();
        for row in found {
            assert!(possible.any(|p| p == row), "{}: there are too many of {row:?} at {part:?}, where these are possible: {:?}", context(), same.iter().take(5).collect::<Vec<_>>());
        }
    }
    // Whether a batch of the table fails is only known for all of its rows together. And without an order, the groups with the smallest keys are picked, before anybody knows
    // whether something fails for one of them, although others would be just as good.
    let is_right = if ours.is_some() { !must_fail } else { must_fail || can_fail };
    assert!(is_right, "{}: whether it fails. It {}, and that's {}", context(), if ours.is_some() { "doesn't" } else { "does" }, if must_fail { "certain" } else if can_fail { "possible" } else { "wrong" });
}

/// A value made from two others of the same type by something that treats null in its own way. So if a table has no match in an outer join, it isn't always null.
pub fn of_nullable(a: &str, b: &str, is_text: bool, random: &mut Random) -> String {
    // Some of these need their values several times, or have to make something. With large ones within others, planning a query could take forever.
    let kinds = match (a.len() > 40, is_text) {
        (false, true) => 8,
        (false, false) => 6,
        (true, true) => 2,
        (true, false) => 4,
    };
    match random.below(kinds) {
        0 => format!("coalesce({a}, {b})"),
        1 => format!("nullif({b}, {a})"),
        2 => format!("greatest({a}, {b})"),
        3 => format!("least({a}, {b})"),
        4 => format!("CASE WHEN {a} IS NULL THEN {b} ELSE {a} END"),
        5 => format!("(ARRAY[{a}, {b}])[{}]", 1 + random.below(2)),
        6 => format!("concat({a}, {b})"),
        _ => format!("concat_ws('/', {a}, {b})"),
    }
}

/// The same for conditions.
pub fn is_nullable(a: &str, b: &str, random: &mut Random) -> String {
    match random.below(if a.len() > 40 { 2 } else { 8 }) {
        0 => format!("{a} IS NULL"),
        1 => format!("({a} IS NULL) = ({b} IS NULL)"),
        2 => format!("coalesce({a} = {b}, {a} IS NULL AND {b} IS NULL)"),
        3 => format!("{a} = ANY(ARRAY[{b}, {a}])"),
        4 => format!("({a} = ANY(ARRAY[{b}])) IS NOT TRUE"),
        5 => format!("ARRAY[{a}] {} ARRAY[{b}]", random.pick(&["=", "<>", "<", ">="])),
        6 => format!("len(ARRAY[{a}, {b}]) = 2"),
        _ => format!("{} IS NOT NULL", of_nullable(a, b, false, random)),
    }
}

/// Runs statements in DuckDB, one per line, and returns what they print.
pub fn duckdb(script: &str) -> String {
    let (output, errors) = duckdb_with_errors(script);
    assert!(errors.is_empty(), "{errors}");
    output
}

/// How many seconds DuckDB may take for a query. Most take a few milliseconds, but a random one can have billions of pairs.
const MOST_SECONDS: usize = 30;

/// Whether it has given up because of that, or because its files for what doesn't fit in memory got too large.
pub fn is_too_slow(rows: &Result<Vec<Row>, String>) -> bool {
    rows.as_ref().is_err_and(|error| ["Query exceeded maximum execution time", "Out of Memory Error"].iter().any(|reason| error.contains(reason)))
}

/// The queries that DuckDB can run, with their rows. The ones that are too slow or stop it are left out, but there may only be a few of them. All others have to work.
pub fn that_duckdb_can_run<T>(queries: Vec<T>, results: Vec<Result<Vec<Row>, String>>, sql: impl Fn(&T) -> &str) -> (Vec<T>, Vec<Vec<Row>>) {
    let count = queries.len();
    let left = queries.into_iter().zip(results).filter(|(_, rows)| !is_too_slow(rows) && !rows.as_ref().is_err_and(|error| error.starts_with(STOPPED)));
    let (queries, rows): (Vec<T>, Vec<Vec<Row>>) = left.map(|(query, rows)| {
        let rows = rows.unwrap_or_else(|error| panic!("{}: {error}", sql(&query)));
        (query, rows)
    }).unzip();
    let left_out = count - queries.len();
    if left_out > 0 {
        println!("{left_out} of {count} queries are left out, because they take DuckDB more than {MOST_SECONDS} seconds or stop it");
    }
    assert!(left_out <= 1 + count / 20, "{left_out} of {count} queries take DuckDB too long or stop it");
    (queries, rows)
}

/// Returns the errors as well, and goes on after them.
fn duckdb_with_errors(script: &str) -> (String, String) {
    let mut child = Command::new("duckdb")
        .args(["-no-agent", "-batch", "-csv", "-noheader", "-nullvalue", "NULL"])
        .stdin(Stdio::piped())
        .stdout(Stdio::piped())
        .stderr(Stdio::piped())
        .spawn()
        .unwrap();
    let mut input = child.stdin.take().unwrap();
    // Several tests run at the same time, and each of them can start this. A random query can also be so large that it would fill the disk.
    let script = &format!("SET TimeZone = 'UTC';\nSET threads = 1;\nSET memory_limit = '2GB';\nSET max_temp_directory_size = '1GB';\nSET max_execution_time = {MOST_SECONDS}000;\n{script}");
    // Both sides would wait for each other if nobody reads the output meanwhile.
    let output = std::thread::scope(|scope| {
        scope.spawn(move || input.write_all(script.as_bytes()).unwrap());
        child.wait_with_output().unwrap()
    });
    (String::from_utf8(output.stdout).unwrap(), String::from_utf8(output.stderr).unwrap())
}

pub fn sql_type(ty: Type) -> String {
    match ty {
        Type::Boolean => "BOOLEAN".into(),
        Type::Int32 => "INTEGER".into(),
        Type::Int64 => "BIGINT".into(),
        Type::UInt64 => "UBIGINT".into(),
        Type::Date => "DATE".into(),
        Type::Timestamp => "TIMESTAMP".into(),
        Type::TimestampNs => "TIMESTAMP_NS".into(),
        Type::TimestampTz(_) => "TIMESTAMPTZ".into(),
        Type::TimestampTzNs(_) => "TIMESTAMPTZ_NS".into(),
        Type::Interval(_) => "INTERVAL".into(),
        Type::Time => "TIME".into(),
        Type::TimeNs => "TIME_NS".into(),
        Type::Decimal { digits, scale } | Type::LargeDecimal { digits, scale } => format!("DECIMAL({digits}, {scale})"),
        Type::Float32 => "FLOAT".into(),
        Type::Float64 => "DOUBLE".into(),
        Type::Text => "VARCHAR".into(),
        Type::Blob => "BLOB".into(),
        Type::Uuid => "UUID".into(),
        Type::Json => "JSON".into(),
        Type::List(of) => format!("{}[]", sql_type(*of)),
        Type::Struct(_) | Type::Map(_) | Type::Small(_) | Type::Array(_) => ty.name(),
    }
}

/// A statement that creates the table `t` in DuckDB, via a CSV file.
pub fn create_table(columns: &[TestColumn], directory: &Path) -> String {
    create_named_table("t", columns, directory)
}

pub fn create_named_table(name: &str, columns: &[TestColumn], directory: &Path) -> String {
    let path = directory.join(format!("{name}.data.csv"));
    let mut csv = std::io::BufWriter::new(std::fs::File::create(&path).unwrap());
    for row in 0..columns[0].values.len() {
        for (i, column) in columns.iter().enumerate() {
            let comma = if i == 0 { "" } else { "," };
            match column.value(row) {
                Some(value @ Value::Text(_)) => write!(csv, "{comma}\"{}\"", value.to_string().replace('"', "\"\"")).unwrap(),
                Some(value) => write!(csv, "{comma}{value}").unwrap(),
                None => write!(csv, "{comma}N").unwrap(),
            }
        }
        writeln!(csv).unwrap();
    }
    csv.flush().unwrap();
    let not_null = |c: &TestColumn| if c.nullable { "" } else { " NOT NULL" };
    let declared: Vec<String> = columns.iter().map(|c| format!("{} {}{}", c.name, sql_type(c.ty), not_null(c))).collect();
    let types: Vec<String> = columns.iter().map(|c| format!("'{}': '{}'", c.name, sql_type(c.ty))).collect();
    // Otherwise, a text that's just an N would be null as well, although it's in quotes.
    let options = format!("auto_detect = false, delim = ',', header = false, nullstr = 'N', allow_quoted_nulls = false, columns = {{{}}}", types.join(", "));
    format!("CREATE TABLE {name} ({});\nINSERT INTO {name} SELECT * FROM read_csv('{}', {options});\n", declared.join(", "), path.display())
}

/// A value of a result, from either engine. `None` in its place is null.
#[derive(Clone, Debug, PartialEq, Eq, PartialOrd, Ord)]
pub enum Cell {
    Number(i128),
    /// Everything that isn't an integer, as we print it.
    Text(String),
}

impl Cell {
    pub fn new(value: Value) -> Cell {
        if let Value::Integer(value) = value { Cell::Number(value as i128) } else { Cell::parse(&value.to_string()) }
    }

    fn parse(text: &str) -> Cell {
        // All of them are equal, whatever their sign is.
        let text = if text == "-nan" { "nan" } else { text };
        // DuckDB leaves out the 0 before the point if a decimal only has digits after it.
        let with_zero = || if text.starts_with('.') { format!("0{text}") } else { text.replace("-.", "-0.") };
        text.parse().map_or_else(|_| Cell::Text(with_zero()), Cell::Number)
    }

    pub fn number(&self) -> i64 {
        let Cell::Number(number) = self else { panic!("{self:?} is not a number") };
        (*number).try_into().unwrap()
    }

    /// Whether it's not a number with more than 64 bits, which can only be a sum.
    pub fn fits(&self) -> bool {
        match self {
            Cell::Number(number) => i64::try_from(*number).is_ok(),
            Cell::Text(text) => text.replace('.', "").parse::<i128>().map_or(true, |number| i64::try_from(number).is_ok()),
        }
    }
}

pub type Row = Vec<Option<Cell>>;

/// The columns with floats, and whether they only have 32 bits.
fn floats(result: &runtime::QueryResult) -> Vec<Option<bool>> {
    let is_small = |value: Option<Value>| match value {
        Some(Value::Float32(_)) => Some(true),
        Some(Value::Float64(_)) => Some(false),
        _ => None,
    };
    let rows = result.rows.iter().map(|row| row.map(is_small).collect::<Vec<_>>());
    let either = |a: Vec<Option<bool>>, b: Vec<Option<bool>>| a.into_iter().zip(b).map(|(a, b)| a.or(b)).collect();
    rows.reduce(either).unwrap_or(vec![None; result.names.len()])
}

/// Prints these again, because DuckDB sometimes prints other digits for the same float, and more of them if it only has
/// 32 bits.
fn printed_again(row: &[Option<Cell>], floats: &[Option<bool>]) -> Row {
    let bits = |text: &str, small: bool| if small { (text.parse::<f32>().unwrap().to_bits() as i64, Type::Float32) } else { (text.parse::<f64>().unwrap().to_bits() as i64, Type::Float64) };
    let print = |text: &str, small: bool| {
        let (bits, ty) = bits(text, small);
        compiler::printed(bits, ty)
    };
    let cell = |(cell, small): (&Option<Cell>, &Option<bool>)| match (cell, small) {
        (Some(Cell::Text(text)), Some(small)) => Some(Cell::Text(print(text, *small))),
        (cell, _) => cell.clone(),
    };
    let rest = &row[floats.len().min(row.len())..];
    row.iter().zip(floats).map(cell).chain(rest.iter().cloned()).collect()
}

/// Our rows, in the order that they came.
pub fn cells(result: &runtime::QueryResult) -> Vec<Row> {
    result.rows.iter().map(|row| row.map(|value| value.map(Cell::new)).collect()).collect()
}

/// Runs queries, and returns the sorted rows of each.
pub fn expected(setup: &str, queries: &[String]) -> Vec<Vec<Row>> {
    let results = results(setup, queries).into_iter().zip(queries);
    let sorted = |(result, query): (Result<Vec<Row>, String>, &String)| {
        let mut rows = result.unwrap_or_else(|error| panic!("{query}: {error}"));
        rows.sort();
        rows
    };
    results.map(sorted).collect()
}

/// Runs queries, which may fail, and returns the rows of each.
pub fn results(setup: &str, queries: &[String]) -> Vec<Result<Vec<Row>, String>> {
    outputs(setup, queries).into_iter().map(|output| output.map(|output| rows_of(&output))).collect()
}

/// The rows that DuckDB has printed.
pub fn rows_of(output: &str) -> Vec<Row> {
    let cell = |cell: &str| (cell != "NULL").then(|| Cell::parse(cell));
    records(output).into_iter().map(|record| record.iter().map(|text| cell(text)).collect()).collect()
}

/// How the error of a query starts after which DuckDB can't go on.
const STOPPED: &str = "DuckDB has stopped: ";

/// What DuckDB prints for each query, or its error.
pub fn outputs(setup: &str, queries: &[String]) -> Vec<Result<String, String>> {
    let mut results = vec![];
    while results.len() < queries.len() {
        results.extend(outputs_until_stopped(setup, &queries[results.len()..]));
    }
    results
}

/// The same, but a query that stops it is the last one: after some of its internal errors, a database can't be used anymore.
fn outputs_until_stopped(setup: &str, queries: &[String]) -> Vec<Result<String, String>> {
    const END: &str = "end of a query";
    // Marks the end of each query in the results as well as in the errors.
    let script: String = queries.iter().map(|q| format!("{q};\nSELECT '{END}';\nSELECT error('{END}');\n")).collect();
    let (output, errors) = duckdb_with_errors(&format!("{setup}{script}"));
    let (output_end, error_end) = (format!("{END}\n"), format!("Invalid Input Error: {END}\n"));
    let last = errors.lines().last().unwrap_or_default().to_string();
    let is_unusable = errors.contains("database has been invalidated");
    let complete = output.matches(&output_end).count().min(errors.matches(&error_end).count());
    let (outputs, errors) = (output.split_terminator(&output_end), errors.split_terminator(&error_end));
    let mut results: Vec<_> = outputs
        .zip(errors)
        .take(complete)
        .map(|(output, error)| if error.trim().is_empty() { Ok(output.to_string()) } else { Err(error.trim().to_string()) })
        .collect();
    if complete < queries.len() {
        assert!(is_unusable, "{STOPPED}{last}");
        results.push(Err(format!("{STOPPED}{last}")));
    }
    results
}

/// The fields of each row of a CSV file.
fn records(csv: &str) -> Vec<Vec<String>> {
    let (mut records, mut record, mut field, mut quoted) = (vec![], vec![], String::new(), false);
    for char in csv.chars() {
        match char {
            // Two of them in a row are one in the text.
            '"' => {
                if !quoted && field.ends_with('\u{1}') {
                    field.pop();
                    field.push('"');
                }
                if quoted {
                    field.push('\u{1}');
                }
                quoted = !quoted;
            }
            ',' | '\n' if !quoted => {
                record.push(std::mem::take(&mut field).trim_end_matches('\u{1}').to_string());
                if char == '\n' {
                    records.push(std::mem::take(&mut record));
                }
            }
            char => field.push(char),
        }
    }
    records
}

/// Our rows, sorted, if they only have integers.
pub fn rows(result: &runtime::QueryResult) -> Vec<Vec<Option<i128>>> {
    let integer = |value| if let Value::Integer(value) = value { value as i128 } else { panic!("{value} is not an integer") };
    let mut rows: Vec<_> = result.rows.iter().map(|row| row.map(|value| value.map(integer)).collect()).collect();
    rows.sort();
    rows
}

/// Compares our result with DuckDB's, whose sums have 128 bits.
pub fn check(query: &str, ours: runtime::Result<runtime::QueryResult>, expected: &[Row]) {
    match ours {
        Ok(result) => check_any_order(query, &result, expected),
        Err(runtime::Error::Compiler(compiler::Error::SumOverflow)) => {
            assert!(!expected.iter().flatten().flatten().all(Cell::fits), "{query}: overflowed, but all results fit")
        }
        Err(error) => panic!("{query}: {error}"),
    }
}

/// The cells of a row that have to be the same, and its floats, which only have to be close. NaN comes last, as in SQL.
type SplitRow = (Row, Vec<Float>);
type Float = Option<(bool, f64)>;

/// How the query ran, if the engine has recorded that.
pub fn record_of(result: &QueryResult) -> String {
    lines_of_record(&result.record, 200).into_iter().map(|line| format!("\n{}", line.text)).collect()
}

/// Everything that was said about its steps.
pub fn details(result: &QueryResult) -> impl Iterator<Item = &Detail> {
    result.record.iter().flat_map(|entry| &entry.details)
}

/// What each of its parts does, in one line.
pub fn plans(result: &QueryResult) -> Vec<&str> {
    result.record.iter().filter_map(|entry| if let EntryKind::Part { plan, .. } = &entry.kind { Some(&plan[..]) } else { None }).collect()
}

/// Whether a rule has changed any part of it.
pub fn is_changed_by(result: &QueryResult, name: impl ToString) -> bool {
    let name = name.to_string();
    details(result).any(|detail| matches!(detail, Detail::Planner(Decision::Changed { rule, .. }) if *rule == name))
}

/// Whether any part was in vain for such a reason.
pub fn has_given_up(result: &QueryResult, is_it: fn(&GaveUp) -> bool) -> bool {
    details(result).any(|detail| matches!(detail, Detail::Planner(Decision::GaveUp { why, .. }) if is_it(why)))
}

/// Whether some decimals, or sums of whole numbers, had 128 bits.
pub fn has_large_decimals(result: &QueryResult) -> bool {
    is_changed_by(result, "128-bit decimals") || details(result).any(|detail| matches!(detail, Detail::LargeDecimals { .. }))
}

/// What was left out of its files: how much, out of how much, and by what.
pub fn skipped(result: &QueryResult) -> Vec<(usize, usize, &'static str)> {
    let skipped = details(result).filter_map(|detail| if let Detail::Scan(extension::Detail::Skipped(skipped)) = detail { Some(skipped) } else { None });
    skipped.flatten().map(|skipped| (skipped.share.count, skipped.share.of, skipped.by)).collect()
}

/// What went to disk, such as `partitions`.
pub fn spilled(result: &QueryResult) -> Vec<&'static str> {
    details(result).filter_map(|detail| if let Detail::Spilled { what, .. } = detail { Some(*what) } else { None }).collect()
}

/// Which tables were loaded from the disk for rows that have waited for them, and in how many parts. Once for each time that this has happened.
pub fn waited_for(result: &QueryResult) -> Vec<&Vec<(String, usize)>> {
    details(result).filter_map(|detail| if let Detail::Waiting { tables, .. } = detail { Some(tables) } else { None }).collect()
}

/// Compares rows in any order. Floats in columns that are called `about...` are differences of larger numbers, and only have to be [about](about) the same. Rounding them wouldn't help, because what's left
/// of the difference can be right where it goes up or down.
pub fn check_any_order(query: &str, ours: &runtime::QueryResult, expected: &[Row]) {
    let result = ours;
    let rows: Vec<Vec<Option<Value>>> = ours.rows.iter().map(|row| row.collect()).collect();
    let floats = floats(ours);
    let cell = |value: &Option<Value>| match value {
        Some(Value::Integer(value)) => Some(Cell::Number(*value as i128)),
        other => other.as_ref().map(|value| Cell::parse(&value.to_string())),
    };
    let rows = rows.iter().map(|row| split(row.iter().map(cell).collect(), &floats));
    let expected = expected.iter().map(|row| split(printed_again(row, &floats), &floats));
    let [rows, expected] = [rows.collect(), expected.collect()].map(|mut rows: Vec<SplitRow>| {
        rows.sort_by(|a, b| a.partial_cmp(b).unwrap());
        rows
    });
    let comparing = |(name, _): (&String, _)| -> fn((&Float, &Float)) -> bool { if name.starts_with("about") { about } else { close } };
    let comparing: Vec<_> = ours.names.iter().zip(&floats).filter(|(_, float)| float.is_some()).map(comparing).collect();
    let same = |(a, b): &(&SplitRow, &SplitRow)| a.0 == b.0 && a.1.iter().zip(&b.1).zip(&comparing).all(|(pair, are_close)| are_close(pair));
    let differs = rows.iter().zip(&expected).position(|pair| !same(&pair));
    if let Some(differs) = differs.or((rows.len() != expected.len()).then_some(rows.len().min(expected.len()))) {
        let (ours, theirs) = (rows.get(differs), expected.get(differs));
        let notes = record_of(result);
        panic!("{query}: {} rows instead of {}, and row {differs} is {ours:?} instead of {theirs:?}{notes}", rows.len(), expected.len());
    }
}

fn split(row: Row, floats: &[Option<bool>]) -> SplitRow {
    let float = |cell: &Option<Cell>| cell.as_ref().map(|cell| {
        let float: f64 = if let Cell::Text(text) = cell { text.parse().unwrap() } else { cell.number() as f64 };
        if float.is_nan() { (true, 0.0) } else { (false, float) }
    });
    let (cells, floats): (Vec<_>, Vec<_>) = row.into_iter().zip(floats).partition(|(_, float)| float.is_none());
    (cells.into_iter().map(|(cell, _)| cell).collect(), floats.iter().map(|(cell, _)| float(cell)).collect())
}

/// Floats may be rounded differently, and even more so if many of them are added up in another order.
fn close(pair: (&Float, &Float)) -> bool {
    differ_by(pair, |largest| 1e-12 * largest)
}

/// See [`check_any_order`].
fn about(pair: (&Float, &Float)) -> bool {
    differ_by(pair, |largest| 1e-6 * largest.max(1.0))
}

/// Whether the difference isn't larger than what's allowed for numbers like these.
fn differ_by((a, b): (&Float, &Float), most: impl Fn(f64) -> f64) -> bool {
    match (a, b) {
        (Some((a_is_nan, a)), Some((b_is_nan, b))) => a_is_nan == b_is_nan && (a == b || (a - b).abs() <= most(a.abs().max(b.abs()))),
        (a, b) => a.is_none() && b.is_none(),
    }
}

/// A new directory, which is removed at the end.
pub struct Directory(pub PathBuf);

impl Directory {
    pub fn new(name: &str) -> Self {
        let path = std::env::temp_dir().join(format!("{name}-{}", std::process::id()));
        std::fs::create_dir_all(&path).unwrap();
        Directory(path)
    }
}

impl Drop for Directory {
    fn drop(&mut self) {
        let _ = std::fs::remove_dir_all(&self.0);
    }
}
