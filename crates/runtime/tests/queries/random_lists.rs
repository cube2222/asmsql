//! Lists in random files, as in [`random_files`](crate::random_files). The results are compared with the lists that were written, and with the same queries over a table in
//! memory.
//!
//! `LIST_SEED` and `LIST_TABLES` choose the first table and how many there are.

use crate::{
    changes::Changes,
    common::*,
    parquet_writer::{Contents, RandomFile, write_lists},
    random_columns::{ListColumn, random_column, random_lists, random_vectors},
    random_files::InMemory,
};
use compiler::lists::List;
use runtime::{Filtering, MemoryColumn, MemoryTable, Options, Storage, Type, Value};
use std::{
    path::{Path, PathBuf},
    process::Command,
    sync::{
        Arc,
        atomic::{AtomicU64, Ordering::Relaxed},
    },
};

struct RandomTable {
    seed: u64,
    columns: Vec<TestColumn>,
    lists: Vec<ListColumn>,
    files: Vec<RandomFile>,
    /// Whether DuckDB can't read some of the files, although they are valid.
    exotic: bool,
}

/// Prints how to reproduce a failure.
impl Drop for RandomTable {
    fn drop(&mut self) {
        if std::thread::panicking() {
            let layouts: String = self.files.iter().map(|f| &f.layout[..]).collect();
            eprintln!("{layouts}To repeat this: {}LIST_SEED={} LIST_TABLES=1 cargo test --workspace --test queries -- random_lists", random::repeat(), self.seed);
        }
    }
}

impl RandomTable {
    fn new(seed: u64) -> Self {
        let mut random = Random(seed);
        let most = *random.pick(&[10, 300, 3000, 3000, 10_000]);
        let rows = random.below(most + 1);
        let mut columns = vec![TestColumn::new("id", Type::Int64, (0..rows as i64).map(Some).collect(), false)];
        columns.extend((0..random.below(2)).map(|i| random_column(i, rows, &mut random)));
        let lists: Vec<ListColumn> = (0..1 + random.below(2)).map(|i| random_lists(i, rows, &mut random)).collect();
        let exotic = random.below(4) == 0;
        let contents = if exotic { Contents::Exotic } else { Contents::Mixed };
        let (mut files, mut start) = (vec![], 0);
        for left in (0..1 + random.below(3)).rev() {
            let end = if left == 0 { rows } else { start + random.below(rows - start + 1) };
            files.push(write_lists(&columns, &lists, start..end, contents, &mut random, &mut Changes::default()));
            start = end;
        }
        RandomTable { seed, columns, lists, files, exotic }
    }

    fn rows(&self) -> usize {
        self.columns[0].values.len()
    }
}

fn check_table(seed: u64) {
    let table = RandomTable::new(seed);
    let mut random = Random(seed);
    let directory = Directory::new(&format!("random-lists-{seed}"));
    let paths: Vec<PathBuf> = (0..table.files.len()).map(|i| directory.0.join(format!("{i}.parquet"))).collect();
    table.files.iter().zip(&paths).for_each(|(file, path)| std::fs::write(path, &file.bytes).unwrap());
    let filtering = [Filtering::Adaptive, Filtering::First, Filtering::Together][seed as usize % 3];
    let mut engine = make_engine(Options { threads: 1, filtering, enough_known: 0, ..options() });
    let in_memory = |file: &RandomFile| -> Arc<dyn Storage> { Arc::new(InMemory(Arc::new(file.bytes.clone()))) };
    let opened = if seed.is_multiple_of(2) { engine.open(&paths) } else { engine.open_storage("parquet", &[], table.files.iter().map(in_memory).collect()) }.unwrap();
    engine.add("t", opened);

    let names: Vec<&str> = table.lists.iter().map(|column| &column.values.name[..]).collect();
    let expected: Vec<Vec<Option<Vec<u8>>>> = table.lists.iter().map(|column| (0..table.rows()).map(|row| column.list(row)).collect()).collect();
    let check_rows = |sql: &str, rows: &[usize]| {
        let result = engine.query(sql).unwrap_or_else(|error| panic!("{sql}: {error}"));
        assert_eq!(result.rows.len(), rows.len(), "{sql}");
        for (found, row) in result.rows.iter().zip(rows) {
            let found: Vec<Option<Value>> = found.collect();
            assert_eq!(found[0], Some(Value::Integer(*row as i64)), "{sql}");
            for ((found, column), lists) in found[1..].iter().zip(&table.lists).zip(&expected) {
                let Type::List(of) = column.ty() else { unreachable!() };
                let expected = lists[*row].as_ref().map(|list| Value::List(List::new(*of, list)));
                assert!(*found == expected, "{} in row {row} is {found:?} instead of {expected:?}: {sql}", column.values.name);
            }
        }
    };
    let sql = format!("SELECT id, {} FROM t", names.join(", "));
    check_rows(&sql, &(0..table.rows()).collect::<Vec<_>>());
    // Some rows that are far apart, and some neighbors.
    for _ in 0..3 {
        let mut ids: Vec<usize> = (0..1 + random.below(30)).map(|_| random.below(table.rows() + 1)).collect();
        let (start, most) = (random.below(table.rows() + 1), *random.pick(&[1, 100, 3000]));
        let end = start + random.below(most);
        let list: Vec<String> = ids.iter().map(|id| id.to_string()).collect();
        ids.extend(start..=end);
        ids.sort();
        ids.dedup();
        ids.retain(|id| *id < table.rows());
        check_rows(&format!("{sql} WHERE id IN ({}) OR id BETWEEN {start} AND {end}", list.join(", ")), &ids);
    }

    let mut columns = vec![("id".to_string(), MemoryColumn::int64(&(0..table.rows() as i64).collect::<Vec<_>>()))];
    columns.extend(table.lists.iter().zip(&expected).map(|(column, lists)| (column.values.name.clone(), MemoryColumn::text_as(column.ty(), lists))));
    engine.add("m", MemoryTable::new(columns));
    for _ in 0..12 {
        let (column, other) = (random.pick(&table.lists), *random.pick(&names));
        let name = &column.values.name;
        // Another one of the same type, if there is one.
        let same = table.lists.iter().rev().find(|other| other.ty() == column.ty()).unwrap();
        let place = random.below(6) as i64 - 2;
        let mut queries = vec![
            format!("SELECT id, len({name}), {name} IS NULL FROM t"),
            format!("SELECT id, {name}[{place}], {name}[{place}:4], cardinality({other}) FROM t"),
            format!("SELECT count(*), count({name}), sum(len({name})) FROM t"),
            format!("SELECT id, unnest({name}) FROM t WHERE id % 3 = 1"),
            format!("SELECT count(*), count(v), min(id) FROM t, unnest({name}) u(v)"),
            format!("SELECT id, v, o FROM t, unnest({name}) WITH ORDINALITY AS u(v, o)"),
            format!("SELECT {name}, count(*), min(id) FROM t GROUP BY {name}"),
            format!("SELECT id, {name}, {other} FROM t WHERE len({name}) > 2 AND id % 7 < 5"),
            format!("SELECT id FROM t WHERE {name} = {} OR {name} IS NULL", same.values.name),
            format!("SELECT id, {name} FROM t ORDER BY {name} DESC, id LIMIT 20"),
            format!("SELECT count(*) FROM t WHERE {name} IS NOT NULL"),
            format!("SELECT id, {name} FROM t ORDER BY id DESC LIMIT 5"),
            // These only need a part of each list.
            format!("SELECT id, {name}[{place}] FROM t WHERE id % 5 < 4"),
            format!("SELECT max(id), count({name}[1]), count({name}[2:{}][1]) FROM t", place + 2),
            format!("SELECT id, len({name}) FROM t WHERE {name}[-1] IS NOT NULL"),
            // Only some values, also at a place that's different in each row, and next to those of another list.
            format!("SELECT id, {name}[1], {name}[{place}], {name}[-1] FROM t WHERE id % 13 > {}", random.below(13)),
            format!("SELECT id, {name}[id % 9 - 4], {name}[id % 3], {other}[id % 5 - 2] FROM t"),
            format!("SELECT id, {name}[id % 700], {other}[2] FROM t WHERE id % 97 < 3"),
            format!("SELECT id, list_filter({name}, lambda x, i: {}[i] IS NOT NULL) FROM t", same.values.name),
            format!("SELECT id, list_transform({name}, lambda x, i: coalesce({}[i], x)) FROM t", same.values.name),
        ];
        if column.depth == 1 {
            let mut wanted = || {
                let number = if column.values.values.is_empty() { None } else { *random.pick(&column.values.values) };
                match number {
                    _ if column.values.ty.is_text() => format!("'{}'", number.map_or("", |number| &column.values.texts[number as usize]).replace('\'', "''")),
                    // The smallest number of all isn't supported as a constant.
                    number => constant(number.unwrap_or(0).max(-i64::MAX), column.values.ty),
                }
            };
            let (wanted, second) = (wanted(), wanted());
            if column.values.ty != Type::Json {
                queries.extend([
                    format!("SELECT id FROM t WHERE array_contains({name}, {wanted})"),
                    format!("SELECT id, {wanted} = ANY({name}) FROM t"),
                    format!("SELECT id, array_contains({name}, {wanted}), array_contains({name}, {second}) FROM t WHERE id % 3 > 0"),
                    format!("SELECT count(*), min(id) FROM t WHERE {wanted} = ANY({name}) AND id % 11 < 9"),
                    format!("SELECT id, list_position({name}, {wanted}), {other}[list_position({name}, {second})], {name}[1] FROM t"),
                ]);
            }
        }
        let query = random.pick(&queries).clone();
        let in_memory = engine.query(&query.replace("FROM t", "FROM m")).unwrap_or_else(|error| panic!("{query}: {error}"));
        check(&query, engine.query(&query), &cells(&in_memory));
    }

    // DuckDB prints JSON in other ways, and leaves out the 0 of 0.5 if a decimal can't have anything else before the point.
    let is_printed_differently = |column: &ListColumn| match column.values.ty {
        Type::Decimal { digits, scale } => digits == scale,
        ty => ty == Type::Json,
    };
    if !table.exotic && !table.lists.iter().any(is_printed_differently) {
        let files: Vec<String> = paths.iter().map(|path| format!("'{}'", path.display())).collect();
        let query = format!("SELECT id, {} FROM read_parquet([{}], union_by_name = true, binary_as_string = true)", names.join(", "), files.join(", "));
        let theirs = results("", std::slice::from_ref(&query)).remove(0).unwrap_or_else(|error| panic!("{query}: {error}"));
        check(&sql, engine.query(&sql), &theirs);
    }
}

#[test]
fn random_lists_in_files() {
    let seeds = random::seeds("LIST_SEED", "LIST_TABLES", 200);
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

/// How far vectors are from each other. In a file, only their numbers are needed, which can stay in its pages. In memory, they are lists like all others.
fn check_vectors(seed: u64) {
    let mut random = Random(seed);
    let most = *random.pick(&[10, 300, 5000]);
    let vectors = random_vectors(1 + random.below(most), &mut random);
    let rows = vectors.starts.len() - 1;
    let id = TestColumn::new("id", Type::Int64, (0..rows as i64).map(Some).collect(), false);
    let contents = if random.below(4) == 0 { Contents::Exotic } else { Contents::Mixed };
    let file = write_lists(&[id], std::slice::from_ref(&vectors), 0..rows, contents, &mut random, &mut Changes::default());
    let filtering = [Filtering::Adaptive, Filtering::First, Filtering::Together][seed as usize % 3];
    let mut engine = make_engine(Options { threads: 1, filtering, ..options() });
    let storage: Arc<dyn Storage> = Arc::new(InMemory(Arc::new(file.bytes.clone())));
    engine.add("t", engine.open_storage("parquet", &[], vec![storage]).unwrap());
    let lists: Vec<Option<Vec<u8>>> = (0..rows).map(|row| vectors.list(row)).collect();
    engine.add("m", MemoryTable::new(vec![("id".into(), MemoryColumn::int64(&(0..rows as i64).collect::<Vec<_>>())), ("v".into(), MemoryColumn::text_as(vectors.ty(), &lists))]));
    // The first one is never null.
    let one = Value::List(List::new(vectors.values.ty, lists[0].as_ref().unwrap())).to_string().replace("nan", "0");
    let (id, step) = (random.below(rows), 2 + random.below(300));
    let queries = [
        "SELECT id, list_dot_product(v, v), list_cosine_similarity(v, v) FROM t".to_string(),
        format!("SELECT id, list_distance(v, {one}) FROM t"),
        format!("SELECT id FROM t ORDER BY list_cosine_distance(v, {one}), id LIMIT 5"),
        format!("SELECT id, list_distance(v, {one}) FROM t WHERE id % {step} = 0"),
        format!("SELECT id FROM t WHERE id % {step} = 1 ORDER BY list_distance(v, (SELECT v FROM t WHERE id = {id})), id LIMIT 3"),
        format!("SELECT max(list_dot_product(v, {one})), count(v) FROM t WHERE list_distance(v, {one}) > 0.5"),
        format!("SELECT id, v FROM t ORDER BY list_distance(v, {one}), id LIMIT 2"),
        format!("SELECT count(*) FROM t WHERE list_distance(v, {one}) IS NULL"),
    ];
    for query in queries {
        let [found, expected] = ["t", "m"].map(|table| engine.query(&query.replace("FROM t", &format!("FROM {table}"))).map(|result| cells(&result)).map_err(|error| error.to_string()));
        assert!(found == expected, "{:.300} over {rows} rows is {:.500} instead of {:.500}\n{}To repeat this: VECTOR_SEED={seed} VECTOR_TABLES=1", query, format!("{found:?}"), format!("{expected:?}"), file.layout);
    }
}

#[test]
fn vectors_in_files() {
    random::seeds("VECTOR_SEED", "VECTOR_TABLES", 150).for_each(check_vectors);
}

/// Files from DuckDB and PyArrow, compared with DuckDB. Statistics are about the values in these, and not about the lists.
#[test]
fn lists_from_other_writers() {
    let directory = Directory::new("lists-from-others");
    let list = |salt: usize, most: usize, value: &str| format!("list_transform(range((hash(i, {salt}) % {most})::BIGINT), lambda n: {value})");
    let some = |salt: usize, list: String| format!("CASE WHEN hash(i, {}) % 7 > 0 THEN {list} END", salt + 100);
    let columns = [
        ("numbers", some(1, list(1, 6, "CASE WHEN hash(i, n) % 5 > 0 THEN (hash(i, n) % 100)::INTEGER END"))),
        ("numbers_never", list(2, 6, "(hash(i, n) % 100)::BIGINT")),
        // Some of them go on over several pages and batches.
        ("long", some(3, format!("CASE WHEN i % 1500 = 7 THEN {} ELSE {} END", list(3, 9000, "n * 7919 % 10007"), list(4, 3, "n + 1")))),
        ("only_nulls", list(5, 4, "NULL::DOUBLE")),
        ("empty", "[]::INTEGER[]".into()),
        ("texts", some(6, list(6, 5, "CASE WHEN hash(i, n) % 9 > 0 THEN 'text ' || repeat('-', (hash(n, i) % 20)::INTEGER) || hash(i, n) % 50 END"))),
        ("texts_never", list(7, 3, "'a text with more than 12 bytes, number ' || n")),
        ("floats", some(12, list(12, 5, "CASE hash(i, n) % 5 WHEN 0 THEN 'nan'::DOUBLE WHEN 1 THEN 'infinity'::DOUBLE WHEN 2 THEN 0 WHEN 3 THEN 1.5 END"))),
        ("dates", some(8, list(8, 4, "DATE '2020-01-01' + (hash(i, n) % 1000)::INTEGER"))),
        ("decimals", list(9, 4, "((hash(i, n) % 100000)::INTEGER / 100)::DECIMAL(12, 2)")),
        ("nested", some(10, list(10, 4, "CASE WHEN hash(i, n) % 6 > 0 THEN list_transform(range((hash(n, i) % 4)::BIGINT), lambda m: CASE WHEN m <> 2 THEN (i + m)::INTEGER END) END"))),
        ("nested_never", list(11, 3, "list_transform(range((hash(n, i) % 3)::BIGINT), lambda m: 'x' || m)")),
    ];
    let made: Vec<String> = columns.iter().map(|(name, value)| format!("{value} AS {name}")).collect();
    let mut setup = format!("CREATE TABLE t AS SELECT i AS id, {} FROM range(12000) r(i);\n", made.join(", "));
    for (version, compression, rows) in [("v1", "snappy", 122_880), ("v2", "zstd", 2048), ("v1", "uncompressed", 5000), ("v2", "snappy", 122_880)] {
        setup += &format!("COPY t TO '{}/duckdb_{version}_{compression}.parquet' (FORMAT parquet, PARQUET_VERSION {version}, COMPRESSION {compression}, ROW_GROUP_SIZE {rows});\n", directory.0.display());
    }
    duckdb(&setup);
    let python = Path::new(env!("CARGO_MANIFEST_DIR")).join("tests/queries/pyarrow_lists.py");
    let mut command = Command::new("uv");
    command.args(["run", "--quiet", "--no-project", "--with", "pyarrow", "python"]).arg(python).args([&directory.0.join("duckdb_v1_snappy.parquet"), &directory.0]);
    assert!(command.status().unwrap().success());

    let mut queries = vec!["SELECT * FROM t".to_string(), "SELECT * FROM t WHERE id % 1000 IN (7, 8, 500)".into(), "SELECT id, numbers, nested FROM t ORDER BY id DESC LIMIT 20".into()];
    for (name, _) in &columns {
        queries.extend([
            format!("SELECT count({name}), count(*), sum(len({name})), min(len({name})) FROM t"),
            format!("SELECT id FROM t WHERE {name} IS NULL"),
            format!("SELECT count(*) FROM t WHERE {name} IS NOT NULL AND id > 300"),
            format!("SELECT id, {name}[1], {name}[-1], {name}[2:3] FROM t WHERE id % 3 = 0"),
            format!("SELECT id, {name}[-2:3] FROM t"),
            format!("SELECT id, {name}[id % 7 - 3], long[id], texts[id % 4] FROM t WHERE id % 1500 < 1200"),
            format!("SELECT count(*), count(v), min(id), max(id) FROM (SELECT id, unnest({name}) AS v FROM t) u"),
            format!("SELECT {name} AS k, count(*) FROM t WHERE id % 1500 <> 7 GROUP BY k"),
            format!("SELECT id, v, o FROM t, unnest({name}) WITH ORDINALITY AS u(v, o)"),
            format!("SELECT id, v FROM (SELECT id, unnest({name}) AS v FROM t WHERE id % 5 = 1) u WHERE v IS NOT NULL"),
        ]);
    }
    // The lists themselves next to their values.
    queries.extend(["numbers", "texts", "nested", "floats"].map(|name| format!("SELECT {name} AS k, count(v), count(*) FROM t, unnest({name}) u(v) GROUP BY k")));
    queries.extend(["numbers_never", "texts", "nested", "floats"].map(|name| format!("SELECT id, {name}, v FROM t, unnest({name}) u(v)")));
    for (name, value) in [("floats", "'nan'::DOUBLE"), ("floats", "0::DOUBLE"), ("numbers", "50"), ("numbers_never", "99"), ("long", "77"), ("texts", "'text -7'"), ("dates", "DATE '2021-01-01'"), ("decimals", "123.45")] {
        queries.extend([
            format!("SELECT count(*) FROM t WHERE {name} > [{value}]"),
            format!("SELECT id FROM t WHERE {name} < [{value}] AND id < 500"),
            format!("SELECT id FROM t WHERE list_contains({name}, {value})"),
            format!("SELECT id, CASE WHEN {name} IS NOT NULL THEN {value} = ANY({name}) END FROM t"),
            format!("SELECT v, count(*) FROM (SELECT unnest({name}) AS v FROM t) u WHERE v > {value} GROUP BY v"),
        ]);
    }
    let expected = expected(&setup, &queries);
    let files: Vec<PathBuf> = std::fs::read_dir(&directory.0).unwrap().map(|file| file.unwrap().path()).filter(|path| path.extension().is_some_and(|end| end == "parquet")).collect();
    assert_eq!(files.len(), 4 + 7);
    std::thread::scope(|scope| {
        for file in &files {
            let (queries, expected) = (&queries, &expected);
            scope.spawn(move || {
                let mut engines = filtering_engines();
                engines.iter_mut().for_each(|engine| engine.add("t", engine.open(&[file]).unwrap()));
                for ((query, expected), engine) in queries.iter().zip(expected).zip(engines.iter().cycle()) {
                    check(&format!("{query} -- {}", file.display()), engine.query(query), expected);
                }
            });
        }
    });
}

/// Lists that have something else in another file, or that aren't there, can't be used. All others can.
#[test]
fn lists_in_only_some_files() {
    let directory = Directory::new("lists-in-some");
    let files = ["a", "b"].map(|name| directory.0.join(format!("{name}.parquet")));
    let write = |file: &PathBuf, columns: &str| format!("COPY (SELECT {columns} FROM range(3) r(i)) TO '{}' (FORMAT parquet);\n", file.display());
    let run = |columns: [&str; 2], sql: &str| {
        duckdb(&files.iter().zip(columns).map(|(file, columns)| write(file, columns)).collect::<String>());
        let mut engine = make_engine(Options::default());
        engine.add("t", engine.open(&files).unwrap());
        engine.query(sql).map(|result| cells(&result)).map_err(|error| error.to_string())
    };
    let same = "i AS id, [i, NULL] AS l, [[i::VARCHAR]] AS n";
    let list = |text: &str| Some(Cell::Text(text.into()));
    assert_eq!(run([same, same], "SELECT l, n FROM t WHERE id = 2"), Ok(vec![vec![list("[2, NULL]"), list("[[2]]")]; 2]));
    assert_eq!(run([same, "i AS id, [i::INTEGER] AS l"], "SELECT l FROM t WHERE id = 1"), Ok(vec![vec![list("[1, NULL]")], vec![list("[1]")]]));
    for other in ["i AS id, i AS l", "i AS id, [[i]] AS l", "i AS id, ['a'] AS l", "i AS id"] {
        let error = run([same, other], "SELECT l FROM t").unwrap_err();
        let expected = if other.contains("'a'") { "b.parquet, but converting 'a' to BIGINT isn't possible" } else { "column `l`, which isn't the same in all files" };
        assert!(error.contains(expected), "{other}: {error}");
        assert_eq!(run([same, other], "SELECT count(*), max(id) FROM t"), Ok(vec![vec![Some(Cell::Number(6)), Some(Cell::Number(2))]]));
    }
    // Structs can't be read, but don't get in the way, also if the columns in them have the same names.
    let with_structs = "{'l': [i], 'element': i} AS s, [i, i + 1] AS l, {'l': {'l': [1]}} AS u, ['x'] AS element";
    assert_eq!(run([with_structs, with_structs], "SELECT l, element FROM t LIMIT 1"), Ok(vec![vec![list("[0, 1]"), list("[x]")]]));
}
