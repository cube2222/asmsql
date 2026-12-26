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
};
use runtime::{BoxFuture, End, Engine, Filtering, Options, ParquetTable, Schema, Storage, Type};
use std::{
    io,
    ops::Range,
    path::PathBuf,
    str::FromStr,
    sync::{
        Arc,
        atomic::{AtomicU64, Ordering::Relaxed},
    },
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
            eprintln!("{layouts}To repeat this: PARQUET_SEED={} PARQUET_TABLES=1 cargo test -p runtime random_files", self.seed);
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

/// A column whose values and nulls change their character along the way.
fn random_column(number: usize, rows: usize, random: &mut Random) -> TestColumn {
    let digits = 1 + random.below(18) as u8;
    let decimal = Type::Decimal { digits, scale: random.below(digits as usize + 1) as u8 };
    let ty = *random.pick(&[Type::Boolean, Type::Int32, Type::Int64, Type::Date, Type::Timestamp, Type::Timestamp, Type::TimestampNs, decimal, decimal, Type::Text, Type::Text, Type::Json]);
    let mut texts = if ty.is_text() { random_texts(rows, random) } else { vec![] };
    if ty == Type::Json {
        texts.iter_mut().for_each(|text| *text = format!("\"{}\"", text.replace('"', "\\\"")));
    }
    let (min, max) = if ty.is_text() { (0, texts.len() as i64 - 1) } else { limits(ty) };
    let most_bits = 1 + random.below(ty.stored().width().min(8) * 8);
    let limits = [min, min + 1, -1, 0, 1, max - 1, max].map(|limit| limit.clamp(min, max));
    let has_limits = random.below(4) == 0;
    // So that timestamps can also be stored in milliseconds.
    let step_size = if ty == Type::Timestamp && random.below(2) == 0 { 1000 } else { 1 };
    let mut values = vec![];
    while values.len() < rows {
        let bits = 1 + random.below(most_bits);
        let number = |random: &mut Random| {
            let number = random.next() as i64 >> (64 - bits);
            match ty {
                _ if ty.is_text() => number.rem_euclid(max + 1),
                _ if has_limits && random.below(3) == 0 => *random.pick(&limits),
                _ => number.clamp(min, max),
            }
        };
        let few = [(); 5].map(|()| number(random));
        let (kind, null_kind, step) = (random.below(4), random.below(8), random.below(1 << bits.min(if ty.is_text() { 2 } else { 20 })) as i64);
        let mut previous = few[0];
        let most = *random.pick(&[10, 300, 3000, 50_000]);
        for _ in 0..1 + random.below(most) {
            let value = match kind {
                0 => few[0],
                1 => *random.pick(&few),
                2 => {
                    previous = previous.saturating_add(random.below(step as usize + 1) as i64).min(max);
                    previous
                }
                _ => number(random),
            };
            let is_null = match null_kind {
                0 => true,
                1 => random.below(2) == 0,
                2 => random.below(20) == 0,
                // Kernels always decode 8 values, even if a whole batch has fewer.
                3 | 4 => random.below(500) > 0,
                _ => false,
            };
            values.push((!is_null).then_some(value / step_size * step_size));
        }
    }
    values.truncate(rows);
    let nullable = random.below(3) > 0;
    if !nullable {
        values.iter_mut().for_each(|v| *v = v.or(Some(max.min(7))));
    }
    // Queries leave out sums that could overflow where they can't be compared.
    let kind = if most_bits > 40 || has_limits { "random" } else { "small" };
    TestColumn { texts, ..TestColumn::new(format!("{kind}{number}"), ty, values, nullable) }
}

/// Strings for a column to choose from. Many start like the one before.
fn random_texts(rows: usize, random: &mut Random) -> Vec<String> {
    let count = *random.pick(&[1, 10, 300, 5000]);
    // Files should stay small.
    let longest = (*random.pick(&[5, 13, 30, 300, 5000])).min(2_000_000 / (rows + count));
    let shared = random.below(4);
    let mut texts: Vec<String> = vec![];
    for _ in 0..count {
        let len = random.below(longest + 1);
        let same = if random.below(4) < shared { random.below(len + 1) } else { 0 };
        let start: String = texts.last().map_or(String::new(), |text| text.chars().take(same).collect());
        let rest = len - start.chars().count();
        texts.push(start + &(0..rest).map(|_| *random.pick(&['a', 'b', 'c', '0', ' ', '"', ',', 'ß', '😀'])).collect::<String>());
    }
    if random.below(2) == 0 {
        texts.sort();
    }
    texts
}

/// A file that isn't mapped. What comes after the bytes that were asked for is garbage.
struct InMemory(Arc<Vec<u8>>);

impl Storage for InMemory {
    fn name(&self) -> String {
        "a file in memory".into()
    }

    fn read_end(&self, len: usize) -> BoxFuture<io::Result<End>> {
        let end = End { size: self.0.len() as u64, bytes: self.0[self.0.len().saturating_sub(len)..].to_vec() };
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

fn check_schema(table: &ParquetTable, columns: &[TestColumn], rows: usize) {
    let Schema { facts, names, .. } = table.schema();
    assert_eq!((facts.most_rows, facts.estimated_rows.0), (rows, rows));
    for column in columns {
        let promised = facts.columns[names.iter().position(|name| *name == column.name).unwrap()];
        assert_eq!(promised.ty, column.ty);
        let promised = promised.bounds;
        assert!(promised.nullable || !column.values.contains(&None), "{} has nulls", column.name);
        let is_between = |v: &i64| (promised.min..=promised.max).contains(v);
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
    let mut engine = Engine::new(Options { threads: 1, filtering, enough_known: 0, ..Default::default() });
    let in_memory = |file: &RandomFile| -> Arc<dyn Storage> { Arc::new(InMemory(Arc::new(file.bytes.clone()))) };
    let opened = if seed.is_multiple_of(2) { engine.open(&paths) } else { engine.open_storage(table.files.iter().map(in_memory).collect()) }.unwrap();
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
    queries.extend(grouping_queries(columns, "t", 1, seed));
    // Some of these are in the footer, but not all bounds have to be exact there.
    for _ in 0..4 {
        let asked: Vec<String> = (0..1 + random.below(3)).map(|_| format!("{}({})", random.pick(&["min", "max", "count"]), random.pick(columns).name)).collect();
        let (start, end) = (random.below(table.rows() + 1), random.below(table.rows() + 1));
        let filter = random.pick(&[String::new(), format!(" WHERE id >= {start}"), format!(" WHERE id BETWEEN {start} AND {end}"), format!(" WHERE id < {end} AND id <> {start}")]).clone();
        queries.push(format!("SELECT {}, count(*) FROM t{filter}", asked.join(", ")));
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
    fn setting<T: FromStr>(name: &str, default: T) -> T {
        std::env::var(name).ok().and_then(|value| value.parse().ok()).unwrap_or(default)
    }
    let first = setting("PARQUET_SEED", 1);
    let next = AtomicU64::new(first);
    let end = first + setting("PARQUET_TABLES", 200);
    std::thread::scope(|scope| {
        for _ in 0..8 {
            scope.spawn(|| {
                while let seed = next.fetch_add(1, Relaxed)
                    && seed < end
                {
                    check_table(seed);
                }
            });
        }
    });
}
