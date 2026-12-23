//! Test data, and DuckDB to compare with.

use runtime::{ColumnType, Engine, GroupOptions, Options, SortOptions, Strategy, Type, Value};
use std::{
    io::Write,
    path::{Path, PathBuf},
    process::{Command, Stdio},
};

/// An engine with few threads, because many tests run at once.
pub fn engine() -> Engine {
    Engine::new(Options { threads: 3, ..Default::default() })
}

/// Engines that group in different ways, which are chosen so that rare cases happen all the time.
pub fn grouping_engines() -> Vec<(&'static str, Engine)> {
    let groups = |strategy, merge_size, hash_mask| GroupOptions { strategy, table_size: 0, merge_size, hash_mask };
    let (all, large) = (u32::MAX, usize::MAX);
    let options = [
        ("default", GroupOptions::default()),
        ("tiny tables", groups(Strategy::Adaptive, large, all)),
        ("tiny tables, never direct, always split", groups(Strategy::Aggregate, 1, all)),
        ("always direct, always split", groups(Strategy::Partition, 1, all)),
        // Only 4 partitions, so they often turn out to be too large.
        ("large partitions", groups(Strategy::Partition, 1 << 17, 0xc0ff_ffff)),
        // Also at most 64 different slots in each.
        ("bad hashes", groups(Strategy::Adaptive, large, 0xc0fc_0000)),
        ("bad hashes, always direct", groups(Strategy::Partition, large, 0xc0fc_0000)),
    ];
    let engine = |groups| Engine::new(Options { threads: 3, groups, ..Default::default() });
    options.into_iter().map(|(name, options)| (name, engine(options))).collect()
}

/// Engines that sort in different ways, so that rare cases happen all the time.
pub fn sorting_engines() -> Vec<(&'static str, Engine)> {
    let options = [
        ("default", SortOptions::default()),
        ("tiny parts", SortOptions { part_size: 100, ..Default::default() }),
        ("small digits, all of them", SortOptions { part_size: 1 << 12, digit_bits: 4, moves: 0 }),
    ];
    let engine = |sort| Engine::new(Options { threads: 3, sort, ..Default::default() });
    options.into_iter().map(|(name, options)| (name, engine(options))).collect()
}

/// SplitMix64.
pub struct Random(pub u64);

impl Random {
    pub fn next(&mut self) -> u64 {
        self.0 = self.0.wrapping_add(0x9e3779b97f4a7c15);
        let z = (self.0 ^ self.0 >> 30).wrapping_mul(0xbf58476d1ce4e5b9);
        let z = (z ^ z >> 27).wrapping_mul(0x94d049bb133111eb);
        z ^ z >> 31
    }

    pub fn below(&mut self, n: usize) -> usize {
        (self.next() % n as u64) as usize
    }

    pub fn pick<'a, T>(&mut self, from: &'a [T]) -> &'a T {
        &from[self.below(from.len())]
    }
}

pub struct TestColumn {
    pub name: String,
    pub ty: Type,
    pub values: Vec<Option<i64>>,
    /// Whether to declare it as nullable, not whether it has nulls.
    pub nullable: bool,
}

/// The smallest and largest value that a column of this type can have in our tests.
pub fn limits(ty: Type) -> (i64, i64) {
    match ty {
        // DuckDB can't read its own output for years before 1 or after 9999.
        Type::Date => (-719_162, 2_932_896),
        Type::Decimal { digits, .. } => (1 - 10i64.pow(digits as u32), 10i64.pow(digits as u32) - 1),
        _ => (ty.stored().min(), ty.stored().max()),
    }
}

/// Columns with all combinations of type, distribution and share of nulls.
pub fn columns(rows: usize, seed: u64) -> Vec<TestColumn> {
    let mut random = Random(seed);
    let mut columns = vec![];
    for ty in [Type::Int32, Type::Int64] {
        let stored = ty.stored();
        for kind in ["random", "small", "sorted", "repeated", "skewed", "extreme"] {
            for nulls in ["never", "none", "some", "runs", "most", "all"] {
                let mut previous = random.below(1000) as i64;
                let mut null = false;
                let values = (0..rows).map(|row| {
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
                    (!null).then_some(value)
                });
                let values = values.collect();
                let bits = stored.width() * 8;
                columns.push(TestColumn { name: format!("{kind}{bits}_{nulls}"), ty, values, nullable: nulls != "never" });
            }
        }
    }
    columns
}

/// The columns that can be filtered and summed up. So far, dates and decimals can only be keys.
fn integers(columns: &[TestColumn]) -> Vec<&TestColumn> {
    columns.iter().filter(|c| matches!(c.ty, Type::Int32 | Type::Int64)).collect()
}

/// Queries that filter on every column in several ways, and sum up some of the others.
pub fn queries(columns: &[TestColumn], table: &str, per_column: usize, seed: u64) -> Vec<String> {
    let columns = &integers(columns);
    let mut random = Random(seed);
    let mut queries = vec![format!("SELECT count(*) FROM {table}")];
    for column in columns {
        for i in 0..per_column {
            let sums = (0..random.below(4)).map(|_| format!("sum({})", random.pick(columns).name));
            let mut outputs: Vec<String> = sums.chain([format!("sum({})", column.name)]).collect();
            outputs.insert(random.below(outputs.len()), "count(*)".into());
            let op = random.pick(&["=", "<>", "<", "<=", ">", ">="]);
            let constant = match random.below(6) {
                0 => 0,
                1 => *random.pick(&[i64::MIN, i64::MAX, 1 << 32, i32::MAX as i64]),
                _ if column.values.is_empty() => 5,
                _ => random.pick(&column.values).unwrap_or(1),
            };
            let filter = if i == 0 { String::new() } else { format!(" WHERE {} {op} {constant}", column.name) };
            queries.push(format!("SELECT {} FROM {table}{filter}", outputs.join(", ")));
        }
    }
    queries
}

/// Queries with one to three keys. Each column is the first key of `per_column` of them.
pub fn grouping_queries(columns: &[TestColumn], table: &str, per_column: usize, seed: u64) -> Vec<String> {
    let mut random = Random(seed);
    let mut queries = vec![];
    for first in columns {
        for _ in 0..per_column {
            let mut keys = vec![&first.name];
            keys.extend((0..random.below(4) / 2).map(|_| &random.pick(columns).name));
            // `HAVING` hides groups, but they still fail if their sum doesn't fit. That has its own test.
            let having = random.below(3) == 0;
            let fits = |c: &&TestColumn| !having || c.ty == Type::Int32 || !(c.name.starts_with("random") || c.name.starts_with("extreme"));
            let integers = integers(columns);
            let values: Vec<&TestColumn> = integers.iter().copied().filter(fits).collect();
            let mut aggregates: Vec<String> = (0..random.below(4)).map(|_| format!("sum({})", random.pick(&values).name)).collect();
            if random.below(3) > 0 {
                aggregates.push("count(*)".into());
            }
            let mut outputs: Vec<&str> = keys.iter().map(|k| &k[..]).filter(|_| random.below(5) > 0).collect();
            outputs.extend(aggregates.iter().map(|a| &a[..]));
            if outputs.is_empty() {
                outputs.push(keys[0]);
            }
            let mut sql = format!("SELECT {} FROM {table}", outputs.join(", "));
            if random.below(2) == 0 {
                let column = random.pick(&integers);
                let constant = if column.values.is_empty() { 5 } else { random.pick(&column.values).unwrap_or(1) };
                sql += &format!(" WHERE {} {} {constant}", column.name, random.pick(&["<>", "<", ">="]));
            }
            sql += &format!(" GROUP BY {}", keys.iter().map(|k| &k[..]).collect::<Vec<_>>().join(", "));
            if having {
                let key = if integers.iter().any(|c| c.name == first.name) { keys[0] } else { "count(*)" };
                let what = if aggregates.is_empty() { key } else { random.pick(&aggregates) };
                sql += &format!(" HAVING {what} {} {}", random.pick(&["=", "<>", "<", "<=", ">", ">="]), random.below(20));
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
    /// All rows that it could return, in order. The keys to sort by come after the columns of the result.
    all: String,
    outputs: usize,
    offset: usize,
    limit: usize,
}

impl RowQuery {
    /// Makes both kinds of zero the same in the keys of the rows, as well as both kinds of NaN. DuckDB prints
    /// the difference, but doesn't look at it when sorting.
    pub fn same_floats(&self, all: &mut [Row]) {
        for cell in all.iter_mut().flat_map(|row| &mut row[self.outputs..]).flatten() {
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
    (0..count).map(|i| row_query(columns, &columns[i % columns.len()].name, table, &mut random)).collect()
}

fn row_query(columns: &[TestColumn], first: &str, table: &str, random: &mut Random) -> RowQuery {
    let rows = columns[0].values.len();
    // What there is after grouping, or else the columns of the table.
    let mut available: Vec<String> = columns.iter().map(|c| c.name.clone()).collect();
    let mut rest = String::new();
    let is_integer = |c: &&TestColumn| matches!(c.ty, Type::Int32 | Type::Int64);
    let integers: Vec<&TestColumn> = columns.iter().filter(is_integer).collect();
    if random.below(3) == 0 && !integers.is_empty() {
        let column = random.pick(&integers);
        let constant = if column.values.is_empty() { 5 } else { random.pick(&column.values).unwrap_or(1) };
        rest += &format!(" WHERE {} {} {constant}", column.name, random.pick(&["<>", "<", ">="]));
    }
    // Groups of floats aren't supported yet.
    if random.below(3) == 0 && columns.iter().all(|c| c.ty != Type::Float) {
        // Sums of these always fit.
        let small: Vec<&TestColumn> = columns.iter().filter(|c| c.ty == Type::Int32).collect();
        let keys: Vec<String> = (0..1 + random.below(2)).map(|i| if i == 0 { first.into() } else { random.pick(columns).name.clone() }).collect();
        rest += &format!(" GROUP BY {}", keys.join(", "));
        available = [keys, vec!["count(*)".into(), format!("sum({})", random.pick(&small).name)]].concat();
        if random.below(3) == 0 {
            rest += &format!(" HAVING count(*) {} {}", random.pick(&["<", ">"]), random.below(5));
        }
    }

    let outputs: Vec<String> = (0..1 + random.below(5)).map(|_| random.pick(&available).clone()).collect();
    let is_number = |name: &&String| name.contains('(') || integers.iter().any(|c| c.name == **name);
    let numbers: Vec<&String> = available.iter().filter(is_number).collect();
    let (mut keys, mut texts) = (vec![], vec![]);
    let sorts = random.below(5) > 0;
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
                let key = if i == 0 { &available[available.iter().position(|a| a == first).unwrap()] } else { random.pick(&available) };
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
    let mut sql = format!("SELECT {} FROM {table}{rest}", list(named.clone()));
    let with_keys = [named, keys.iter().map(|(key, _)| key.clone()).collect()].concat();
    let mut all = format!("SELECT {} FROM {table}{rest}", list(with_keys));
    if sorts {
        sql += &format!(" ORDER BY {}", list(texts));
        all += &format!(" ORDER BY {}", list(keys.iter().map(|(key, options)| format!("{key}{options}")).collect()));
    }
    sql += &limit.map_or(String::new(), |limit| format!(" LIMIT {limit}"));
    sql += &offset.map_or(String::new(), |offset| format!(" OFFSET {offset}"));
    RowQuery { sql, all, outputs: outputs.len(), offset: offset.unwrap_or(0), limit: limit.unwrap_or(usize::MAX) }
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
        let all = format!("SELECT {list}, {list} {from} LIMIT {}", offset + limit);
        RowQuery { sql: format!("SELECT {list} {from} LIMIT {limit} OFFSET {offset}"), all, outputs: outputs.len(), offset, limit }
    };
    (0..count).map(|_| query()).collect()
}

/// All rows that could be in each result, in order.
pub fn expected_rows(setup: &str, queries: &[RowQuery]) -> Vec<Vec<Row>> {
    results(setup, &queries.iter().map(|query| query.all.clone()).collect::<Vec<_>>())
}

/// Checks that the rows have the right keys, and that each of them exists. Rows with the same keys can come in
/// any order, and with a limit, any of them can be left out.
pub fn check_rows(name: &str, query: &RowQuery, ours: runtime::Result<runtime::QueryResult>, all: &[Row]) {
    let result = ours.unwrap_or_else(|error| panic!("{} -- {name}: {error}", query.sql));
    let ours: Vec<Row> = result.rows.iter().map(|row| row.map(|value| value.map(cell)).collect()).collect();
    let range = query.offset.min(all.len())..query.offset.saturating_add(query.limit).min(all.len());
    assert_eq!(ours.len(), range.len(), "{} -- {name}: the number of rows", query.sql);
    let mut start = 0;
    for same in all.chunk_by(|a, b| a[query.outputs..] == b[query.outputs..]) {
        let end = start + same.len();
        let part = start.clamp(range.start, range.end)..end.clamp(range.start, range.end);
        let mut found = ours[part.start - range.start..part.end - range.start].to_vec();
        let mut possible: Vec<&[Option<Cell>]> = same.iter().map(|row| &row[..query.outputs]).collect();
        found.sort();
        possible.sort();
        let mut possible = possible.into_iter();
        for row in found {
            assert!(possible.any(|p| p == row), "{} -- {name}: there are too many of {row:?} at {part:?}", query.sql);
        }
        start = end;
    }
}

/// Runs statements in DuckDB, one per line, and returns what they print.
pub fn duckdb(script: &str) -> String {
    let mut child = Command::new("duckdb")
        .args(["-no-agent", "-batch", "-bail", "-csv", "-noheader", "-nullvalue", "NULL"])
        .stdin(Stdio::piped())
        .stdout(Stdio::piped())
        .spawn()
        .unwrap();
    let mut input = child.stdin.take().unwrap();
    // Both sides would wait for each other if nobody reads the output meanwhile.
    let output = std::thread::scope(|scope| {
        scope.spawn(move || input.write_all(script.as_bytes()).unwrap());
        child.wait_with_output().unwrap()
    });
    assert!(output.status.success(), "duckdb failed");
    String::from_utf8(output.stdout).unwrap()
}

fn sql_type(ty: Type) -> String {
    match ty {
        Type::Boolean => "BOOLEAN".into(),
        Type::Int32 => "INTEGER".into(),
        Type::Int64 => "BIGINT".into(),
        Type::Date => "DATE".into(),
        Type::Decimal { digits, scale } => format!("DECIMAL({digits}, {scale})"),
        Type::Float => "DOUBLE".into(),
    }
}

/// A statement that creates the table `t` in DuckDB, via a CSV file.
pub fn create_table(columns: &[TestColumn], directory: &Path) -> String {
    let path = directory.join("data.csv");
    let mut csv = std::io::BufWriter::new(std::fs::File::create(&path).unwrap());
    for row in 0..columns[0].values.len() {
        for (i, column) in columns.iter().enumerate() {
            let comma = if i == 0 { "" } else { "," };
            match column.values[row] {
                Some(value) => write!(csv, "{comma}{}", Value::new(value, column.ty)).unwrap(),
                None => write!(csv, "{comma}N").unwrap(),
            }
        }
        writeln!(csv).unwrap();
    }
    csv.flush().unwrap();
    let not_null = |c: &TestColumn| if c.nullable { "" } else { " NOT NULL" };
    let declared: Vec<String> = columns.iter().map(|c| format!("{} {}{}", c.name, sql_type(c.ty), not_null(c))).collect();
    let types: Vec<String> = columns.iter().map(|c| format!("'{}': '{}'", c.name, sql_type(c.ty))).collect();
    let options = format!("auto_detect = false, delim = ',', header = false, nullstr = 'N', columns = {{{}}}", types.join(", "));
    format!("CREATE TABLE t ({});\nINSERT INTO t SELECT * FROM read_csv('{}', {options});\n", declared.join(", "), path.display())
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
        // DuckDB leaves out the 0 before the point if a decimal only has digits after it.
        let with_zero = || if text.starts_with('.') { format!("0{text}") } else { text.replace("-.", "-0.") };
        text.parse().map_or_else(|_| Cell::Text(with_zero()), Cell::Number)
    }

    /// Whether it's not an integer with more than 64 bits, which can only be a sum.
    pub fn fits(&self) -> bool {
        if let Cell::Number(number) = self { i64::try_from(*number).is_ok() } else { true }
    }
}

pub type Row = Vec<Option<Cell>>;

/// Runs queries, and returns the sorted rows of each.
pub fn expected(setup: &str, queries: &[String]) -> Vec<Vec<Row>> {
    let mut results = results(setup, queries);
    results.iter_mut().for_each(|rows| rows.sort());
    results
}

/// Runs queries, and returns the rows of each.
fn results(setup: &str, queries: &[String]) -> Vec<Vec<Row>> {
    let script: String = queries.iter().map(|q| format!("{q};\nSELECT 'end';\n")).collect();
    let output = duckdb(&format!("{setup}{script}"));
    let cell = |cell: &str| (cell != "NULL").then(|| Cell::parse(cell));
    let mut results = vec![];
    let mut rows = vec![];
    for line in output.lines() {
        if line == "end" {
            results.push(std::mem::take(&mut rows));
        } else {
            rows.push(line.split(',').map(cell).collect());
        }
    }
    assert_eq!(results.len(), queries.len());
    results
}

/// Our rows, sorted, if they only have integers.
pub fn rows(result: &runtime::QueryResult) -> Vec<Vec<Option<i128>>> {
    let integer = |value| if let Value::Integer(value) = value { value as i128 } else { panic!("{value} is not an integer") };
    let mut rows: Vec<_> = result.rows.iter().map(|row| row.map(|value| value.map(integer)).collect()).collect();
    rows.sort();
    rows
}

fn cell(value: Value) -> Cell {
    match value {
        Value::Integer(value) => Cell::Number(value as i128),
        other => Cell::parse(&other.to_string()),
    }
}

/// Compares our result with DuckDB's, whose sums have 128 bits.
pub fn check(query: &str, ours: runtime::Result<runtime::QueryResult>, expected: &[Row]) {
    match ours {
        Ok(result) => {
            let mut rows: Vec<Row> = result.rows.iter().map(|row| row.map(|value| value.map(Cell::new)).collect()).collect();
            rows.sort();
            if rows != expected {
                let differs = rows.iter().zip(expected).position(|(a, b)| a != b).unwrap_or(rows.len().min(expected.len()));
                let (ours, theirs) = (rows.get(differs), expected.get(differs));
                panic!("{query}: {} rows instead of {}, and row {differs} is {ours:?} instead of {theirs:?}", rows.len(), expected.len());
            }
        }
        Err(runtime::Error::Compiler(compiler::Error::SumOverflow)) => {
            assert!(!expected.iter().flatten().flatten().all(Cell::fits), "{query}: overflowed, but all results fit")
        }
        Err(error) => panic!("{query}: {error}"),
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
