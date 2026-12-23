//! Test data, and DuckDB to compare with.

use runtime::{ColumnType, Engine, Options};
use std::{
    io::Write,
    path::{Path, PathBuf},
    process::{Command, Stdio},
};

/// An engine with few threads, because many tests run at once.
pub fn engine() -> Engine {
    Engine::new(Options { threads: 3, ..Default::default() })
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
    pub ty: ColumnType,
    pub values: Vec<Option<i64>>,
    /// Whether to declare it as nullable, not whether it has nulls.
    pub nullable: bool,
}

/// Columns with all combinations of type, distribution and share of nulls.
pub fn columns(rows: usize, seed: u64) -> Vec<TestColumn> {
    let mut random = Random(seed);
    let mut columns = vec![];
    for ty in [ColumnType::Int32, ColumnType::Int64] {
        for kind in ["random", "small", "sorted", "repeated", "skewed", "extreme"] {
            for nulls in ["never", "none", "some", "runs", "most", "all"] {
                let mut previous = random.below(1000) as i64;
                let mut null = false;
                let values = (0..rows).map(|row| {
                    let value = match kind {
                        "random" => random.next() as i64 >> if ty == ColumnType::Int32 { 32 } else { 0 },
                        "small" => random.below(200) as i64 - 100,
                        "sorted" => {
                            previous += random.below(5) as i64;
                            previous
                        }
                        "repeated" => (row / 37 % 50) as i64 * 1001,
                        // Half of the rows have the same value.
                        "skewed" => (random.next() >> 32 >> random.below(33)) as i64 % 1_000_003,
                        _ => *random.pick(&[ty.min(), ty.min() + 1, -1, 0, 1, ty.max() - 1, ty.max()]),
                    };
                    null = match nulls {
                        "never" | "none" => false,
                        "some" => random.below(10) == 0,
                        "runs" => null ^ (random.below(300) == 0),
                        "most" => random.below(100) != 0,
                        _ => true,
                    };
                    (!null).then_some(value)
                });
                let values = values.collect();
                let bits = ty.width() * 8;
                columns.push(TestColumn { name: format!("{kind}{bits}_{nulls}"), ty, values, nullable: nulls != "never" });
            }
        }
    }
    columns
}

/// Queries that filter on every column in several ways, and sum up some of the others.
pub fn queries(columns: &[TestColumn], table: &str, per_column: usize, seed: u64) -> Vec<String> {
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

/// Runs statements in DuckDB, one per line, and returns what they print.
pub fn duckdb(script: &str) -> String {
    let mut child = Command::new("duckdb")
        .args(["-no-agent", "-batch", "-bail", "-csv", "-noheader", "-nullvalue", "NULL"])
        .stdin(Stdio::piped())
        .stdout(Stdio::piped())
        .spawn()
        .unwrap();
    child.stdin.take().unwrap().write_all(script.as_bytes()).unwrap();
    let output = child.wait_with_output().unwrap();
    assert!(output.status.success(), "duckdb failed");
    String::from_utf8(output.stdout).unwrap()
}

fn sql_type(ty: ColumnType) -> &'static str {
    match ty {
        ColumnType::Int32 => "INTEGER",
        ColumnType::Int64 => "BIGINT",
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
    let options = format!("auto_detect = false, delim = ',', header = false, nullstr = 'N', columns = {{{}}}", types.join(", "));
    format!("CREATE TABLE t ({});\nINSERT INTO t SELECT * FROM read_csv('{}', {options});\n", declared.join(", "), path.display())
}

pub type Row = Vec<Option<i128>>;

/// Runs queries that return a single row each.
pub fn expected(setup: &str, queries: &[String]) -> Vec<Row> {
    let script: String = queries.iter().map(|q| format!("{q};\n")).collect();
    let output = duckdb(&format!("{setup}{script}"));
    let cell = |cell: &str| (cell != "NULL").then(|| cell.parse().unwrap());
    let rows: Vec<Row> = output.lines().map(|line| line.split(',').map(cell).collect()).collect();
    assert_eq!(rows.len(), queries.len());
    rows
}

/// Compares our result with DuckDB's, whose sums have 128 bits.
pub fn check(query: &str, ours: runtime::Result<runtime::QueryResult>, expected: &Row) {
    let fits = |v: &Option<i128>| v.is_none_or(|v| i64::try_from(v).is_ok());
    match ours {
        Ok(result) => {
            let rows: Vec<Row> = result.rows.iter().map(|row| row.iter().map(|v| v.map(i128::from)).collect()).collect();
            assert_eq!(rows, std::slice::from_ref(expected), "{query}");
        }
        Err(runtime::Error::Compiler(compiler::Error::SumOverflow)) => {
            assert!(!expected.iter().all(fits), "{query}: overflowed, but the result is {expected:?}")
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
