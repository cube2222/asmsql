//! Structs, lists and maps in random files, up to four levels deep. The results are compared with what was written, with a table that has each field as a column of its own, and with DuckDB.
//!
//! `STRUCT_SEED` and `STRUCT_TABLES` choose the first table and how many there are.

use crate::{
    changes::Changes,
    common::*,
    copy_parquet::check_with_pyarrow,
    nested::{NestedColumn, Node, random_nested},
    parquet_writer::{Contents, RandomFile, write_nested},
    random_columns::random_column,
    random_files::InMemory,
};
use compiler::lists::write_quoted;
use runtime::{Engine, Filtering, MemoryColumn, MemoryTable, Options, Storage, Type};
use std::{
    collections::HashMap,
    path::PathBuf,
    sync::{
        Arc,
        atomic::{AtomicU64, Ordering::Relaxed},
    },
};

struct RandomTable {
    seed: u64,
    columns: Vec<TestColumn>,
    nested: Vec<NestedColumn>,
    files: Vec<RandomFile>,
    /// Whether DuckDB can't read some of the files, although they are valid.
    exotic: bool,
}

/// Prints how to reproduce a failure.
impl Drop for RandomTable {
    fn drop(&mut self) {
        if std::thread::panicking() {
            let layouts: String = self.files.iter().map(|f| &f.layout[..]).collect();
            eprintln!("{layouts}To repeat this: {}STRUCT_SEED={} STRUCT_TABLES=1 cargo test --workspace --test queries -- random_structs", random::repeat(), self.seed);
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
        let nested: Vec<NestedColumn> = (0..1 + random.below(2)).map(|i| {
            let depth = 1 + random.below(4);
            random_nested(i, rows, depth, &mut random)
        }).collect();
        let exotic = random.below(4) == 0;
        let contents = if exotic { Contents::Exotic } else { Contents::Mixed };
        let (mut files, mut start) = (vec![], 0);
        for left in (0..1 + random.below(3)).rev() {
            let end = if left == 0 { rows } else { start + random.below(rows - start + 1) };
            files.push(write_nested(&columns, &[], &nested, start..end, contents, &mut random, &mut Changes::default()));
            start = end;
        }
        RandomTable { seed, columns, nested, files, exotic }
    }

    fn rows(&self) -> usize {
        self.columns[0].values.len()
    }
}

/// A field, and what it's called in a table where it's a column of its own.
struct Field<'a> {
    names: Vec<&'a str>,
    column: &'a NestedColumn,
    node: &'a Node,
    flat: String,
}

impl Field<'_> {
    /// `nested0.a."with space"`, or with brackets.
    fn sql(&self, random: &mut Random) -> String {
        let has_brackets = random.below(4) == 0;
        self.names.iter().fold(self.column.name.clone(), |sql, name| if has_brackets { format!("{sql}['{name}']") } else { format!("{sql}.\"{name}\"") })
    }

    /// If it's something that a table in memory can have. It can't have decimals with more than 18 digits.
    fn values(&self) -> Option<&TestColumn> {
        if let Node::Values(column) = self.node && !matches!(column.ty, Type::LargeDecimal { .. }) { Some(column) } else { None }
    }

    fn is_missing(&self, row: usize) -> bool {
        self.column.node.is_missing(&self.names, row)
    }
}

fn quoted_text(text: &str) -> String {
    let mut quoted = String::new();
    write_quoted(&mut quoted, text).unwrap();
    quoted
}

fn check_table(seed: u64) {
    let table = RandomTable::new(seed);
    let mut random = Random(seed);
    let directory = Directory::new(&format!("random-structs-{seed}"));
    let paths: Vec<PathBuf> = (0..table.files.len()).map(|i| directory.0.join(format!("{i}.parquet"))).collect();
    table.files.iter().zip(&paths).for_each(|(file, path)| std::fs::write(path, &file.bytes).unwrap());
    let filtering = [Filtering::Adaptive, Filtering::First, Filtering::Together][seed as usize % 3];
    let mut engine = make_engine(Options { threads: 1, filtering, enough_known: 0, ..options() });
    let in_memory = |file: &RandomFile| -> Arc<dyn Storage> { Arc::new(InMemory(Arc::new(file.bytes.clone()))) };
    let opened = if seed.is_multiple_of(2) { engine.open(&paths) } else { engine.open_storage("parquet", &[], table.files.iter().map(in_memory).collect()) }.unwrap();
    engine.add("t", opened);

    let texts: Vec<Vec<Option<String>>> = table.nested.iter().map(|column| (0..table.rows()).map(|row| column.node.text(row)).collect()).collect();
    let text = |value: Option<runtime::Value>| value.map(|value| value.to_string());
    let check_rows = |engine: &Engine, sql: &str, rows: &[usize], expected: &[&dyn Fn(usize) -> Option<String>]| {
        let result = engine.query(sql).unwrap_or_else(|error| panic!("{sql}: {error}"));
        assert_eq!(result.rows.len(), rows.len(), "{sql}");
        for (mut found, row) in result.rows.iter().zip(rows) {
            assert_eq!(text(found.next().unwrap()), Some(row.to_string()), "{sql}");
            for (found, expected) in found.zip(expected) {
                assert_eq!(text(found), expected(*row), "in row {row}: {sql}");
            }
        }
    };
    let whole: Vec<Box<dyn Fn(usize) -> Option<String> + '_>> = texts.iter().map(|texts| Box::new(move |row: usize| texts[row].clone()) as _).collect();
    let whole: Vec<&dyn Fn(usize) -> Option<String>> = whole.iter().map(|text| &**text).collect();
    let names: Vec<&str> = table.nested.iter().map(|column| &column.name[..]).collect();
    let all: Vec<usize> = (0..table.rows()).collect();
    let sql = format!("SELECT id, {} FROM t", names.join(", "));
    check_rows(&engine, &sql, &all, &whole);

    let mut fields = vec![];
    for column in &table.nested {
        for (names, node) in column.node.paths() {
            fields.push(Field { flat: format!("f{}", fields.len()), names, column, node });
        }
    }
    // Some rows that are far apart, and some neighbors.
    for _ in 0..4 {
        let mut ids: Vec<usize> = (0..1 + random.below(30)).map(|_| random.below(table.rows() + 1)).collect();
        let (start, most) = (random.below(table.rows() + 1), *random.pick(&[1, 100, 3000]));
        let end = start + random.below(most);
        let list: Vec<String> = ids.iter().map(|id| id.to_string()).collect();
        let condition = format!("id IN ({}) OR id BETWEEN {start} AND {end}", list.join(", "));
        ids.extend(start..=end);
        ids.sort();
        ids.dedup();
        ids.retain(|id| *id < table.rows());
        check_rows(&engine, &format!("{sql} WHERE {condition}"), &ids, &whole);
        let (one, other) = (random.pick(&fields), random.pick(&fields));
        let of = |field: &Field<'_>, row: usize| if field.is_missing(row) { None } else { field.node.text(row) };
        let (first, second) = (one.sql(&mut random), other.sql(&mut random));
        check_rows(&engine, &format!("SELECT id, {first}, {second} FROM t WHERE {condition}"), &ids, &[&|row| of(one, row), &|row| of(other, row)]);
        ids.retain(|row| other.is_missing(*row));
        check_rows(&engine, &format!("SELECT id, {first}, {second} IS NULL FROM t WHERE ({condition}) AND {second} IS NULL"), &ids, &[&|row| of(one, row), &|_| Some("true".into())]);
    }

    // The structs of a list as rows, and some of their fields.
    for field in &fields {
        let Node::Lists { lists, values } = field.node else { continue };
        let Node::Structs { fields: inner, .. } = &**values else { continue };
        let ((a, first), (b, second)) = (random.pick(inner), random.pick(inner));
        let list = |row: &usize| if field.is_missing(*row) { None } else { lists[*row].clone() };
        let entries = all.iter().flat_map(|row| list(row).into_iter().flatten().map(|entry| (*row, entry)));
        let part = |node: &Node, entry: usize| if values.is_null(entry) { None } else { node.text(entry) };
        let expected: Vec<Vec<Option<String>>> = entries.map(|(row, entry)| vec![Some(row.to_string()), part(first, entry), part(second, entry), Some(values.is_null(entry).to_string())]).collect();
        let path = field.sql(&mut random);
        let sql = format!("SELECT id, u.\"{a}\", u.\"{b}\", u IS NULL FROM t, unnest({path}) AS x(u)");
        let result = engine.query(&sql).unwrap_or_else(|error| panic!("{sql}: {error}"));
        let found: Vec<Vec<Option<String>>> = result.rows.iter().map(|row| row.map(text).collect()).collect();
        assert!(found == expected, "{sql}: {:?}", found.iter().zip(&expected).find(|(found, expected)| found != expected));
        let sql = format!("SELECT count(*), count(u), count(u.\"{a}\") FROM t, unnest({path}) AS x(u)");
        let count = |column: usize, of: &str| expected.iter().filter(|row| row[column].as_deref().is_some_and(|text| of.is_empty() || text == of)).count();
        let counts = [expected.len(), count(3, "false"), count(1, "")].map(|count| Some(count.to_string()));
        let result = engine.query(&sql).unwrap_or_else(|error| panic!("{sql}: {error}"));
        assert_eq!(result.rows.iter().next().unwrap().map(text).collect::<Vec<_>>(), counts, "{sql}");
        let nth = |row: usize, number: usize| list(&row).and_then(|mut list| list.nth(number)).and_then(|entry| part(first, entry));
        let last = |row: usize| list(&row).and_then(|list| list.last()).and_then(|entry| part(second, entry));
        let len = |row: usize| list(&row).map(|list| list.len().to_string());
        // The same with functions of the whole list.
        let written = |node: &Node, entries: Vec<usize>| {
            let values: Vec<String> = entries.into_iter().map(|entry| if values.is_null(entry) { "NULL".into() } else { node.text_within(entry, false) }).collect();
            format!("[{}]", values.join(", "))
        };
        let of_first = |row: usize| list(&row).map(|list| written(first, list.collect()));
        let of_second = |row: usize| list(&row).map(|list| written(second, list.filter(|entry| part(first, *entry).is_some()).collect()));
        let lambdas = format!("SELECT id, list_transform({path}, lambda x: x.\"{a}\"), [x.\"{b}\" for x in {path} if x.\"{a}\" IS NOT NULL] FROM t");
        check_rows(&engine, &lambdas, &all, &[&of_first, &of_second]);
        check_rows(&engine, &format!("SELECT id, len({path}), {path}[2].\"{a}\", {path}[-1].\"{b}\" FROM t"), &all, &[&len, &|row| nth(row, 1), &last]);
    }

    for field in &fields {
        let Node::Maps { maps, keys, values } = field.node else { continue };
        let map = |row: usize| if field.is_missing(row) { None } else { maps[row].clone() };
        // Of the first map or a later one, or one that no map has.
        let entry = random.below(keys.values.len() + 1);
        let number = keys.values.get(entry).copied().flatten();
        let key = match (keys.ty, number) {
            (Type::Text, Some(number)) => format!("'{}'", keys.texts[number as usize].replace('\'', "''")),
            (Type::Text, None) => "'none'".into(),
            (ty, number) => constant(number.unwrap_or(9999), ty),
        };
        let found = |row: usize| map(row)?.find(|entry| number.is_some() && keys.values[*entry] == number);
        let value = |row: usize| found(row).and_then(|entry| values.text(entry));
        let has = |row: usize| map(row).map(|_| found(row).is_some().to_string());
        let len = |row: usize| map(row).map(|map| map.len().to_string());
        let quoted = |entry: usize| Node::Values(TestColumn::new("", keys.ty, vec![keys.values[entry]], false)).text_within(0, false);
        let all_keys = |row: usize| map(row).map(|map| format!("[{}]", map.map(|entry| if keys.ty == Type::Text { quoted_text(&keys.texts[keys.values[entry].unwrap() as usize]) } else { quoted(entry) }).collect::<Vec<_>>().join(", ")));
        let all_values = |row: usize| map(row).map(|map| format!("[{}]", map.map(|entry| values.text_within(entry, false)).collect::<Vec<_>>().join(", ")));
        let path = field.sql(&mut random);
        let sql = format!("SELECT id, {path}[{key}], map_contains({path}, {key}), cardinality({path}), map_keys({path}), map_values({path}) FROM t");
        check_rows(&engine, &sql, &all, &[&value, &has, &len, &all_keys, &all_values]);
        let with_it: Vec<usize> = all.iter().copied().filter(|row| found(*row).is_some()).collect();
        check_rows(&engine, &format!("SELECT id, {path}[{key}] FROM t WHERE map_contains({path}, {key})"), &with_it, &[&value]);
    }

    // The same from a file that we've written.
    let copied = directory.0.join("copied.parquet");
    let options = format!("(ROW_GROUP_SIZE {}, COMPRESSION {}, PARQUET_VERSION {})", random.pick(&[100, 1000, 122_880]), random.pick(&["snappy", "none", "zstd"]), random.pick(&["v1", "v2"]));
    let copy = format!("COPY ({sql}) TO '{}' {options}", copied.display());
    engine.query(&copy).unwrap_or_else(|error| panic!("{copy}: {error}"));
    engine.add("c", engine.open(&[&copied]).unwrap());
    check_rows(&engine, &sql.replace("FROM t", "FROM c"), &all, &whole);
    // That starts another program.
    if seed.is_multiple_of(8) {
        check_with_pyarrow(&[&copied]);
    }

    // The same rows as in groups of the whole structs.
    for (column, texts) in table.nested.iter().zip(&texts) {
        let mut expected: HashMap<&Option<String>, usize> = HashMap::new();
        texts.iter().for_each(|text| *expected.entry(text).or_default() += 1);
        for sql in [format!("SELECT {0}, count(*) FROM t GROUP BY {0}", column.name), format!("SELECT {0}, count(*) FROM (SELECT {0}, id FROM t LIMIT 1000000) AS q GROUP BY ALL", column.name)] {
            let result = engine.query(&sql).unwrap_or_else(|error| panic!("{sql}: {error}"));
            let found: HashMap<Option<String>, Option<String>> = result.rows.iter().map(|mut row| (text(row.next().unwrap()), text(row.next().unwrap()))).collect();
            assert_eq!(found.len(), result.rows.len(), "some groups are the same: {sql}");
            assert!(found.len() == expected.len() && expected.iter().all(|(text, count)| found.get(*text) == Some(&Some(count.to_string()))), "{sql}: {found:?} instead of {expected:?}");
        }
    }

    // Those with a single value are also columns of a table in memory, unless that's a decimal with more than 18 digits.
    let values = |field: &Field<'_>| {
        let column = field.values()?;
        let value = |row: usize| if field.is_missing(row) { None } else { column.values[row] };
        let name = field.flat.clone();
        Some(if column.ty.is_text() {
            (name, MemoryColumn::text_as(column.ty, &all.iter().map(|row| value(*row).map(|number| column.texts[number as usize].clone().into_bytes())).collect::<Vec<_>>()))
        } else {
            (name, MemoryColumn::nullable(column.ty, &all.iter().map(|row| value(*row)).collect::<Vec<_>>()))
        })
    };
    let mut flat = vec![("id".to_string(), MemoryColumn::int64(&all.iter().map(|row| *row as i64).collect::<Vec<_>>()))];
    flat.extend(fields.iter().filter_map(values));
    engine.add("m", MemoryTable::new(flat));
    let single: Vec<&Field> = fields.iter().filter(|field| field.values().is_some()).collect();
    for _ in 0..if single.is_empty() { 0 } else { 12 } {
        let (one, other) = (*random.pick(&single), *random.pick(&single));
        let column = one.values().expect("the others are left out");
        let number = *random.pick(&[&[None], &column.values[..]].concat());
        let constant = match number {
            _ if column.ty.is_text() => format!("'{}'", number.map_or("", |number| &column.texts[number as usize]).replace('\'', "''")),
            number => constant(number.unwrap_or(0).max(-i64::MAX), column.ty),
        };
        let mut queries = vec![
            "SELECT id, {a} FROM t WHERE {b} IS NOT NULL AND id % 7 < 5".to_string(),
            "SELECT {a}, count(*), min(id) FROM t GROUP BY {a}".into(),
            "SELECT count(*), count({a}), count({b}), min({a}), max({b}) FROM t".into(),
            "SELECT id, {a} FROM t ORDER BY {a} DESC, id LIMIT 20".into(),
            "SELECT id, {a}, {b} FROM t ORDER BY {b} NULLS FIRST, id DESC LIMIT 20".into(),
            "SELECT id, count({b}) OVER (PARTITION BY {a}) FROM t".into(),
        ];
        if column.ty != Type::Json {
            queries.push(format!("SELECT id, {{b}} FROM t WHERE {{a}} = {constant}"));
            queries.push(format!("SELECT count(*), max({{b}}) FROM t WHERE {{a}} > {constant}"));
            queries.push(format!("SELECT id, {{a}} FROM t WHERE NOT {{a}} >= {constant}"));
        }
        let query = random.pick(&queries).clone();
        let in_memory = query.replace("FROM t", "FROM m").replace("{a}", &one.flat).replace("{b}", &other.flat);
        let query = query.replace("FROM t", random.pick(&["FROM t", "FROM c"])).replace("{a}", &one.sql(&mut random)).replace("{b}", &other.sql(&mut random));
        let expected = engine.query(&in_memory).unwrap_or_else(|error| panic!("{in_memory}: {error}"));
        if query.contains("GROUP BY") { check_any_order(&query, &engine.query(&query).unwrap_or_else(|error| panic!("{query}: {error}")), &cells(&expected)) } else { check(&query, engine.query(&query), &cells(&expected)) }
    }

    if !table.exotic && !table.nested.iter().any(|column| column.node.is_printed_differently()) {
        let files: Vec<String> = paths.iter().map(|path| format!("'{}'", path.display())).collect();
        let setup = format!("CREATE VIEW t AS SELECT * FROM read_parquet([{}], union_by_name = true, binary_as_string = true);\nCREATE VIEW c AS SELECT * FROM '{}';\n", files.join(", "), copied.display());
        let mut queries = vec![sql.replace("FROM t", "FROM c"), sql];
        for name in &names {
            queries.push(format!("SELECT id, {name} FROM t ORDER BY {name}, id LIMIT 30"));
            queries.push(format!("SELECT id, {name} FROM t ORDER BY {name} DESC, id LIMIT 30"));
            queries.push(format!("SELECT id, {name}::VARCHAR FROM t WHERE id % 50 = 3"));
        }
        for (query, theirs) in queries.iter().zip(results(&setup, &queries)) {
            check(query, engine.query(query), &theirs.unwrap_or_else(|error| panic!("{query}: {error}")));
        }
    }
}

#[test]
fn random_structs_in_files() {
    let seeds = random::seeds("STRUCT_SEED", "STRUCT_TABLES", 200);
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
