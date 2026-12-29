//! `ROLLUP`, `CUBE`, `GROUPING SETS` and `grouping`. Random ones within other queries are among the [`subqueries`].
//!
//! [`subqueries`]: super::subqueries

use crate::{common::*, memory::table, subqueries::compare_fixed};
use runtime::{Engine, GroupOptions, MemoryColumn, MemoryTable, MergeEarly, Options, SpillOptions, Type};
use std::time::{Duration, Instant};

/// Groups come in the order of their hashes. If the grouping after them had the same hashes, each group would have to pass more and more of the others in its table, and some of these
/// would take minutes instead of a fraction of a second.
#[test]
fn groups_of_groups() {
    const ROWS: i64 = 1_500_000;
    // Then the first groups all come from the same table.
    let mut engine = Engine::new(Options { threads: 1, groups: GroupOptions { table_size: 1 << 30, ..Default::default() }, ..Default::default() });
    let column = |value: &dyn Fn(i64) -> i64| MemoryColumn::int64(&(0..ROWS).map(value).collect::<Vec<_>>());
    engine.add("t", MemoryTable::new(vec![("a".into(), column(&|row| row * 7919 % ROWS)), ("b".into(), column(&|row| row * 104_729 % ROWS)), ("c".into(), column(&|row| row % 2))]));
    let groups = |sql: &str| {
        let start = Instant::now();
        let result = engine.query(&format!("SELECT count(*), max(n) FROM ({sql})")).unwrap();
        assert!(start.elapsed() < Duration::from_secs(10), "{sql}: {:?}", start.elapsed());
        rows(&result).concat().into_iter().map(|value| value.unwrap()).collect::<Vec<i128>>()
    };
    let all = ROWS as i128;
    for (sql, expected) in [
        ("SELECT a, b, count(*) AS n FROM (SELECT a, b, max(c) FROM t GROUP BY a, b) GROUP BY a, b", [all, 1]),
        ("SELECT b, a, count(*) AS n FROM (SELECT DISTINCT a, b FROM t) GROUP BY b, a", [all, 1]),
        ("SELECT a, sum(n) AS n FROM (SELECT a, count(*) AS n FROM t GROUP BY a HAVING count(*) > 0) GROUP BY a", [all, 1]),
        ("SELECT a, count(DISTINCT a) AS n FROM t GROUP BY a", [all, 1]),
        ("SELECT a, count(DISTINCT c * 0) AS n FROM t GROUP BY a", [all, 1]),
        ("SELECT a, count(DISTINCT c) AS n, count(DISTINCT b) FROM t GROUP BY a", [all, 1]),
        ("SELECT a, z, count(*) AS n FROM (SELECT a, c * 0 AS z FROM t) GROUP BY ROLLUP (a, z)", [2 * all + 1, all]),
        ("SELECT a, z, count(*) AS n FROM (SELECT a, a AS z FROM t) GROUP BY CUBE (a, z)", [3 * all + 1, all]),
    ] {
        assert_eq!(groups(sql), expected, "{sql}");
    }
}

#[test]
fn on_their_own() {
    compare_fixed("grouping", &[
        "SELECT k, m, sum(x), count(*) FROM a GROUP BY ROLLUP (k, m)",
        "SELECT k, m, sum(x), count(*) FROM a GROUP BY CUBE (k, m)",
        "SELECT k, m, sum(x), count(*) FROM a GROUP BY GROUPING SETS ((k, m), (k), (m), ())",
        "SELECT k, m, x, count(*) FROM a GROUP BY ROLLUP ((k, m), x)",
        "SELECT k, m, x, count(*) FROM a GROUP BY k, ROLLUP (m), CUBE (x)",
        "SELECT k, m, x, count(*) FROM a GROUP BY GROUPING SETS (ROLLUP (k, (m, x)), CUBE (m), x)",
        "SELECT k, count(*) FROM a GROUP BY (), k",
        "SELECT k, m, count(*) FROM a GROUP BY (k, m)",
        "SELECT 5, count(*) FROM a GROUP BY ()",
        "SELECT 5 FROM a WHERE x > 1000 GROUP BY ()",
        "SELECT 5 FROM a WHERE x > 1000 GROUP BY (), ()",
        // The same set twice.
        "SELECT k, count(*) FROM a GROUP BY GROUPING SETS ((k), (k), (), ())",
        "SELECT k, grouping(k), count(*) FROM a GROUP BY ROLLUP (k), k",
        "SELECT k, count(*) FROM a GROUP BY ROLLUP (k, k)",
        // No rows.
        "SELECT k, m, sum(x), count(*), grouping(k, m) FROM a WHERE x > 1000 GROUP BY CUBE (k, m)",
        "SELECT k, m, sum(x), count(*) FROM a WHERE x > 1000 GROUP BY GROUPING SETS ((k, m), (m))",
        // Keys of all types, and aggregates of all kinds.
        "SELECT s, day, money, y, sum(money), avg(x), min(s), max(day), stddev(x), count(DISTINCT m), median(x) FROM a GROUP BY ROLLUP (s, day, money, y)",
        "SELECT x > 3, y / 2, count(*) FROM a GROUP BY CUBE (x > 3, y / 2)",
        "SELECT s FROM a GROUP BY ROLLUP (s)",
        // Distinct values and medians.
        "SELECT k, m, count(DISTINCT x) FROM a GROUP BY ROLLUP (k, m)",
        "SELECT k, m, count(DISTINCT x), sum(DISTINCT y), count(DISTINCT s), sum(x), count(*) FROM a GROUP BY CUBE (k, m)",
        "SELECT k, m, median(x) FROM a GROUP BY ROLLUP (k, m)",
        "SELECT k, m, median(x), median(DISTINCT y), min(s), count(*) FROM a GROUP BY GROUPING SETS ((k), (m), ())",
        "SELECT k, m, median(x), count(DISTINCT x), avg(DISTINCT x), count(money) FROM a GROUP BY CUBE (k, m)",
        "SELECT k, count(DISTINCT x), median(x) FROM a WHERE x > 1000 GROUP BY ROLLUP (k)",
        "SELECT k, m, count(DISTINCT m), count(DISTINCT k) FROM a GROUP BY CUBE (k, m)",
        // Which keys are missing.
        "SELECT k, m, x, grouping(k), grouping(m), grouping(x), grouping(k, m, x), grouping(x, k), grouping(m, k, x, k) FROM a GROUP BY CUBE (k, m, x)",
        "SELECT k, grouping(k), count(*) FROM a GROUP BY k",
        "SELECT k, m, sum(x) FROM a GROUP BY ROLLUP (k, m) HAVING grouping(m) = 1",
        "SELECT CASE WHEN grouping(k) = 1 THEN 'all' WHEN k IS NULL THEN 'null' ELSE 'one' END AS what, sum(x) FROM a GROUP BY ROLLUP (k)",
        "SELECT grouping(k) + grouping(m) AS level, sum(x) FROM a GROUP BY ROLLUP (k, m) HAVING grouping(k) + grouping(m) < 2",
        // Expressions as keys, and over keys that are missing.
        "SELECT k + 1, k, coalesce(k, 0), k IS NULL, count(*) FROM a GROUP BY ROLLUP (k)",
        "SELECT k + 1, grouping(k + 1), count(*) FROM a GROUP BY ROLLUP (k + 1)",
        "SELECT (k + 1) * 2, (m + 1) * (x + 1), count(*) FROM a GROUP BY CUBE ((k + 1) * 2, (m + 1) * (x + 1))",
        "SELECT (k + 1) * 2, m, x, count(*) FROM a GROUP BY GROUPING SETS (((k + 1) * 2, m), ((k + 1) * 2), (x), (m) , ())",
        "SELECT (SELECT max(x) FROM b) + k, count(*) FROM a GROUP BY ROLLUP ((SELECT max(x) FROM b) + k)",
        "SELECT (SELECT max(x) FROM b WHERE b.k = a.k), count(*) FROM a GROUP BY GROUPING SETS ((SELECT max(x) FROM b WHERE b.k = a.k), ())",
        "SELECT k, k + 1, count(*) FROM a GROUP BY CUBE (k, k + 1)",
        "SELECT k + 1, count(*) FROM a GROUP BY GROUPING SETS ((k), (k + 1))",
        "SELECT length(s), s, upper(s) || 'x', count(*) FROM a GROUP BY ROLLUP (s, length(s))",
        "SELECT k AS n, m, count(*) FROM a GROUP BY ROLLUP (n, 2)",
        "SELECT k + 1 AS n, m, grouping(n, m), count(*) FROM a GROUP BY ROLLUP (n, m) HAVING grouping(n) = 0 ORDER BY grouping(m), 1, 2 LIMIT 9",
        "SELECT ((k)), count(*) FROM a GROUP BY ROLLUP ((k))",
        "SELECT * FROM (SELECT k, m FROM a) AS t GROUP BY ROLLUP (k, m)",
        // Constants, and two columns that are the same.
        "SELECT 'x', count(*) FROM a GROUP BY ROLLUP (1)",
        "SELECT n, coalesce(n, 5), 5, count(*) FROM (SELECT 5 AS n FROM a) AS t GROUP BY ROLLUP (n)",
        "SELECT n, count(*) FROM (SELECT 5 AS n FROM a) AS t WHERE n = 5 GROUP BY ROLLUP (n)",
        "SELECT p, q, grouping(p), grouping(q), count(*) FROM (SELECT k AS p, k AS q FROM a) AS t GROUP BY ROLLUP (p, q)",
        "SELECT p + 1, q + 1, count(*) FROM (SELECT k AS p, k AS q FROM a) AS t GROUP BY CUBE (p + 1, q + 1)",
        "SELECT * FROM (SELECT k AS p, k AS q FROM a) AS t GROUP BY ROLLUP (p, q)",
        // What comes after groups.
        "SELECT DISTINCT k FROM a GROUP BY ROLLUP (k, m)",
        "SELECT DISTINCT count(*) FROM a GROUP BY GROUPING SETS ((), ())",
        "SELECT k, m, sum(x) AS n FROM a GROUP BY ROLLUP (k, m) ORDER BY grouping(k), grouping(m), n, k, m LIMIT 7",
        "SELECT k, m, count(*) FROM a GROUP BY CUBE (k, m) ORDER BY 3 DESC, 1, 2 LIMIT 5 OFFSET 2",
        "SELECT k, m, count(*) FROM a GROUP BY CUBE (k, m) HAVING k > 3",
        "SELECT k, count(*) FROM a GROUP BY ROLLUP (k) UNION ALL SELECT m, count(*) FROM b GROUP BY ROLLUP (m)",
        "SELECT k, m FROM (SELECT k, m FROM a UNION ALL SELECT k, m FROM b) AS t GROUP BY CUBE (k, m) UNION SELECT k, m FROM b",
    ]);
}

#[test]
fn within_others() {
    compare_fixed("grouping-within", &[
        "SELECT a.k, b.m, count(*), sum(a.x) FROM a JOIN b USING (k) GROUP BY ROLLUP (a.k, b.m)",
        "SELECT a.k, b.m, count(*) FROM a LEFT JOIN b ON a.k = b.k AND b.x > 5 GROUP BY CUBE (a.k, b.m)",
        "SELECT k, sum(n) FROM (SELECT k, m, count(*) AS n FROM a GROUP BY k, m) AS t GROUP BY ROLLUP (k)",
        "SELECT * FROM (SELECT k, m, count(*) AS n FROM a GROUP BY ROLLUP (k, m)) AS t WHERE k = 3",
        "SELECT * FROM (SELECT k, m, count(*) AS n FROM a GROUP BY ROLLUP (k, m)) AS t WHERE k IS NULL AND n > 2",
        "SELECT m, max(n) FROM (SELECT k, m, count(*) AS n FROM a GROUP BY CUBE (k, m)) AS t GROUP BY m",
        "SELECT m, max(n), grouping(m) FROM (SELECT k, m, count(*) AS n FROM a GROUP BY CUBE (k, m)) AS t GROUP BY ROLLUP (m)",
        "SELECT k, m, count(*) FILTER (WHERE x > 5), sum(x) FILTER (WHERE m = 1), count(DISTINCT x) FILTER (WHERE x < 9) FROM a GROUP BY ROLLUP (k, m)",
        "SELECT id, (SELECT count(*) FROM (SELECT m, count(*) FILTER (WHERE x > 5) FROM b WHERE b.k = a.k GROUP BY ROLLUP (m)) AS t) FROM a",
        // Window functions after them, in which a missing key is a partition of its own only together with `grouping`.
        "SELECT k, m, median(sum(x)) OVER (PARTITION BY k, grouping(k)), count(*) OVER () FROM a GROUP BY CUBE (k, m) HAVING count(*) > 1",
        "SELECT t.k, t.n, b.id FROM (SELECT k, count(*) AS n FROM a GROUP BY ROLLUP (k)) AS t JOIN b ON b.k = t.k",
        // The total is about all rows, and not only those with a null, although both have the same key.
        "SELECT k, count(*) FROM a GROUP BY ROLLUP (k) INTERSECT SELECT CAST(NULL AS INTEGER), count(*) FROM a",
        "WITH t AS (SELECT k, m, sum(x) AS n FROM a GROUP BY ROLLUP (k, m)) SELECT p.k, p.n, q.n FROM t AS p JOIN t AS q ON p.k = q.k WHERE p.m IS NOT NULL AND q.m IS NULL",
        "SELECT id FROM a WHERE k IN (SELECT m FROM b GROUP BY ROLLUP (m))",
        "SELECT id, (SELECT count(*) FROM (SELECT m FROM b GROUP BY CUBE (m, k)) AS t) FROM a",
        // Subqueries in keys and aggregates, and after them.
        "SELECT (SELECT max(b.x) FROM b WHERE b.k = a.k) AS n, m, count(*) FROM a GROUP BY ROLLUP (n, m)",
        "SELECT k, sum((SELECT count(*) FROM b WHERE b.k = a.k)) FROM a GROUP BY ROLLUP (k)",
        "SELECT k, m, (SELECT count(*) FROM b WHERE b.k = a.k) FROM a GROUP BY ROLLUP (k, m)",
        "SELECT k, (SELECT grouping(a.k)), (SELECT max(b.x) + grouping(a.k) FROM b) FROM a GROUP BY ROLLUP (k)",
        // A key that's a constant in the end.
        "SELECT (SELECT t.n), count(*) FROM (SELECT k, 5 AS n FROM a) AS t GROUP BY CUBE (1)",
        "SELECT (SELECT t.n), k, t.n, count(*) FROM (SELECT k, 5 AS n FROM a) AS t GROUP BY ROLLUP (1, 2, 3)",
        "SELECT (SELECT t.n WHERE 1 IS NULL), count(*) FROM (SELECT 5 AS n FROM a) AS t GROUP BY GROUPING SETS ((1), (1), ())",
        "SELECT (SELECT t.n WHERE 1 IS NULL), count(*) FROM (SELECT 5 AS n FROM a) AS t GROUP BY 1",
        "SELECT k, sum(x) FROM a GROUP BY ROLLUP (k) HAVING EXISTS (SELECT * FROM b WHERE b.k = a.k AND grouping(a.k) = 0)",
        // For each row of another query. The total has a row even if nothing matches.
        "SELECT id, (SELECT count(*) FROM (SELECT m, count(*) FROM b WHERE b.k = a.k GROUP BY ROLLUP (m)) AS t) FROM a",
        "SELECT id, (SELECT sum(n) FROM (SELECT m, count(*) AS n FROM b WHERE b.k = a.k GROUP BY CUBE (m, x)) AS t) FROM a",
        "SELECT id FROM a WHERE EXISTS (SELECT m FROM b WHERE b.k = a.k GROUP BY ROLLUP (m))",
        "SELECT id FROM a WHERE EXISTS (SELECT m FROM b WHERE b.k = a.k GROUP BY GROUPING SETS ((m), (x)))",
        "SELECT id FROM a WHERE x IN (SELECT max(x) FROM b WHERE b.k = a.k GROUP BY ROLLUP (m))",
        "SELECT id FROM a WHERE x NOT IN (SELECT max(x) FROM b WHERE b.k = a.k GROUP BY GROUPING SETS ((m), (k)))",
        "SELECT a.id, t.* FROM a, LATERAL (SELECT k, m, count(*), sum(x), grouping(k, m) FROM b WHERE b.k = a.k GROUP BY ROLLUP (k, m)) AS t",
        "SELECT a.id, t.* FROM a, LATERAL (SELECT m, count(*) AS n, max(s) FROM b WHERE b.k < a.k GROUP BY ROLLUP (m) ORDER BY n DESC, m LIMIT 2) AS t",
        "SELECT a.id, t.* FROM a LEFT JOIN LATERAL (SELECT m, count(*) FROM b WHERE b.k = a.k GROUP BY CUBE (m) HAVING count(*) > 1) AS t ON true",
        "SELECT id, (SELECT count(*) FROM b WHERE b.k = a.k GROUP BY ()) FROM a",
        "SELECT a.id, t.* FROM a, LATERAL (SELECT m, count(DISTINCT x), median(y), max(s) FROM b WHERE b.k = a.k GROUP BY ROLLUP (m)) AS t",
    ]);
}

/// Any number of keys with any sets of them, for each strategy.
#[test]
fn random_sets() {
    let columns = columns(5000, 11);
    let directory = Directory::new("grouping-sets");
    let mut random = Random(12);
    let queries: Vec<String> = (0..150).map(|_| random_query(&columns, &mut random)).collect();
    let all = expected(&create_table(&columns, &directory.0), &queries);
    let mut engines = grouping_engines();
    engines.iter_mut().for_each(|(_, engine)| engine.add("t", table(&columns)));
    for (i, (sql, expected)) in queries.iter().zip(&all).enumerate() {
        for (name, engine) in engines.iter().skip(i % 3).step_by(3) {
            check(&format!("{sql} -- {name}"), engine.query(sql), expected);
        }
    }
}

fn random_query(columns: &[TestColumn], random: &mut Random) -> String {
    let keys: Vec<&str> = (0..1 + random.below(4)).map(|_| &random.pick(columns).name[..]).collect();
    let part = |keys: &[&str]| if let [key] = keys { key.to_string() } else { format!("({})", keys.join(", ")) };
    // Neighbours can be a single part.
    let mut parts: Vec<Vec<&str>> = vec![];
    for key in &keys {
        match parts.last_mut() {
            Some(last) if random.below(4) == 0 => last.push(key),
            _ => parts.push(vec![key]),
        }
    }
    let list = |parts: &[Vec<&str>]| parts.iter().map(|keys| part(keys)).collect::<Vec<_>>().join(", ");
    let sets = match random.below(5) {
        0 | 1 => format!("ROLLUP ({})", list(&parts)),
        2 => format!("CUBE ({})", list(&parts)),
        3 if parts.len() > 1 => format!("{}, ROLLUP ({})", list(&parts[..1]), list(&parts[1..])),
        _ => {
            let mut set = || part(&keys.iter().copied().filter(|_| random.below(2) == 0).collect::<Vec<_>>());
            format!("GROUPING SETS ({})", (0..4).map(|_| set()).collect::<Vec<_>>().join(", "))
        }
    };
    // The keys that are in none of the sets can't be used.
    let known: Vec<&str> = keys.iter().copied().filter(|key| sets.contains(key)).collect();
    let mut outputs: Vec<String> = known.iter().filter(|_| random.below(5) > 0).map(|key| key.to_string()).collect();
    if !known.is_empty() {
        outputs.push(format!("grouping({})", known.join(", ")));
    }
    // `HAVING` hides groups, but they still fail if their sum doesn't fit.
    let has_having = random.below(4) == 0;
    let is_small = |column: &&TestColumn| !has_having || column.name.starts_with("small");
    let values: Vec<&TestColumn> = columns.iter().filter(is_small).collect();
    for _ in 0..random.below(4) {
        outputs.push(random.pick(&values).aggregate(random).0);
    }
    outputs.push("count(*)".into());
    let filters: Vec<&TestColumn> = columns.iter().filter(|column| column.ty == Type::Int32).collect();
    let filter = if random.below(3) == 0 { format!(" WHERE {} >= 0", random.pick(&filters).name) } else { String::new() };
    let having = if has_having { format!(" HAVING count(*) {} 3", random.pick(&["<", ">"])) } else { String::new() };
    format!("SELECT {} FROM t{filter} GROUP BY {sets}{having}", outputs.join(", "))
}

/// Enough groups for partitions, at several levels, and with threads that share the work.
#[test]
fn many_groups() {
    let mut random = Random(3);
    let rows = 300_000;
    let mut column = |name: &str, below: usize, nulls: bool| {
        let values = (0..rows).map(|_| (!nulls || random.below(20) > 0).then(|| random.below(below) as i64)).collect();
        TestColumn::new(name, Type::Int32, values, nulls)
    };
    let mut columns = vec![column("few", 5, false), column("mid", 300, true), column("many", 100_000, true), column("x", 1000, false)];
    let texts: Vec<String> = (0..50_000).map(|i| format!("{}{i}", ["", "a", "a longer text that isn't stored in place "][i % 3])).collect();
    let values = (0..rows).map(|_| Some(random.below(texts.len()) as i64)).collect();
    columns.push(TestColumn { texts, ..TestColumn::new("s", Type::Text, values, false) });
    let mut queries = vec![];
    for sets in ["ROLLUP (few, mid, many)", "ROLLUP (many, mid, few)", "CUBE (few, mid, many)", "GROUPING SETS ((many), (mid, few), (many, few))", "ROLLUP (mid, s, few)", "CUBE (s, many)"] {
        let keys = keys_in(sets, &["few", "mid", "many", "s"]);
        queries.push(format!("SELECT {keys}, count(*), sum(x), max(s) FROM t GROUP BY {sets} ORDER BY count(*) DESC, sum(x), {keys}, grouping({keys}) LIMIT 1000"));
        queries.push(format!("SELECT g, count(*), sum(n), max(n), sum(d), min(s) FROM (SELECT grouping({keys}) AS g, count(*) AS n, count(DISTINCT x) AS d, min(s) AS s FROM t GROUP BY {sets}) AS u GROUP BY g"));
    }
    compare_strategies("grouping-many", &columns, &queries);
}

/// The names of the keys that some sets have.
fn keys_in(sets: &str, all: &[&str]) -> String {
    let is_in = |key: &&str| sets.split(|char: char| !char.is_alphanumeric()).any(|word| word == *key);
    all.iter().copied().filter(is_in).collect::<Vec<_>>().join(", ")
}

fn compare_strategies(name: &str, columns: &[TestColumn], queries: &[String]) {
    let directory = Directory::new(name);
    let all = expected(&create_table(columns, &directory.0), queries);
    for (name, mut engine) in grouping_engines().into_iter().filter(|(name, _)| !name.starts_with("bad")) {
        engine.add("t", table(columns));
        for (sql, expected) in queries.iter().zip(&all) {
            check(&format!("{sql} -- {name}"), engine.query(sql), expected);
        }
    }
}

/// The rows of a group are next to each other, so a thread has seen most of them once its table is full. If these groups are only there for
/// other sets, it then passes them on right away, also with the usual options. That needs a largest set that isn't in the result, or medians
/// next to other aggregates.
#[test]
fn many_groups_in_order() {
    let mut random = Random(5);
    let rows = 300_000;
    // Null for one in 50 groups, if there are nulls.
    let column = |name: &str, size: usize, nulls: bool| {
        let value = |row: usize| (!nulls || row / size % 50 > 0).then_some((row / size) as i64);
        TestColumn::new(name, Type::Int32, (0..rows).map(value).collect(), nulls)
    };
    let mut columns = vec![column("three", 3, false), column("thirty", 30, true), column("large", 5000, true)];
    columns.push(TestColumn::new("x", Type::Int32, (0..rows).map(|_| Some(random.below(1000) as i64)).collect(), false));
    let texts: Vec<String> = (0..rows / 30).map(|i| format!("{}{i}", ["", "a", "a longer text that isn't stored in place "][i % 3])).collect();
    columns.push(TestColumn { texts, ..TestColumn::new("s", Type::Text, (0..rows).map(|row| Some(row as i64 / 30)).collect(), false) });
    let mut queries = vec![];
    for sets in ["GROUPING SETS ((thirty), (large))", "GROUPING SETS ((large), (s), ())", "GROUPING SETS ((three, large), (s, thirty), (large))", "ROLLUP (large, thirty, three)", "ROLLUP (s, three)"] {
        let keys = keys_in(sets, &["three", "thirty", "large", "s"]);
        for aggregates in ["count(*), sum(x), max(s)", "count(*), median(x), sum(x), min(s)"] {
            queries.push(format!("SELECT {keys}, {aggregates} FROM t GROUP BY {sets} ORDER BY count(*) DESC, sum(x), {keys}, grouping({keys}) LIMIT 1000"));
        }
        queries.push(format!("SELECT g, count(*), sum(n), max(n), sum(m), min(s) FROM (SELECT grouping({keys}) AS g, count(*) AS n, max(x) AS m, min(s) AS s FROM t GROUP BY {sets}) AS u GROUP BY g"));
    }
    compare_strategies("grouping-in-order", &columns, &queries);
}

/// 1,024 of them. They take turns, so that not all have to be in memory at once.
#[test]
fn many_sets() {
    let mut random = Random(4);
    let columns: Vec<TestColumn> = (0..10).map(|i| TestColumn::new(format!("k{i}"), Type::Int32, (0..500).map(|_| Some(random.below(2) as i64)).collect(), false)).collect();
    let keys = (0..10).map(|i| format!("k{i}")).collect::<Vec<_>>().join(", ");
    let queries = [
        format!("SELECT {keys}, count(*), sum(k3) FROM t GROUP BY CUBE ({keys}) ORDER BY count(*) DESC, {keys} LIMIT 500"),
        format!("SELECT count(*), sum(n), sum(g) FROM (SELECT count(*) AS n, grouping({keys}) AS g FROM t GROUP BY CUBE ({keys})) AS u"),
        "SELECT k0, k1, k2, k3, k4, k5, count(DISTINCT k6 + k7), median(k8 + k7), sum(k9) FROM t GROUP BY CUBE (k0, k1, k2, k3, k4, k5)".into(),
    ];
    let directory = Directory::new("grouping-many-sets");
    let all = expected(&create_table(&columns, &directory.0), &queries);
    let mut engine = engine();
    engine.add("t", table(&columns));
    queries.iter().zip(&all).for_each(|(sql, expected)| check(sql, engine.query(sql), expected));
}

/// Only the groups of the result have to fit, and not those that others are made from.
#[test]
fn sums_that_only_fit_in_the_end() {
    const LARGE: i64 = i64::MAX - 5;
    let rows = [(1, 1, LARGE), (1, 2, -LARGE), (2, 1, -LARGE), (2, 2, LARGE)];
    let rows: Vec<(i64, i64, i64)> = rows.into_iter().flat_map(|row| [row; 3]).collect();
    let column = |name: &str, of: &dyn Fn(&(i64, i64, i64)) -> i64| TestColumn::new(name, Type::Int64, rows.iter().map(|row| Some(of(row))).collect(), false);
    let columns = [column("a", &|row| row.0), column("b", &|row| row.1), column("x", &|row| row.2)];
    for (name, mut engine) in grouping_engines() {
        engine.add("t", table(&columns));
        let result = engine.query("SELECT a, b, sum(x) FROM t GROUP BY GROUPING SETS ((a), (b), ())").unwrap();
        let expected = [[None, None, Some(0)], [None, Some(1), Some(0)], [None, Some(2), Some(0)], [Some(1), None, Some(0)], [Some(2), None, Some(0)]];
        assert_eq!(crate::common::rows(&result), expected, "{name}");
        for sets in ["ROLLUP (a, b)", "GROUPING SETS ((a, b), ())"] {
            let result = engine.query(&format!("SELECT a, b, sum(x) FROM t GROUP BY {sets}"));
            assert!(matches!(result, Err(runtime::Error::Compiler(compiler::Error::SumOverflow))), "{name}, {sets}");
        }
    }
}

/// Groups of larger sets are passed on to the smaller ones, and share their texts. These have to stay when the thread merges its other groups after that, and copies the texts of those, or
/// when they go to disk with their texts.
#[test]
fn texts_of_groups_that_were_passed_on() {
    const ROWS: usize = 600_000;
    // At first, many rows share a group, but there are enough groups to fill a table, so they're passed on. Later, none do, so they go to partitions. Then both of it happens once more.
    let mut random = Random(9);
    let numbers: Vec<usize> = (0..ROWS).map(|row| if row / (ROWS / 4) % 2 == 0 { random.below(2100) } else { row }).collect();
    let number = |row: usize| numbers[row];
    let texts = |text: &dyn Fn(usize) -> String| MemoryColumn::text(&(0..ROWS).map(|row| Some(text(row))).collect::<Vec<_>>());
    let columns = vec![
        ("k".to_string(), MemoryColumn::int64(&(0..ROWS).map(|row| number(row) as i64).collect::<Vec<_>>())),
        ("t".into(), texts(&|row| format!("a long text with number {}", number(row)))),
        ("s".into(), texts(&|row| format!("another long text, {}", row * 7919 % 1009))),
        ("x".into(), MemoryColumn::int64(&(0..ROWS).map(|row| number(row) as i64 % 2).collect::<Vec<_>>())),
    ];
    let engine = |groups: GroupOptions, spill: SpillOptions| {
        let mut engine = Engine::new(Options { groups, spill, ..options() });
        engine.add("t", MemoryTable::new(columns.clone()));
        engine
    };
    let usual = engine(GroupOptions { merge_early: MergeEarly::Never, ..Default::default() }, SpillOptions::default());
    let sizes = || [1 << 13, 1 << 18].into_iter();
    let merging = sizes().map(|table_size| (table_size, "merged early", engine(GroupOptions { table_size, merge_early: MergeEarly::Always, ..Default::default() }, SpillOptions::default())));
    let on_disk = sizes().map(|table_size| (table_size, "on disk", engine(GroupOptions { table_size, ..Default::default() }, all_on_disk(1))));
    let others: Vec<_> = merging.chain(on_disk).collect();
    // In the key, also in the one of the smaller set, as the best one, in pieces, and in the best row.
    for (key, other, value) in [
        ("t", "x", "count(*)"),
        ("t, x", "t, k", "count(*)"),
        ("k", "x", "max(s)"),
        ("k", "x", "string_agg(s, ', ')"),
        ("t", "x", "array_agg(s)"),
        ("k", "x", "arg_max(s, t)"),
    ] {
        let columns = format!("{key}, {other}");
        let sql = format!("SELECT {columns}, {value} FROM t GROUP BY GROUPING SETS (({key}), ({other}))");
        let sorted = |engine: &Engine| {
            let mut rows = cells(&engine.query(&sql).unwrap());
            rows.sort();
            rows
        };
        let expected = sorted(&usual);
        for (table_size, way, engine) in &others {
            let ours = sorted(engine);
            assert_eq!(ours.len(), expected.len(), "{sql} with tables of {table_size} bytes, {way}");
            assert!(ours == expected, "{sql} with tables of {table_size} bytes, {way}");
        }
    }
}
