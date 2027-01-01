//! Whole queries over random files, which use everything that the format allows.
//!
//! The writer knows the values, so the results don't depend on another reader. DuckDB still reads the
//! files as well, to make sure that they are valid.
//!
//! `PARQUET_SEED` and `PARQUET_TABLES` choose the first table and how many there are. A failure prints the
//! seed of its table.

use crate::{
    common::*,
    parquet_writer::{Contents, RandomFile, write},
    random_columns::random_column,
};
use compiler::IntervalKind;
use runtime::{BoxFuture, ByCode, End, Filtering, Options, Schema, Storage, Table, Type};
use parquet::{ParquetOptions, PartOptions, SkipOptions};
use std::{
    io,
    ops::Range,
    path::PathBuf,
    sync::{
        Arc,
        atomic::{AtomicU64, Ordering::Relaxed},
    },
    time::Duration,
};

struct RandomTable {
    seed: u64,
    columns: Vec<TestColumn>,
    files: Vec<RandomFile>,
    /// Whether DuckDB can't read some of the files, although they are valid.
    exotic: bool,
}

/// Prints how to reproduce a failure.
impl Drop for RandomTable {
    fn drop(&mut self) {
        if std::thread::panicking() {
            let layouts: String = self.files.iter().map(|f| &f.layout[..]).collect();
            eprintln!("{layouts}To repeat this: {}PARQUET_SEED={} PARQUET_TABLES=1 cargo test --workspace --test queries -- random_files", random::repeat(), self.seed);
        }
    }
}

impl RandomTable {
    fn new(seed: u64) -> Self {
        let mut random = Random(seed);
        let most = *random.pick(&[10, 300, 3000, 3000, 10_000, 50_000]);
        let rows = random.below(most + 1);
        // With a number for each row, results show which one is wrong.
        let numbers = (0..rows as i64).map(Some).collect();
        let mut columns = vec![TestColumn::new("id", Type::Int64, numbers, false)];
        columns.extend((0..1 + random.below(4)).map(|i| random_column(i, rows, &mut random)));

        let exotic = random.below(4) == 0;
        let contents = if exotic { Contents::Exotic } else { Contents::Mixed };
        let mut files = vec![];
        let mut start = 0;
        for left in (0..1 + random.below(3)).rev() {
            let end = if left == 0 { rows } else { start + random.below(rows - start + 1) };
            files.push(write(&columns, start..end, contents, &mut random));
            start = end;
        }
        RandomTable { seed, columns, files, exotic }
    }

    fn rows(&self) -> usize {
        self.columns[0].values.len()
    }
}

/// A file that isn't mapped. What comes after the bytes that were asked for is garbage.
pub struct InMemory(pub Arc<Vec<u8>>);

impl Storage for InMemory {
    fn name(&self) -> String {
        "a file in memory".into()
    }

    fn read_end(&self, len: usize) -> BoxFuture<io::Result<End>> {
        let end = End { size: self.0.len() as u64, bytes: self.0[self.0.len().saturating_sub(len)..].to_vec().into() };
        Box::pin(async { Ok(end) })
    }

    fn read(&self, mut ranges: Vec<(Range<u64>, Vec<u8>)>) -> BoxFuture<io::Result<Vec<Vec<u8>>>> {
        for (range, buffer) in &mut ranges {
            let (start, end) = (range.start as usize, range.end as usize);
            buffer[..end - start].copy_from_slice(&self.0[start..end]);
            buffer[end - start..].fill(0xff);
        }
        Box::pin(async { Ok(ranges.into_iter().map(|(_, buffer)| buffer).collect()) })
    }
}

fn check_schema(table: &Table, columns: &[TestColumn], rows: usize) {
    // Others in between can have several columns.
    let (names, Schema { facts, .. }) = (table.schema().stored_names(), table.schema());
    assert_eq!((facts.most_rows, facts.estimated_rows.0), (rows, rows));
    for column in columns {
        let promised = facts.columns[names.iter().position(|name| *name == column.name).unwrap()];
        let ty = if let Type::LargeDecimal { digits, scale } = column.ty { Type::Decimal { digits, scale } } else { column.ty };
        assert_eq!(promised.ty, ty);
        let promised = promised.bounds;
        assert!(promised.nullable || !column.values.contains(&None), "{} has nulls", column.name);
        let (all, long) = (promised.of(ty), |v: i64| if let Type::LargeDecimal { digits, .. } = column.ty { long(v, digits) } else { v as i128 });
        let is_between = |v: &i64| (all.min..=all.max).contains(&long(*v));
        assert!(column.values.iter().flatten().all(is_between), "{} has values outside of {}..={}", column.name, promised.min, promised.max);
    }
}

/// Every row with all its values. Without aggregates, no value can be hidden by another one.
fn all_rows(columns: &[TestColumn], rows: usize) -> Vec<Row> {
    let cell = |c: &TestColumn, row: usize| c.value(row).map(Cell::new);
    (0..rows).map(|row| columns.iter().map(|c| cell(c, row)).collect()).collect()
}

fn check_table(seed: u64) {
    let table = RandomTable::new(seed);
    let columns = &table.columns;
    let directory = Directory::new(&format!("random-files-{seed}"));
    let paths: Vec<PathBuf> = (0..table.files.len()).map(|i| directory.0.join(format!("{i}.parquet"))).collect();
    table.files.iter().zip(&paths).for_each(|(file, path)| std::fs::write(path, &file.bytes).unwrap());

    // With a single thread, the same seed always does the same.
    let filtering = [Filtering::Adaptive, Filtering::First, Filtering::Together][seed as usize % 3];
    let skip = SkipOptions { always: seed % 3 > 0, ..Default::default() };
    // Except for these, where all threads work on small parts of the same row groups.
    let (threads, parts) = if seed % 4 == 1 { (3, PartOptions { rows: 64 * (1 + seed as usize % 40), least: Duration::ZERO }) } else { (1, PartOptions::default()) };
    let (mut chosen, of_parquet) = (Options { threads, filtering, enough_known: 0, ..options() }, ParquetOptions { skip, parts });
    chosen.optimizer.only_large_decimals = seed % 5 == 0;
    chosen.groups.by_code = [ByCode::Always, ByCode::Always, ByCode::Adaptive, ByCode::Never][seed as usize / 2 % 4];
    let mut engine = with_parquet(chosen, of_parquet);
    let in_memory = |file: &RandomFile| -> Arc<dyn Storage> { Arc::new(InMemory(Arc::new(file.bytes.clone()))) };
    let opened = if seed.is_multiple_of(2) { engine.open(&paths) } else { engine.open_storage("parquet", &[], table.files.iter().map(in_memory).collect()) }.unwrap();
    check_schema(&opened, columns, table.rows());
    engine.add("t", opened);
    let rows = all_rows(columns, table.rows());
    let names: Vec<&str> = columns.iter().map(|c| &c.name[..]).collect();
    let sql = format!("SELECT {} FROM t", names.join(", "));
    check(&sql, engine.query(&sql), &rows);
    // Some rows that are far apart, and some neighbors. The other columns are then often read for only these.
    let mut random = Random(seed);
    for _ in 0..3 {
        let mut ids: Vec<usize> = (0..1 + random.below(30)).map(|_| random.below(table.rows() + 1)).collect();
        let (start, most) = (random.below(table.rows() + 1), *random.pick(&[1, 100, 3000]));
        let end = start + random.below(most);
        let list: Vec<String> = ids.iter().map(|id| id.to_string()).collect();
        let query = format!("{sql} WHERE (id IN ({}) OR id BETWEEN {start} AND {end})", list.join(", "));
        ids.extend(start..=end);
        ids.sort();
        ids.dedup();
        ids.retain(|id| *id < table.rows());
        let expected = |ids: &[usize]| -> Vec<Row> { ids.iter().map(|id| rows[*id].clone()).collect() };
        check(&query, engine.query(&query), &expected(&ids));
        // The same strings are then needed in different rows, first by the filter.
        for column in columns.iter().filter(|column| column.ty == Type::Text) {
            let text = random.pick(&column.texts);
            let query = format!("{query} AND {} <> '{text}'", column.name);
            let differs = |id: &usize| column.values[*id].is_some_and(|number| column.texts[number as usize] != *text);
            let left: Vec<usize> = ids.iter().copied().filter(differs).collect();
            check(&query, engine.query(&query), &expected(&left));
        }
    }

    let (limit, offset) = (seed as usize % 7 * 300, seed as usize % 3 * 100);
    let sorted = format!("SELECT {} FROM t ORDER BY id DESC LIMIT {limit} OFFSET {offset}", names.join(", "));
    let first = rows.iter().rev().skip(offset).take(limit).cloned();
    let ours = engine.query(&sorted).unwrap();
    assert!(cells(&ours).into_iter().eq(first), "{sorted}");

    // JSON has tests of its own for everything else.
    let columns: &[TestColumn] = &columns.iter().filter(|column| column.ty != Type::Json).cloned().collect::<Vec<_>>();
    let mut queries = queries(columns, "t", 2, seed);
    queries.extend(searching_queries(columns, "t", 2, seed));
    queries.extend(grouping_queries(columns, "t", 1, seed));
    // Some of these are in the footer, but not all bounds have to be exact there.
    for _ in 0..4 {
        let asked: Vec<String> = (0..1 + random.below(3)).map(|_| format!("{}({})", random.pick(&["min", "max", "count"]), random.pick(columns).name)).collect();
        let (start, end) = (random.below(table.rows() + 1), random.below(table.rows() + 1));
        let filter = random.pick(&[String::new(), format!(" WHERE id >= {start}"), format!(" WHERE id BETWEEN {start} AND {end}"), format!(" WHERE id < {end} AND id <> {start}")]).clone();
        queries.push(format!("SELECT {}, count(*) FROM t{filter}", asked.join(", ")));
    }
    // The best rows are searched for first, and then only these are read.
    for _ in 0..2 {
        let names: Vec<&str> = columns.iter().map(|column| &column.name[..]).collect();
        queries.push(format!("SELECT {} FROM t QUALIFY row_number() OVER (PARTITION BY {} ORDER BY id DESC) = 1", names.join(", "), random.pick(&names)));
    }
    let setup = create_table(columns, &directory.0);
    let expected_rows = expected(&setup, &queries);
    for (query, expected) in queries.iter().zip(&expected_rows) {
        check(query, engine.query(query), expected);
    }
    let sorted = row_queries(columns, "t", 5, seed);
    for (query, expected) in sorted.iter().zip(expected_in_order(&setup, &sorted)) {
        check_rows("random files", query, engine.query(&query.sql), &expected);
    }
    if !table.exotic {
        let files: Vec<String> = paths.iter().map(|p| format!("'{}'", p.display())).collect();
        let view = format!("CREATE VIEW t AS SELECT * FROM read_parquet([{}], union_by_name = true, binary_as_string = true);\n", files.join(", "));
        queries.push(sql);
        let from_files = expected(&view, &queries);
        for (query, (theirs, expected)) in queries.iter().zip(from_files.iter().zip(expected_rows.iter().chain([&rows]))) {
            // Averages can be rounded differently.
            let same = theirs == expected || query.contains("avg(") && theirs.len() == expected.len();
            assert!(same, "DuckDB reads something else from the files: {query}");
        }
    }
}

#[test]
fn random_files() {
    let seeds = random::seeds("PARQUET_SEED", "PARQUET_TABLES", 200);
    let next = AtomicU64::new(seeds.start);
    std::thread::scope(|scope| {
        for _ in 0..8 {
            scope.spawn(|| {
                while let seed = next.fetch_add(1, Relaxed)
                    && seed < seeds.end
                {
                    check_table(seed);
                }
            });
        }
    });
}

/// DuckDB gets the numbers that the intervals are made of, and reads the files as well, unless they have something that it can't read.
#[test]
fn random_intervals() {
    for seed in random::seeds("PARQUET_SEED", "PARQUET_TABLES", 40) {
        let random = &mut Random(seed);
        let most = *random.pick(&[10, 3000, 10_000]);
        let (rows, different) = (random.below(most + 1), *random.pick(&[3, 200, 1 << 20, 1 << 40]));
        let numbers: Vec<Option<i64>> = (0..rows).map(|_| (random.below(8) > 0).then(|| random.below(different) as i64)).collect();
        let id = TestColumn::new("id", Type::Int64, (0..rows as i64).map(Some).collect(), false);
        let is_exotic = random.below(3) == 0;
        let intervals = TestColumn::new("i", Type::Interval(IntervalKind::Parts), numbers.clone(), true);
        let file = write(&[id.clone(), intervals], 0..rows, if is_exotic { Contents::Exotic } else { Contents::Mixed }, random);

        let directory = Directory::new(&format!("random-intervals-{seed}"));
        let path = directory.0.join("file.parquet");
        std::fs::write(&path, &file.bytes).unwrap();
        let mut engine = make_engine(Options { filtering: *random.pick(&[Filtering::Adaptive, Filtering::First, Filtering::Together]), ..options() });
        let opened = if seed.is_multiple_of(2) { engine.open(&[&path]) } else { engine.open_storage("parquet", &[], vec![Arc::new(InMemory(Arc::new(file.bytes.clone())))]) };
        engine.add("t", opened.unwrap());
        let (a, b) = (random.below(rows + 1), random.below(rows + 1));
        let queries: Vec<String> = [
            "SELECT id, i FROM t",
            &format!("SELECT i FROM t WHERE id IN ({a}, {b}, {}) OR id BETWEEN {a} AND {}", a / 2, a + 100),
            &format!("SELECT id, i FROM t ORDER BY i DESC, id LIMIT 50 OFFSET {}", b / 2),
            "SELECT count(*), count(i), min(i), max(i) FROM t",
            "SELECT count(*), min(id) FROM t GROUP BY i",
            "SELECT id, extract(month FROM i), extract(day FROM i), extract(minute FROM i), i + INTERVAL '1 month' FROM t WHERE i IS NOT NULL",
            "SELECT id, TIMESTAMP '2024-01-31 10:00:00' + i FROM t",
            "SELECT id FROM t WHERE i > INTERVAL '1 year 2 days' AND i < INTERVAL '50 years'",
            &format!("SELECT count(*) FROM t WHERE i = (SELECT i FROM t WHERE id = {a})"),
            "SELECT count(*), sum(o.id) FROM t JOIN t AS o ON t.i = o.i AND t.id < 100",
        ].map(String::from).into();
        let made = "to_months((v % 30)::INTEGER) + to_days((v // 30 % 100000)::INTEGER) + to_milliseconds(v % 1099511627776 * 977 % 4294967296)";
        let setup = create_named_table("numbers", &[id, TestColumn::new("v", Type::Int64, numbers, true)], &directory.0) + &format!("CREATE VIEW t AS SELECT id, {made} AS i FROM numbers;\n");
        let expected_rows = expected(&setup, &queries);
        for (query, expected) in queries.iter().zip(&expected_rows) {
            check(&format!("PARQUET_SEED={seed}: {query}\n{}", file.layout), engine.query(query), expected);
        }
        if !is_exotic {
            let theirs = expected(&format!("CREATE VIEW t AS SELECT * FROM '{}';\n", path.display()), &queries[..2]);
            assert!(theirs == expected_rows[..2], "PARQUET_SEED={seed}: DuckDB reads something else from the file");
        }
    }
}

/// If the length of one doesn't fit in 64 bits, the query starts again with more room for them, unless it only needs their parts.
#[test]
fn long_intervals() {
    let directory = Directory::new("long-intervals");
    let path = |name: &str| directory.0.join(format!("{name}.parquet")).display().to_string();
    let write = |name: &str, months: i64| format!("COPY (SELECT to_months({months}) AS i FROM range(3)) TO '{}';\n", path(name));
    duckdb(&(write("fits", 3_500_000) + &write("too_long", 3_600_000)));
    let ask = |sql: &str, name: &str| {
        let result = engine().query(&sql.replace("{}", &format!("'{}'", path(name)))).unwrap_or_else(|error| panic!("{sql}: {error}"));
        result.rows.iter().map(|row| row.map(|value| value.map_or("NULL".into(), |value| value.to_string())).collect::<Vec<_>>().join("|")).collect::<Vec<_>>().join(", ")
    };
    for (name, text) in [("fits", "291666 years 8 months"), ("too_long", "300000 years")] {
        assert_eq!(ask("SELECT * FROM {} LIMIT 1", name), text);
        assert_eq!(ask("SELECT i, i > INTERVAL '1 day', extract(year FROM i) FROM {} LIMIT 1", name), format!("{text}|true|{}", &text[..6]));
        assert_eq!(ask("SELECT i, count(*), max(a.i), sum(extract(month FROM a.i)) FROM {} AS a JOIN {} AS b USING (i) GROUP BY i", name), format!("{text}|9|{text}|{}", if name == "fits" { 72 } else { 0 }));
        assert_eq!(ask("SELECT count(*) FROM {} WHERE extract(year FROM i) > 1000", name), "3");
        assert_eq!(ask("SELECT count(*) FROM (SELECT * FROM {} UNION SELECT INTERVAL '1 day') AS t", name), "2");
    }
}
