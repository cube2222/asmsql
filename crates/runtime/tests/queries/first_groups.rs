//! Groups with a `LIMIT`, where the rows of all others are skipped that come later by their keys. Every group in the result has to be complete, whatever is
//! skipped, and there have to be as many as asked for.

use crate::{common::*, memory::table, parquet_writer::{Contents, write}, random_files::InMemory};
use runtime::{Engine, GroupOptions, MemoryColumn, MemoryTable, Options, Storage, Type};
use std::{collections::HashSet, sync::Arc};

struct Query {
    /// Without what comes after the groups, and how many of the first items are keys.
    groups: String,
    keys: usize,
    /// The order, if there's one, and the positions of these items in the result.
    order: String,
    by: Vec<usize>,
    /// Whether that leaves no doubt about any two groups.
    is_complete: bool,
}

const JOINED: &str = "t JOIN u ON u.key = t.id % 97";
const TWICE: &str = "(SELECT * FROM t UNION ALL SELECT * FROM t WHERE id % 3 = 1) AS t";

fn random_query(columns: &[TestColumn], random: &mut Random) -> Query {
    let from = *random.pick(&["t", "t", "t", "t", JOINED, TWICE]);
    let column = |random: &mut Random| random.pick(columns).name.clone();
    let integers: Vec<&TestColumn> = columns.iter().filter(|column| column.ty == Type::Int32).collect();
    let mut keys: Vec<String> = vec![];
    for _ in 0..1 + random.below(3) {
        let key = match random.below(12) {
            0 => "id % 700".into(),
            1 => "id".into(),
            2 => format!("{}::BIGINT // 7", random.pick(&integers).name),
            3 => format!("coalesce({}::BIGINT, 5)", random.pick(&integers).name),
            4 => format!("{} IS NULL", column(random)),
            5 if from == JOINED => (*random.pick(&["u.value", "u.key"])).into(),
            _ => column(random),
        };
        if !keys.contains(&key) {
            keys.push(key);
        }
    }
    let (small, other) = (random.pick(&integers).name.clone(), column(random));
    let aggregates: Vec<String> = [
        "count(*)".to_string(), format!("count({other})"), format!("sum({small}::BIGINT)"), format!("min({other})"), format!("max({other})"), format!("count(DISTINCT {small})"),
        format!("median({small})"), "string_agg(id, ',' ORDER BY id)".into(), "min(id)".into(), "arg_max(id, id)".into(),
    ].into_iter().filter(|_| random.below(3) == 0).collect();
    let filter = random.pick(&["", "", "", " WHERE t.id % 5 <> 1", " WHERE t.id > 40", " WHERE length(text) > 3"]);
    let filter = filter.replace("text", &columns.iter().find(|column| column.ty == Type::Text).expect("there's one").name);
    let items: Vec<&str> = keys.iter().chain(&aggregates).map(String::as_str).collect();
    let numbers: Vec<String> = (1..=keys.len()).map(|number| number.to_string()).collect();
    let groups = format!("SELECT {} FROM {from}{filter} GROUP BY {}", items.join(", "), numbers.join(", "));

    let mut by: Vec<usize> = (0..keys.len()).collect();
    for at in (1..by.len()).rev() {
        by.swap(at, random.below(at + 1));
    }
    let is_complete = random.below(2) == 0;
    if !is_complete {
        // Something else can come after the first keys, or nothing at all.
        by.truncate(random.below(keys.len() + 1));
        let is_number = |item: &&usize| items[**item].starts_with("count") || items[**item].starts_with("sum");
        by.extend((keys.len()..items.len()).collect::<Vec<_>>().iter().find(is_number).filter(|_| !by.is_empty()));
    }
    let direction = |random: &mut Random| format!("{}{}", random.pick(&["", " DESC"]), random.pick(&[" NULLS LAST", " NULLS LAST", " NULLS FIRST"]));
    let order: Vec<String> = by.iter().map(|item| format!("{}{}", item + 1, direction(random))).collect();
    Query { groups, keys: keys.len(), order: if order.is_empty() { String::new() } else { format!(" ORDER BY {}", order.join(", ")) }, by, is_complete }
}

/// As text, by item. Which zero stands for a group with both of them is up to chance.
fn values(engine: &Engine, sql: &str) -> Vec<Vec<String>> {
    let result = engine.query(sql).unwrap_or_else(|error| panic!("{sql}: {error}"));
    result.rows.iter().map(|row| row.map(|value| format!("{value:?}").replace("(-0.0)", "(0.0)")).collect()).collect()
}

/// Keys of all types, with nulls first or last, in both directions, and in tables from memory and from files with small row groups.
#[test]
fn random_groups() {
    let mut compared = 0;
    for seed in random::seeds("FIRST_SEED", "FIRST_TABLES", 8) {
        let mut random = Random(seed ^ 77);
        let rows = *random.pick(&[3, 300, 3000, 9000, 20_000]);
        // The files that we write have no floats.
        let is_in_memory = seed % 2 == 0;
        let mut columns: Vec<TestColumn> = columns(rows, seed).into_iter().filter(|column| is_in_memory || !column.ty.is_float()).collect();
        // A few of them are enough for a table.
        while columns.len() > 14 {
            columns.swap_remove(random.below(columns.len()));
        }
        let integers = |many: i64| (0..rows as i64).map(|row| Some(row * 7919 % many)).collect();
        columns.push(TestColumn::new("few", Type::Int32, integers(9), false));
        columns.push(TestColumn { texts: vec!["".into(), "a text".into(), "a text that's longer".into()], ..TestColumn::new("words", Type::Text, integers(3), false) });
        columns.push(TestColumn::new("id", Type::Int64, (0..rows as i64).map(Some).collect(), false));
        let other = || MemoryTable::new(vec![("key".into(), MemoryColumn::int64(&(0..90).collect::<Vec<_>>())), ("value".into(), MemoryColumn::int64(&(0..90).map(|key| key % 13).collect::<Vec<_>>()))]);
        let mut ends: Vec<usize> = (0..random.below(3)).map(|_| random.below(rows + 1)).chain([0, rows]).collect();
        ends.sort();
        let files: Vec<Arc<Vec<u8>>> = ends.windows(2).map(|ends| Arc::new(write(&columns, ends[0]..ends[1], Contents::Same, &mut random).bytes)).collect();
        let mut engines = all_grouping_engines();
        for (_, engine) in &mut engines {
            if is_in_memory {
                engine.add("t", table(&columns));
            } else {
                let files = engine.open_storage("parquet", &[], files.iter().map(|file| Arc::new(InMemory(file.clone())) as Arc<dyn Storage>).collect()).unwrap();
                engine.add("t", files);
            }
            engine.add("u", other());
        }

        let queries: Vec<Query> = (0..40).map(|_| random_query(&columns, &mut random)).collect();
        let limits: Vec<(usize, usize)> = queries.iter().map(|_| (*random.pick(&[1, 2, 10, 10, 100, 5000]), *random.pick(&[0, 0, 0, 1, 20]))).collect();
        let all: Vec<Vec<Vec<String>>> = queries.iter().map(|query| values(&engines[0].1, &format!("{}{}", query.groups, query.order))).collect();
        for ((query, (limit, offset)), all) in queries.iter().zip(limits).zip(&all) {
            let sql = format!("{}{} LIMIT {limit} OFFSET {offset}", query.groups, query.order);
            let known: HashSet<&Vec<String>> = all.iter().collect();
            let expected = &all[offset.min(all.len())..(offset + limit).min(all.len())];
            for (name, engine) in &engines {
                let ours = values(engine, &sql);
                let named = format!("{name}, seed {seed}: {sql}");
                assert_eq!(ours.len(), expected.len(), "{named}: the number of rows");
                for (row, expected) in ours.iter().zip(expected) {
                    let group = || all.iter().find(|other| other[..query.keys] == row[..query.keys]);
                    assert!(known.contains(row), "{named}: {row:?}\ninstead of {:?}", group());
                    let by = |row: &[String]| query.by.iter().map(|item| row[*item].clone()).collect::<Vec<_>>();
                    assert_eq!(by(row), by(expected), "{named}: the order");
                }
                assert_eq!(ours.iter().collect::<HashSet<_>>().len(), ours.len(), "{named}: every group comes once");
                compared += 1;
            }
        }

        // With all keys in the order, the result is the same in DuckDB.
        let directory = Directory::new(&format!("first-groups-{seed}"));
        let setup = create_table(&columns, &directory.0) + "CREATE TABLE u AS SELECT range AS key, range % 13 AS value FROM range(90);\n";
        let complete: Vec<String> = queries.iter().filter(|query| query.is_complete).map(|query| format!("{}{} LIMIT 10 OFFSET 2", query.groups, query.order)).collect();
        for (sql, expected) in complete.iter().zip(expected(&setup, &complete)) {
            engines.iter().take(3).for_each(|(name, engine)| check(&format!("{name}, seed {seed}: {sql}"), engine.query(sql), &expected));
        }
    }
    println!("compared {compared} results");
}

/// How many of the row groups of a table are read, going by what the record says.
fn row_groups_read(engine: &Engine, sql: &str) -> Option<usize> {
    let result = engine.query(sql).unwrap_or_else(|error| panic!("{sql}: {error}"));
    skipped(&result).into_iter().find(|(_, of, by)| (*of, *by) == (50, "LIMIT")).map(|(count, of, _)| of - count)
}

/// In a table that's sorted by day, only a few row groups are needed for the last days. That's what all of this is for.
#[test]
fn sorted_tables_are_not_read_to_the_end() {
    let directory = Directory::new("first-groups-of-a-sorted-table");
    let path = directory.0.join("t.parquet");
    // Each of the 50 row groups has about four days.
    let rows = "SELECT DATE '2024-01-01' + (range // 500)::INTEGER AS day, range AS id, range % 7 AS shop, 'shop ' || (range % 7) AS name FROM range(50 * 2048)";
    duckdb(&format!("COPY ({rows}) TO '{}' (FORMAT parquet, ROW_GROUP_SIZE 2048);\n", path.display()));
    let mut engine = make_engine(Options { threads: 1, record: true, groups: GroupOptions { look_at_slots: 0, ..Default::default() }, ..Options::default() });
    engine.add("t", engine.open(&[&path]).unwrap());
    let setup = format!("CREATE VIEW t AS SELECT * FROM read_parquet('{}');\n", path.display());
    for (sql, order, most) in [
        ("SELECT day, count(*), sum(id) FROM t GROUP BY day ORDER BY day DESC LIMIT 7", "", 12),
        ("SELECT day, count(*), sum(id) FROM t GROUP BY day ORDER BY day LIMIT 1", "", 8),
        ("SELECT day, shop, count(*) FROM t GROUP BY day, shop ORDER BY day, count(*) DESC, shop LIMIT 10", "", 8),
        ("SELECT date_trunc('month', day) AS month, count(DISTINCT shop) FROM t GROUP BY month ORDER BY month DESC LIMIT 1", "", 50),
        ("SELECT day, count(DISTINCT shop), median(id) FROM t WHERE shop <> 3 GROUP BY day ORDER BY day LIMIT 5 OFFSET 2", "", 12),
        ("SELECT t.day, u.id, count(*) FROM t JOIN (SELECT DISTINCT shop AS id FROM t) AS u ON u.id = t.shop GROUP BY t.day, u.id ORDER BY t.day DESC, u.id LIMIT 10", "", 12),
        // Any groups are right, so it takes the first ones.
        ("SELECT day, name, count(*) FROM t GROUP BY day, name LIMIT 10", " ORDER BY day, name", 8),
        ("SELECT name, day, count(*) FROM t GROUP BY name, day LIMIT 10", " ORDER BY day, name", 8),
    ] {
        let read = row_groups_read(&engine, sql);
        println!("{sql}: {read:?}");
        assert!(read.unwrap_or(50) <= most, "{sql} read {read:?} row groups");
        let expected = expected(&setup, &[sql.replace(" LIMIT", &format!("{order} LIMIT"))]);
        check(sql, engine.query(sql), &expected[0]);
    }
    // Here, all of the groups matter.
    for sql in [
        "SELECT day, count(*) FROM t GROUP BY day HAVING count(*) > 5 ORDER BY day LIMIT 7",
        "SELECT day, count(*) FROM t GROUP BY ROLLUP (day) ORDER BY day LIMIT 7",
        "SELECT day, count(*) FROM t GROUP BY day ORDER BY count(*), day LIMIT 7",
        "SELECT count(*) FROM (SELECT day, count(*) FROM t GROUP BY day)",
        "SELECT day, count(*), row_number() OVER (ORDER BY day) FROM t GROUP BY day ORDER BY day LIMIT 7",
        "SELECT DISTINCT day, count(*) FROM t GROUP BY day, shop ORDER BY day LIMIT 7",
        "SELECT day, unnest(array_agg(id) FILTER (WHERE id % 5000 = 1)) AS id FROM t GROUP BY day ORDER BY day LIMIT 7",
    ] {
        assert_eq!(row_groups_read(&engine, sql), None, "{sql}");
        check(sql, engine.query(sql), &expected(&setup, &[sql.to_string()])[0]);
    }
}

/// If rows of a group are skipped, a calculation with the others may fail, although it wouldn't with all of them. The query must not fail because of that.
#[test]
fn incomplete_groups_do_not_fail() {
    // The first rows are those of the last group, and the last one of these is needed. In between, there are enough other groups to skip that one.
    let key = |row: i64| if row < 2 || row == 99_999 { 1000 } else { row % 1000 };
    let last = |values: [i64; 3]| move |row: i64| match row { 0 | 1 => values[row as usize], 99_999 => values[2], _ => 1 };
    let columns: [(&str, &dyn Fn(i64) -> i64); 4] = [("k", &key), ("large", &last([i64::MAX, 1, -1])), ("zero", &last([5, -5, 1])), ("few", &|row| row % 100)];
    let columns = || columns.iter().map(|(name, value)| (name.to_string(), MemoryColumn::int64(&(0..100_000).map(value).collect::<Vec<_>>()))).collect();
    for threads in [1, 4] {
        let mut engine = make_engine(Options { threads, groups: GroupOptions { look_at_slots: 0, ..Default::default() }, ..Options::default() });
        engine.add("t", MemoryTable::new(columns()));
        let all = values(&engine, "SELECT k, sum(large), 100 // sum(zero), upper(sum(zero)::TEXT || 'x'), count(DISTINCT few) FROM t GROUP BY k ORDER BY k");
        assert_eq!(all.len(), 1001);
        for select in ["sum(large)", "100 // sum(zero)", "upper((100 // sum(zero))::TEXT || 'x')", "sum(large), count(DISTINCT few)", "sum(large), median(few)", "100 // sum(DISTINCT zero)"] {
            for end in ["ORDER BY k LIMIT 3", "ORDER BY k, 2 DESC LIMIT 3 OFFSET 2", "LIMIT 3"] {
                let sql = format!("SELECT k, {select} FROM t GROUP BY k {end}");
                assert_eq!(values(&engine, &sql).len(), 3, "{sql}");
            }
        }
    }
}

/// Types that the random tables don't have, and special values. `HAVING` turns all of this off.
#[test]
fn keys_of_rare_types() {
    let engine = make_engine(Options { threads: 2, groups: GroupOptions { look_at_slots: 0, ..Default::default() }, ..Options::default() });
    for key in [
        "INTERVAL '1 hour' * n", "INTERVAL '1 month' * (n % 7) + INTERVAL '10 days' * n", "TIME '00:00:00' + INTERVAL '7 seconds' * n", "[n % 11, n]", "[n::TEXT]", "('{\"a\": ' || n || '}')::JSON",
        "CASE WHEN n % 3 = 0 THEN 'NaN' WHEN n % 3 = 1 THEN '-Infinity' ELSE '-0' END::DOUBLE", "CASE WHEN n % 5 = 0 THEN 'NaN'::DOUBLE WHEN n % 5 = 1 THEN NULL ELSE n - 500.5 END",
        "(n - 500)::DECIMAL(18, 3) / 7", "((n - 500) / 8)::DECIMAL(12, 2)", "n % 2 = 0", "CASE WHEN n > 990 THEN n END", "TIMESTAMP '2024-01-01' + INTERVAL '1 hour' * n", "NULL::INTEGER", "7",
    ] {
        for order in ["", " DESC", " NULLS FIRST", " DESC NULLS FIRST"] {
            let groups = format!("SELECT {key} AS k, count(*) AS rows, sum(i) AS total FROM (SELECT range AS i, range * 7919 % 1000 AS n FROM range(60000)) GROUP BY 1");
            for limit in [1, 2, 10, 300] {
                let of = |having: &str| values(&engine, &format!("{groups}{having} ORDER BY 1{order} LIMIT {limit}"));
                assert_eq!(of(""), of(" HAVING count(*) > 0"), "{key}{order}, {limit} groups");
            }
        }
    }
}

/// The order can be by anything that's calculated from the keys, and these can be calculated themselves. Some functions of text only work for whole batches of rows.
#[test]
fn orders_by_calculated_texts() {
    let rows = 20_000;
    let texts = (0..400).map(|n| ["Same start ", "sAmE sTaRt of all ", "", "ä", "A"][n % 5].to_string() + &(n * 77 % 400 / 5).to_string()).collect();
    let numbers = |values: &dyn Fn(i64) -> Option<i64>| (0..rows).map(values).collect::<Vec<_>>();
    let columns = [
        TestColumn { texts, ..TestColumn::new("s", Type::Text, numbers(&|row| (row % 11 > 0).then_some(row * 7919 % 400)), true) },
        TestColumn::new("n", Type::Int64, numbers(&|row| Some(row * 31 % 1000)), false),
    ];
    let mut engine = make_engine(Options { threads: 2, groups: GroupOptions { look_at_slots: 0, ..Default::default() }, ..Options::default() });
    engine.add("t", table(&columns));
    let orders = [
        "upper(substring(s, 1, 3)) DESC, s, n", "lpad(s, 5, '*'), s, n", "length(s) DESC, s, n", "s || 'x', n", "s LIKE '%7%', s, n", "coalesce(s, 'b'), n", "upper(s) NULLS FIRST, s, n", "-n, s", "n // 10, s, n",
        "CASE WHEN n > 500 THEN s END, n, s", "substring(s, 2, 9), s, n", "reverse(s) DESC, n",
    ];
    for keys in ["s, n", "upper(s) AS s, n", "substring(s, 1, 4) AS s, n", "s || '!' AS s, n % 13 AS n", "s, length(s) AS n"] {
        for order in orders {
            let of = |having: &str| {
                let groups = keys.replace(" AS s", "").replace(" AS n", "");
                values(&engine, &format!("SELECT * FROM (SELECT {keys}, count(*) AS rows, sum(n) AS total FROM t GROUP BY {groups}{having}) ORDER BY {order} LIMIT 15"))
            };
            assert_eq!(of(""), of(" HAVING count(*) > 0"), "{keys} by {order}");
        }
    }
}

/// `count(DISTINCT x)` groups by the key and `x` first, so ten of these parts can all belong to the same group.
#[test]
fn parts_of_groups_do_not_count_as_groups() {
    let (rows, keys) = (30_000i64, |row: i64| if row < 20_000 { 5 } else { row % 4 });
    let mut engine = make_engine(Options { threads: 1, groups: GroupOptions { look_at_slots: 0, ..Default::default() }, ..Options::default() });
    let column = |value: &dyn Fn(i64) -> i64| MemoryColumn::int64(&(0..rows).map(value).collect::<Vec<_>>());
    engine.add("t", MemoryTable::new(vec![("k".into(), column(&keys)), ("x".into(), column(&|row| row % 1000))]));
    let of = |sql: &str| values(&engine, sql).into_iter().map(|row| row.join(" ")).collect::<Vec<_>>();
    let found = of("SELECT k, count(DISTINCT x), count(*) FROM t GROUP BY k ORDER BY k LIMIT 3");
    assert_eq!(found, of("SELECT k, count(DISTINCT x), count(*) FROM t WHERE k < 3 GROUP BY k ORDER BY k"));
}
