//! `string_agg`: with any order, with each text only once, and within all kinds of queries.

use crate::{common::*, memory::table, subqueries::{compare_fixed, compare_rewritten}};
use runtime::{Engine, Error, GroupOptions, MemoryColumn, MemoryTable, MergeEarly, Options, Strategy, Type};
use std::collections::BTreeMap;

/// The rows of a table that has texts of one kind.
struct Rows {
    keys: Vec<Option<i64>>,
    /// Another key, which also is for sorting.
    places: Vec<Option<i64>>,
    texts: Vec<Option<String>>,
    /// The rows of each key.
    of_key: BTreeMap<Option<i64>, Vec<usize>>,
}

impl Rows {
    /// Texts can be empty, short ones that fit into 12 bytes, longer ones, or now and then very long. In some columns, most of them come more than once.
    fn new(rows: usize, groups: usize, random: &mut Random) -> Rows {
        let nulls = *random.pick(&[0, 0, 30, 95]);
        let is_skewed = random.below(4) == 0;
        let key = |random: &mut Random| if is_skewed && random.below(3) > 0 { 0 } else { random.below(groups) as i64 };
        let keys: Vec<Option<i64>> = (0..rows).map(|_| Some(key(random)).filter(|key| *key != 2)).collect();
        let places = (0..rows).map(|_| Some(random.below(20) as i64 - 10).filter(|place| *place != 3)).collect();
        let different = *random.pick(&[1, 5, 300, usize::MAX]);
        let longest = *random.pick(&[1, 12, 40, 40, 2000]);
        let text = |random: &mut Random| {
            let mut own = Random(random.below(different) as u64);
            let len = if longest == 2000 && own.below(20) > 0 { own.below(16) } else { own.below(longest + 1) };
            (0..len).map(|_| *own.pick(&["a", "b", "ß", ",", " "])).collect::<String>()
        };
        let texts = (0..rows).map(|_| Some(text(random)).filter(|_| random.below(100) >= nulls)).collect();
        let mut of_key: BTreeMap<Option<i64>, Vec<usize>> = BTreeMap::new();
        keys.iter().enumerate().for_each(|(row, key)| of_key.entry(*key).or_default().push(row));
        Rows { keys, places, texts, of_key }
    }

    fn table(&self) -> MemoryTable {
        // As text that doesn't fit into 12 bytes either.
        let names: Vec<Option<String>> = self.keys.iter().map(|key| key.map(|key| format!("the key with number {key}"))).collect();
        MemoryTable::new(vec![
            ("k".into(), MemoryColumn::nullable(Type::Int64, &self.keys)), ("t".into(), MemoryColumn::text(&names)), ("p".into(), MemoryColumn::nullable(Type::Int32, &self.places)),
            ("s".into(), MemoryColumn::text(&self.texts)),
        ])
    }

    /// The simple way: all rows with a key, or all of them.
    fn expected(&self, key: Option<Option<i64>>, call: &Call) -> Option<String> {
        let mut rows: Vec<usize> = key.map_or_else(|| (0..self.keys.len()).collect(), |key| self.of_key[&key].clone());
        rows.retain(|row| self.texts[*row].is_some() && (!call.is_filtered || self.places[*row].is_some_and(|place| place > 0)));
        let text = |row: usize| self.texts[row].as_ref().unwrap();
        let place = |row: usize| (self.places[row].is_none(), self.places[row]);
        // Sorting keeps the order of the table otherwise.
        match call.order {
            "" => {}
            " ORDER BY p" => rows.sort_by_key(|row| place(*row)),
            " ORDER BY p DESC NULLS FIRST, s" => rows.sort_by(|a, b| place(*b).cmp(&place(*a)).then(text(*a).cmp(text(*b)))),
            " ORDER BY s" => rows.sort_by_key(|row| text(*row)),
            " ORDER BY s DESC" => rows.sort_by(|a, b| text(*b).cmp(text(*a))),
            " ORDER BY length(s), 1" => rows.sort_by_key(|row| text(*row).chars().count()),
            _ => unreachable!("{}", call.order),
        }
        let mut seen = std::collections::HashSet::new();
        let texts: Vec<&str> = rows.into_iter().map(|row| &text(row)[..]).filter(|text| !call.is_distinct || seen.insert(*text)).collect();
        (!texts.is_empty()).then(|| texts.join(call.separator))
    }
}

struct Call {
    is_distinct: bool,
    separator: &'static str,
    order: &'static str,
    is_filtered: bool,
}

impl Call {
    fn new(random: &mut Random) -> Call {
        let is_distinct = random.below(2) == 0;
        let (of_text, others) = (["", "", " ORDER BY s", " ORDER BY s DESC", " ORDER BY length(s), 1"], [" ORDER BY p", " ORDER BY p DESC NULLS FIRST, s"]);
        let order = if is_distinct || random.below(2) == 0 { *random.pick(&of_text) } else { *random.pick(&others) };
        Call { is_distinct, separator: random.pick(&[", ", "", ",", "a separator that's longer than others"]), order, is_filtered: random.below(4) == 0 }
    }

    fn sql(&self) -> String {
        let Call { is_distinct, separator, order, is_filtered } = self;
        let filter = if *is_filtered { " FILTER (WHERE p > 0)" } else { "" };
        format!("string_agg({}s, '{}'{order}){filter}", if *is_distinct { "DISTINCT " } else { "" }, separator.replace('\'', "''"))
    }
}

/// Few and many groups, one that has most of the rows, and several calls at once.
#[test]
fn random_groups() {
    let mut random = Random(31);
    for (rows, groups) in [(0, 1), (1, 1), (2, 1), (9, 3), (3000, 1), (3000, 700), (3000, 7), (40_000, 1), (40_000, 7), (40_000, 15_000)] {
        for _ in 0..2 {
            let data = Rows::new(rows, groups, &mut random);
            let mut all_keys: BTreeMap<Option<i64>, usize> = BTreeMap::new();
            data.keys.iter().for_each(|key| *all_keys.entry(*key).or_default() += 1);
            for (engine_name, mut engine) in grouping_engines().into_iter().chain(sorting_engines()) {
                engine.add("t", data.table());
                let query = |sql: &str| {
                    let result = engine.query(sql).unwrap_or_else(|error| panic!("{sql}: {error}"));
                    result.rows.iter().map(|row| row.map(|value| value.map(|value| value.to_string())).collect::<Vec<_>>()).collect::<Vec<_>>()
                };
                for _ in 0..4 {
                    let calls: Vec<Call> = (0..1 + random.below(3)).map(|_| Call::new(&mut random)).collect();
                    let list = calls.iter().map(Call::sql).collect::<Vec<_>>().join(", ");
                    // These can need rows without a text as well.
                    let others = random.pick(&["", ", count(*)", ", count(*), count(DISTINCT s), max(s)", ", count(*), median(p), sum(p)"]);
                    let context = format!("{engine_name}, {rows} rows, {groups} groups: {list}{others}");
                    let of = |key: Option<Option<i64>>| calls.iter().map(|call| data.expected(key, call)).collect::<Vec<_>>();
                    let total = query(&format!("SELECT {list}{others} FROM t"));
                    assert!(total.len() == 1 && total[0][..calls.len()] == of(None), "{context}: {total:?}");
                    let key = random.pick(&["k", "t"]);
                    let result = query(&format!("SELECT max(k), {list}{others} FROM t GROUP BY {key}"));
                    assert_eq!(result.len(), all_keys.len(), "{context}");
                    for row in result {
                        let key = row[0].as_ref().map(|key| key.parse().unwrap());
                        let expected = of(Some(key));
                        assert!(row[1..=calls.len()] == expected, "{context}, group {key:?}: {row:?} instead of {expected:?}");
                        if !others.is_empty() {
                            assert_eq!(row[1 + calls.len()], Some(all_keys[&key].to_string()), "{context}");
                        }
                    }
                }
            }
        }
    }
}

/// The tables have few rows, but whatever can be around it. The number of a row says where it is in its table.
#[test]
fn within_others() {
    compare_fixed("string-agg", &[
        "SELECT string_agg(s, ', ') FROM a",
        "SELECT k, string_agg(s, ', ') FROM a GROUP BY k",
        "SELECT k, string_agg(s, ', ' ORDER BY x DESC, id) FROM a GROUP BY k",
        "SELECT k, string_agg(s, ', ' ORDER BY y, money NULLS FIRST, id DESC) AS all_of_them, count(*) FROM a GROUP BY k ORDER BY all_of_them DESC NULLS FIRST, k LIMIT 3",
        "SELECT k, string_agg(DISTINCT s, ', ' ORDER BY s) FROM a GROUP BY k",
        "SELECT k, string_agg(DISTINCT s, ', ' ORDER BY s DESC NULLS LAST), string_agg(s, '-') FILTER (WHERE x > 5) FROM a GROUP BY k",
        // Of other types, and of something that's calculated.
        "SELECT k, string_agg(x, '+'), string_agg(money, ' ' ORDER BY money DESC, id), string_agg(day, ','), string_agg(x > 5, ',') FROM a GROUP BY k",
        "SELECT k, string_agg(DISTINCT x, '+' ORDER BY x), string_agg(DISTINCT m, '+' ORDER BY m DESC) FROM a GROUP BY k",
        "SELECT m, string_agg(upper(s) || id, '; ') FROM a GROUP BY m",
        "SELECT s, string_agg(s || 'x', ',') FROM a GROUP BY s",
        "SELECT s, string_agg(s, ','), string_agg(DISTINCT s, ',') FROM a GROUP BY s",
        "SELECT s, string_agg(id, 'x') FROM (SELECT 'y' AS s, id FROM a) AS t GROUP BY s",
        "SELECT x // 7, day, string_agg(s, ', ') FROM a GROUP BY x // 7, day",
        // What's around it.
        "SELECT length(string_agg(s, ', ')), upper(string_agg(s, '')) || '!' FROM a",
        "SELECT k FROM a GROUP BY k HAVING string_agg(s, ',') LIKE '%one%'",
        "SELECT string_agg(s, ',') FROM a WHERE x > 1000",
        "SELECT k, string_agg(s, ',') FROM a WHERE x > 1000 GROUP BY k",
        "SELECT string_agg(all_of_them, '|' ORDER BY k) FROM (SELECT k, string_agg(s, ',') AS all_of_them FROM a GROUP BY k) AS t",
        "SELECT all_of_them, count(*), max(k) FROM (SELECT k, string_agg(s, ',') AS all_of_them FROM a GROUP BY k) AS t GROUP BY all_of_them",
        "SELECT count(*), sum(length(all_of_them)), max(all_of_them) FROM (SELECT k, string_agg(s, ', ') AS all_of_them FROM a GROUP BY k) AS t",
        "SELECT string_agg(n, ',' ORDER BY k) FROM (SELECT k, count(*) AS n FROM a GROUP BY k) AS t",
        "SELECT string_agg(s, ',' ORDER BY id), string_agg(DISTINCT s, ',' ORDER BY s), median(x), count(DISTINCT x), count(DISTINCT s), min(s), sum(y), count(*) FROM a",
        "SELECT string_agg(s, ',') FROM (SELECT s FROM a ORDER BY y, id LIMIT 7) AS t",
        // With several tables.
        "SELECT a.k, string_agg(b.s, ',' ORDER BY b.id, a.id) FROM a JOIN b USING (k) GROUP BY a.k",
        "SELECT a.id, string_agg(b.s, ',' ORDER BY b.x, b.id) FROM a LEFT JOIN b ON a.k = b.k AND b.x > 5 GROUP BY a.id",
        "SELECT a.k, string_agg(DISTINCT b.s, ',' ORDER BY b.s), string_agg(DISTINCT a.s, ',' ORDER BY a.s) FROM a, b WHERE a.k = b.k GROUP BY a.k",
        "SELECT k, string_agg(s, ',' ORDER BY s, id) FROM (SELECT k, s, id FROM a UNION ALL SELECT k, s, id FROM b) AS t GROUP BY k",
        "SELECT string_agg(s, ',') FROM (SELECT * FROM a UNION ALL SELECT * FROM b UNION ALL SELECT * FROM c) AS t",
        // Subqueries.
        "SELECT id, (SELECT string_agg(b.s, ',' ORDER BY b.id) FROM b WHERE b.k = a.k) FROM a",
        "SELECT id, (SELECT string_agg(b.s, ',' ORDER BY b.id) FROM b WHERE b.x < a.x) FROM a",
        "SELECT id, (SELECT string_agg(DISTINCT b.s, ',' ORDER BY b.s DESC) FROM b WHERE b.k = a.k AND b.m = a.m) FROM a",
        "SELECT a.id, t.all_of_them FROM a, LATERAL (SELECT string_agg(s, '/' ORDER BY id DESC) AS all_of_them FROM b WHERE b.k = a.k) AS t",
        "SELECT id FROM a WHERE (SELECT string_agg(b.s, ',') FROM b WHERE b.k = a.k) IS NULL",
        "SELECT k, string_agg((SELECT max(b.s) FROM b WHERE b.k = a.k), ',') FROM a GROUP BY k",
        "WITH t AS (SELECT k, string_agg(s, ',') AS all_of_them FROM a GROUP BY k) SELECT p.k, q.all_of_them FROM t AS p JOIN t AS q ON p.all_of_them = q.all_of_them",
        // Several sets of groups.
        "SELECT k, m, string_agg(DISTINCT s, ',' ORDER BY s), count(DISTINCT s), sum(x) FROM a GROUP BY CUBE (k, m)",
        "SELECT k, m, string_agg(s, ',' ORDER BY x, id), median(x), string_agg(x, ',' ORDER BY s, id) FROM a GROUP BY GROUPING SETS ((k), (m), ())",
        // For each row of a partition.
        "SELECT id, string_agg(s, ',') OVER (PARTITION BY k) FROM a",
        "SELECT id, string_agg(DISTINCT s, ',' ORDER BY s) OVER (PARTITION BY k), count(*) OVER (PARTITION BY k) FROM a",
        "SELECT id, string_agg(s, ',') OVER () FROM a",
        "SELECT id, string_agg(string_agg(s, ','), '/' ORDER BY id) OVER () FROM a GROUP BY id",
    ]);
}

/// Without an order, texts come in the order of the table, and with `DISTINCT` where they first come. DuckDB has any order for these queries, so it gets others.
#[test]
fn in_the_order_of_the_table() {
    compare_rewritten("string-agg-distinct", &[
        ("SELECT k, m, string_agg(s, ',') FROM a GROUP BY ROLLUP (k, m)", "SELECT k, m, string_agg(s, ',' ORDER BY id) FROM a GROUP BY ROLLUP (k, m)"),
        ("SELECT string_agg(DISTINCT s, ', ') FROM a", "SELECT string_agg(s, ', ' ORDER BY n) FROM (SELECT s, min(id) AS n FROM a GROUP BY s)"),
        ("SELECT k, string_agg(DISTINCT s, ', ') FROM a GROUP BY k", "SELECT k, string_agg(s, ', ' ORDER BY n) FROM (SELECT k, s, min(id) AS n FROM a GROUP BY k, s) GROUP BY k"),
        (
            "SELECT k, string_agg(DISTINCT x, ','), count(*) FROM a WHERE m > 1 GROUP BY k",
            "SELECT k, string_agg(x, ',' ORDER BY n), sum(c)::BIGINT FROM (SELECT k, x, min(id) AS n, count(*) AS c FROM a WHERE m > 1 GROUP BY k, x) GROUP BY k",
        ),
        (
            "SELECT k, string_agg(DISTINCT s, ',') FILTER (WHERE x > 5), string_agg(DISTINCT upper(s), ',' ORDER BY length(upper(s))) FROM a GROUP BY k",
            "SELECT t.k, p, q FROM (SELECT DISTINCT k FROM a) AS t
             LEFT JOIN (SELECT k, string_agg(s, ',' ORDER BY n) AS p FROM (SELECT k, s, min(id) AS n FROM a WHERE x > 5 GROUP BY k, s) GROUP BY k) AS u ON t.k IS NOT DISTINCT FROM u.k
             LEFT JOIN (SELECT k, string_agg(s, ',' ORDER BY length(s), n) AS q FROM (SELECT k, upper(s) AS s, min(id) AS n FROM a GROUP BY k, 2) GROUP BY k) AS v ON t.k IS NOT DISTINCT FROM v.k",
        ),
        (
            "SELECT k, m, string_agg(DISTINCT s, ',') FROM a GROUP BY ROLLUP (k, m)",
            "SELECT k, m, string_agg(s, ',' ORDER BY n) FROM (SELECT k, m, s, grouping(k, m) AS g, min(id) AS n FROM a GROUP BY GROUPING SETS ((k, m, s), (k, s), (s))) GROUP BY k, m, g
             UNION ALL SELECT NULL, NULL, NULL WHERE NOT EXISTS (SELECT * FROM a)",
        ),
        (
            "SELECT id, string_agg(DISTINCT s, ',') OVER (PARTITION BY m) FROM a",
            "SELECT id, p FROM a LEFT JOIN (SELECT m, string_agg(s, ',' ORDER BY n) AS p FROM (SELECT m, s, min(id) AS n FROM a GROUP BY m, s) GROUP BY m) AS t ON a.m IS NOT DISTINCT FROM t.m",
        ),
        (
            "SELECT string_agg(DISTINCT s, ',') FROM (SELECT * FROM a UNION ALL SELECT * FROM b) AS t",
            "SELECT string_agg(s, ',' ORDER BY n) FROM (SELECT s, min(id) AS n FROM (SELECT s, id FROM a UNION ALL SELECT s, id + 1000 FROM b) GROUP BY s)",
        ),
        ("SELECT id, (SELECT string_agg(DISTINCT s, ',') FROM b WHERE b.k = a.k) FROM a", "SELECT id, (SELECT string_agg(s, ',' ORDER BY n) FROM (SELECT s, min(id) AS n FROM b WHERE b.k = a.k GROUP BY s)) FROM a"),
        (
            "SELECT id, (SELECT string_agg(DISTINCT s, ',' ORDER BY length(s)) FROM b WHERE b.k = a.k), (SELECT string_agg(DISTINCT x, ',' ORDER BY x) FROM b WHERE b.k = a.k) FROM a",
            "SELECT id, (SELECT string_agg(s, ',' ORDER BY length(s), n) FROM (SELECT s, min(id) AS n FROM b WHERE b.k = a.k GROUP BY s)), (SELECT string_agg(DISTINCT x, ',' ORDER BY x) FROM b WHERE b.k = a.k) FROM a",
        ),
        (
            "SELECT id, (SELECT string_agg(s, ',') FROM b WHERE b.k = a.k), (SELECT first(s) FROM b WHERE b.k = a.k), (SELECT last(x) FROM b WHERE b.k = a.k), (SELECT any_value(x) FROM b WHERE b.k = a.k AND x > 0) FROM a",
            "SELECT id, (SELECT string_agg(s, ',' ORDER BY id) FROM b WHERE b.k = a.k), (SELECT first(s ORDER BY id) FROM b WHERE b.k = a.k), (SELECT last(x ORDER BY id) FROM b WHERE b.k = a.k), (SELECT first(x ORDER BY id) FROM b WHERE b.k = a.k AND x > 0) FROM a",
        ),
        // A separator that's null is an empty one, as in PostgreSQL.
        ("SELECT string_agg(s, NULL) FROM a", "SELECT string_agg(s, '') FROM a"),
        ("SELECT string_agg(s, ',' ORDER BY 1) FROM a", "SELECT string_agg(s, ',' ORDER BY id) FROM a"),
    ]);
}

/// All types of keys, over more rows, and all strategies.
#[test]
fn all_types() {
    let columns = columns(5000, 41);
    let directory = Directory::new("string-agg-types");
    let mut random = Random(42);
    let queries: Vec<String> = (0..80).map(|_| {
        let [key, value, by, other] = [(); 4].map(|()| &random.pick(&columns).name[..]);
        let text = format!("{value}::TEXT");
        // Rows for which nothing else decides have the same text.
        let text = match random.below(3) {
            0 => format!("string_agg(DISTINCT {text}, ',' ORDER BY {text})"),
            1 => format!("string_agg({text}, ',' ORDER BY {by}, {text})"),
            _ => format!("string_agg({text}, '; ' ORDER BY {text} DESC)"),
        };
        match random.below(3) {
            0 => format!("SELECT {text}, count({other}) FROM t"),
            1 => format!("SELECT {key}, {text} FROM t GROUP BY {key}"),
            _ => format!("SELECT {key}, {other}, {text}, count(DISTINCT {by}) FROM t GROUP BY {key}, {other}"),
        }
    }).collect();
    let all = expected(&create_table(&columns, &directory.0), &queries);
    let mut engines = grouping_engines();
    engines.iter_mut().for_each(|(_, engine)| engine.add("t", table(&columns)));
    for (i, (sql, expected)) in queries.iter().zip(&all).enumerate() {
        for (name, engine) in engines.iter().skip(i % 3).step_by(3) {
            check(&format!("{sql} -- {name}"), engine.query(sql), expected);
        }
    }
}

/// Threads take turns with the row groups of a file, but the texts still come in its order. Some of them are long, and are only there until the next page.
#[test]
fn in_the_order_of_a_file() {
    let directory = Directory::new("string-agg-file");
    let path = directory.0.join("t.parquet");
    let setup = "CREATE TABLE t AS SELECT i, (i * 7919 % 13)::INT AS few, (i * 7919 % 5003)::INT AS many, CASE WHEN i % 11 > 0 THEN 'row ' || i || repeat('-', i % 40 + CASE WHEN i % 97 = 0 THEN 300 + i % 700 ELSE 0 END) END AS s FROM range(100000) AS r(i);\n";
    duckdb(&format!("{setup}COPY t TO '{}' (FORMAT parquet, ROW_GROUP_SIZE 2048);\n", path.display()));
    let queries = |order: &str| {
        let call = format!("string_agg(s, ', '{order})");
        [
            format!("SELECT {call} FROM t"), format!("SELECT few, {call}, count(*) FROM t GROUP BY few"), format!("SELECT many, {call} FROM t WHERE i % 3 > 0 GROUP BY many"),
            format!("SELECT many, {call} FROM t GROUP BY many HAVING count(s) > 17"),
            // So much that several threads put it together.
            format!("SELECT string_agg(s || repeat('-', 90 + few), ', '{order}) FROM t"), format!("SELECT few, string_agg(s || repeat('-', 90 + few), ', '{order}) FROM t GROUP BY few"),
        ]
    };
    let expected = expected(setup, &queries(" ORDER BY i"));
    for (name, mut engine) in grouping_engines() {
        let t = engine.open(&[&path]).unwrap();
        engine.add("t", t);
        for (sql, expected) in queries("").iter().zip(&expected) {
            check(&format!("{sql} -- {name}"), engine.query(sql), expected);
        }
    }
}

/// So many groups that each row group only has a few rows of them. Their rows go to partitions, which are then merged in the order of the file. Most texts are short,
/// and many groups only have one.
#[test]
fn many_groups_in_the_order_of_a_file() {
    let directory = Directory::new("string-agg-many");
    let path = directory.0.join("t.parquet");
    let setup = "CREATE TABLE t AS SELECT i, (hash(i) % 400000)::INT AS many, (hash(i) % 30000)::INT AS medium, (hash(i) % 9000)::INT AS few, CASE WHEN hash(i + 1) % 9 > 0 THEN i || repeat('-', CASE WHEN i % 7 = 0 THEN i % 30 WHEN i % 997 = 0 THEN 400 ELSE 0 END) END AS s FROM range(600000) AS r(i);\n";
    duckdb(&format!("{setup}COPY t TO '{}' (FORMAT parquet, ROW_GROUP_SIZE 61440);\n", path.display()));
    let queries = |order: &str| {
        let call = format!("string_agg(s, ', '{order})");
        ["many", "medium", "few"].map(|key| format!("SELECT {key}, {call}, count(*) FROM t WHERE {key} % 3 = 0 GROUP BY {key}"))
    };
    let expected = expected(setup, &queries(" ORDER BY i"));
    let tiny = GroupOptions { table_size: 1 << 16, merge_size: 1 << 14, ..GroupOptions::default() };
    for (name, threads, groups) in [("one thread", 1, GroupOptions::default()), ("four threads", 4, GroupOptions::default()), ("small partitions", 4, tiny.clone()), ("merged early", 3, GroupOptions { merge_early: MergeEarly::Always, ..tiny })] {
        let mut engine = Engine::new(Options { threads, groups, ..Default::default() });
        engine.add("t", engine.open(&[&path]).unwrap());
        for (sql, expected) in queries("").iter().zip(&expected) {
            check(&format!("{sql} -- {name}"), engine.query(sql), expected);
        }
    }
}

/// However rows are grouped, the texts of a group come in the order of the table. Different parts of the table have other groups, and more or fewer of them, so that threads change what
/// they do in the middle of a morsel.
#[test]
fn order_of_the_table() {
    let mut random = Random(11);
    for round in 0..12 {
        let rows = 150_000 + random.below(400_000);
        let mut keys: Vec<i64> = vec![];
        while keys.len() < rows {
            let (first, groups) = (random.below(4) as i64 * 1000, *random.pick(&[3, 40, 700, 5000, 60_000]));
            let most = *random.pick(&[3000, 40_000, 200_000]);
            let count = 500 + random.below(most);
            keys.extend((0..count).map(|_| first + random.below(groups) as i64));
        }
        keys.truncate(rows);
        let texts: Vec<Option<String>> = (0..rows).map(|row| Some(if row % 50 == 0 { format!("{row}, which is a longer text") } else { row.to_string() })).collect();
        let mut expected: BTreeMap<i64, String> = BTreeMap::new();
        for (key, text) in keys.iter().zip(&texts) {
            let all = expected.entry(*key).or_default();
            all.push_str(if all.is_empty() { "" } else { "," });
            all.push_str(text.as_ref().unwrap());
        }
        let table = || MemoryTable::new(vec![("k".into(), MemoryColumn::int64(&keys)), ("s".into(), MemoryColumn::text(&texts))]);
        for _ in 0..12 {
            let groups = GroupOptions {
                strategy: *random.pick(&[Strategy::Adaptive, Strategy::Adaptive, Strategy::Adaptive, Strategy::Aggregate]),
                table_size: 1 << (14 + random.below(6)),
                merge_size: 1 << (13 + random.below(7)),
                merge_early: *random.pick(&[MergeEarly::Always, MergeEarly::IfNeeded]),
                many_groups: *random.pick(&[GroupOptions::default().many_groups, 100, usize::MAX]),
                ..GroupOptions::default()
            };
            let threads = 1 + random.below(3);
            let ways = format!("round {round}, {threads} threads, {groups:?}");
            let mut engine = Engine::new(Options { threads, groups, ..Default::default() });
            engine.add("t", table());
            let result = engine.query("SELECT k, string_agg(s, ',') FROM t GROUP BY k").unwrap();
            let mut found = 0;
            for row in result.rows.iter() {
                let [key, text] = row.map(|value| value.unwrap().to_string()).collect::<Vec<_>>().try_into().unwrap();
                let right = &expected[&key.parse().unwrap()];
                if text != *right {
                    let at = text.split(',').zip(right.split(',')).position(|(a, b)| a != b).unwrap_or(0);
                    let some = |text: &str| text.split(',').skip(at.saturating_sub(1)).take(4).collect::<Vec<_>>().join(",");
                    panic!("{ways}: group {key} has {} instead of {}", some(&text), some(right));
                }
                found += 1;
            }
            assert_eq!(found, expected.len(), "{ways}");
        }
    }
}

/// All texts are in memory at once, whether there's one group or many.
#[test]
fn memory_limit() {
    let texts: Vec<Option<String>> = (0..200_000).map(|row| Some(format!("{row:0>200}"))).collect();
    let keys: Vec<i64> = (0..200_000).map(|row| row % 1000).collect();
    for (limit, fits) in [(30, false), (400, true)] {
        let mut engine = Engine::new(Options { threads: 3, query_memory: limit << 20, ..Default::default() });
        engine.add("t", MemoryTable::new(vec![("s".into(), MemoryColumn::text(&texts)), ("k".into(), MemoryColumn::int64(&keys))]));
        for call in ["string_agg(s, ',')", "string_agg(s, ',' ORDER BY s)", "string_agg(DISTINCT s, ',')"] {
            for rest in ["", " GROUP BY k"] {
                let result = engine.query(&format!("SELECT {call} FROM t{rest}"));
                assert!(if fits { result.is_ok() } else { matches!(result, Err(Error::QueryMemory(_))) }, "{call}{rest} with {limit} MB: {:?}", result.err());
            }
        }
    }
}

#[test]
fn not_supported() {
    let mut engine = engine();
    let texts = [Some("a"), None];
    engine.add("t", MemoryTable::new(vec![("s".into(), MemoryColumn::text(&texts)), ("n".into(), MemoryColumn::int64(&[1, 2]))]));
    for (call, reason) in [
        ("string_agg(s)", "needs a value and a separator"),
        ("string_agg(s, s)", "the separator isn't a constant"),
        ("string_agg(DISTINCT s, ',' ORDER BY n)", "the order can only depend on that text"),
        ("string_agg(DISTINCT s, ',') OVER (ORDER BY n ROWS 1 PRECEDING)", "only possible for whole partitions"),
        ("string_agg(*, ',')", ""),
        ("string_agg(s, ',' ORDER BY s LIMIT 1)", ""),
    ] {
        let result = engine.query(&format!("SELECT {call} FROM t"));
        assert!(matches!(&result, Err(Error::Compiler(compiler::Error::Unsupported(error))) if error.contains(reason)) || reason.is_empty() && result.is_err(), "{call}: {:?}", result.err());
    }
}
