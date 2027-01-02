//! Tables that are grouped before they are joined, because each of their rows would come many times otherwise. Compared with DuckDB, and with the same queries without it.

use crate::{common::*, memory::table, once::add_once, subqueries::{TABLES, compare_fixed, compare_rewritten}};
use runtime::{Engine, GroupingTables, JoinOptions, ManyPairs, MemoryColumn, MemoryTable, Optimization, OptimizerOptions, Options, QueryResult, SpillOptions, Type};

/// The fixed ones run with every way to group tables that's possible, one after the other.
#[test]
fn of_all_kinds() {
    compare_fixed("grouped-first", &[
        "SELECT a.k, count(*) FROM a JOIN b ON b.k = a.k GROUP BY a.k",
        "SELECT a.k, count(*), count(a.x), count(b.x), sum(a.x), sum(b.y), avg(a.y), avg(b.money), min(a.s), max(b.day) FROM a JOIN b ON b.k = a.k GROUP BY a.k",
        "SELECT count(*), sum(a.money), avg(b.x), max(c.y) FROM a JOIN b ON b.k = a.k JOIN c ON c.k = a.k",
        "SELECT a.k, sum(a.x), sum(b.x), sum(c.x), avg(c.money) FROM a JOIN b ON b.k = a.k JOIN c ON c.k = b.k GROUP BY a.k",
        "SELECT a.s, count(*) FROM a JOIN b ON b.s = a.s GROUP BY a.s",
        // Nothing has a match, and then there's still a row without any groups.
        "SELECT count(*), count(b.x), sum(a.x), avg(b.x) FROM a JOIN b ON b.k = a.k + 100",
        "SELECT a.k, count(*) FROM a JOIN b ON b.k = a.k + 100 GROUP BY a.k",
        // Nothing connects them.
        "SELECT count(*), sum(a.x), sum(b.x) FROM a, b",
        "SELECT a.k, count(*), max(b.x) FROM a, b GROUP BY a.k",
        // More keys, from one side or both, and something that's calculated from them.
        "SELECT a.m, b.s, count(*), sum(a.x) FROM a JOIN b ON b.k = a.k GROUP BY a.m, b.s",
        "SELECT a.m + b.m, count(*), sum(a.x) FROM a JOIN b ON b.k = a.k GROUP BY a.m + b.m",
        "SELECT a.x % 3, coalesce(b.s, 'none'), date_trunc('month', b.day), sum(a.y) FROM a JOIN b ON b.k = a.k GROUP BY 1, 2, 3",
        "SELECT a.k, b.m, count(*), sum(b.x) FROM a JOIN b ON b.k = a.k GROUP BY ROLLUP (a.k, b.m)",
        "SELECT b.m, a.s, grouping(b.m), count(*), avg(a.x), sum(b.y) FROM a JOIN b ON b.k = a.k GROUP BY GROUPING SETS ((b.m), (a.s), ())",
        // Products can be taken apart, and other expressions about both make more groups.
        "SELECT a.k, sum(a.x * b.x), sum(a.money * b.y), sum(a.x * b.y * a.y), avg(a.x * b.money), count(a.x * b.x) FROM a JOIN b ON b.k = a.k GROUP BY a.k",
        "SELECT a.k, sum(a.x + b.x), max(a.x - b.x), count(DISTINCT a.x + b.m), sum(CASE WHEN a.x > b.x THEN a.y ELSE b.y END) FROM a JOIN b ON b.k = a.k GROUP BY a.k",
        "SELECT a.k, sum(a.x::DOUBLE), avg(a.x::DOUBLE * b.x), sum(b.x * 0.5::DOUBLE), min(a.x::DOUBLE / 4) FROM a JOIN b ON b.k = a.k GROUP BY a.k",
        // Sums of both sides are one sum for each, but only of pairs that have both. A row without a match can still have a value.
        "SELECT a.k, sum(a.x + b.x), sum(a.x - b.y + 5), sum(a.money + b.money - a.x), avg(a.x + b.y), count(a.x + b.x), sum(-(a.x + b.x)) FROM a JOIN b ON b.k = a.k GROUP BY a.k",
        "SELECT a.k, sum(coalesce(b.x, 1) + coalesce(c.y, 2)), sum(coalesce(b.money, 0) + coalesce(c.money, 0) - a.x), avg(coalesce(b.x, 3) + c.y) FROM a LEFT JOIN b ON b.k = a.k LEFT JOIN c ON c.k = a.k GROUP BY a.k",
        "SELECT a.k, sum(coalesce(b.x, 1)), count(coalesce(b.x, c.x)), sum(coalesce(b.x, 5) * a.y), min(coalesce(b.x, -99)), max(CASE WHEN b.k IS NULL THEN 99 ELSE b.x END) FROM a LEFT JOIN b ON b.k = a.k LEFT JOIN c ON c.k = a.k GROUP BY a.k",
        "SELECT a.m, sum(a.x * b.x + c.x), sum(a.x + b.x * c.x - b.m * 2), count(a.x * b.x + c.x), sum(a.x + CASE WHEN b.x > c.x THEN 1 ELSE 0 END) FROM a JOIN b ON b.k = a.k JOIN c ON c.k = a.k GROUP BY a.m",
        "SELECT count(*), sum(a.x + b.x), sum(coalesce(a.x, 0) + coalesce(b.x, 0)) FROM a FULL JOIN b ON b.k = a.k",
        // How often a row comes makes no difference for these.
        "SELECT a.k, count(DISTINCT b.x), sum(DISTINCT b.x), avg(DISTINCT a.x), count(*) FROM a JOIN b ON b.k = a.k GROUP BY a.k",
        "SELECT a.k, bool_and(b.x > 0), bool_or(a.x > 20), bit_or(b.m), bit_and(a.m), string_agg(DISTINCT b.s, '-' ORDER BY b.s) FROM a JOIN b ON b.k = a.k GROUP BY a.k",
        "SELECT DISTINCT a.m, b.s FROM a JOIN b ON b.k = a.k",
        "SELECT a.m, max(b.x), min(c.s) FROM a JOIN b ON b.k = a.k JOIN c ON c.m = b.m GROUP BY a.m",
        // It does for these, so nothing is grouped.
        "SELECT a.k, median(b.x), sum(a.x) FROM a JOIN b ON b.k = a.k GROUP BY a.k",
        "SELECT a.k, bit_xor(b.m), var_pop(a.x) AS about1, count(*) FROM a JOIN b ON b.k = a.k GROUP BY a.k",
        // Texts that are converted, of which only the number can be a key, and numbers in another form.
        "SELECT a.k, count(*), sum(b.x) FROM a JOIN b ON (b.k || '')::INT = a.k GROUP BY a.k",
        "SELECT a.k, count(*), sum((b.x || '')::INT), sum((a.x || '')::INT * b.m) FROM a LEFT JOIN b ON b.k = a.k GROUP BY a.k",
        "SELECT a.k, count(*), sum(b.x) FROM a LEFT JOIN b ON (b.k || '')::INT = (a.k || '')::BIGINT AND coalesce((b.x || '')::INT, 3) > a.m GROUP BY a.k",
        "SELECT (a.k || coalesce(b.m || '', '7'))::INT, count(*) FROM a LEFT JOIN b ON b.k = a.k WHERE a.k IS NOT NULL GROUP BY 1",
        "SELECT a.k || '-' || b.day, count(*) FROM a JOIN b ON b.k = a.k GROUP BY 1",
        "SELECT a.s || '-' || strftime(b.day, '%d.%m'), count(*), sum(a.x) FROM a JOIN b ON b.k = a.k GROUP BY 1",
        // Conditions of some rows, of groups, and about both sides.
        "SELECT a.k, count(*) FILTER (WHERE b.x > 5), sum(a.x) FILTER (WHERE b.m = 2), sum(b.x) FILTER (WHERE b.y > 0) FROM a JOIN b ON b.k = a.k GROUP BY a.k",
        "SELECT a.k, sum(b.x) AS n FROM a JOIN b ON b.k = a.k GROUP BY a.k HAVING count(*) > 5 AND sum(b.x) > 20 ORDER BY n DESC, a.k LIMIT 3",
        "SELECT a.k, count(*), sum(b.x) FROM a JOIN b ON b.k = a.k AND b.m < a.m GROUP BY a.k",
        "SELECT a.k, count(*), sum(b.x) FROM a JOIN b ON b.k = a.k AND (b.s = 'x' OR a.x > 10) WHERE b.day > DATE '1994-08-24' GROUP BY a.k",
        "SELECT a.m, count(*), sum(c.x) FROM a JOIN b ON b.k = a.k JOIN c ON c.m = b.m AND c.k = a.k GROUP BY a.m",
        "SELECT count(*), sum(b.x) FROM a JOIN b ON b.k IS NOT DISTINCT FROM a.k",
        "SELECT count(*), sum(b.x) FROM a JOIN b ON b.k % 4 = a.k % 4",
        // Several tables on their own side.
        "SELECT a.k, count(*), sum(c.x), sum(a.y) FROM a JOIN b ON b.k = a.k JOIN c ON c.id = b.id GROUP BY a.k",
        "SELECT a.k, count(*), sum(c.x), sum(d.y) FROM a JOIN (b JOIN c ON c.id = b.id) ON b.k = a.k JOIN (d LEFT JOIN e ON e.id = d.id) ON d.m = a.m GROUP BY a.k",
        // Outer joins, where rows can stay without a match.
        "SELECT a.id, count(b.x), sum(b.x), sum(c.y), count(*), avg(c.x) FROM a LEFT JOIN b ON b.k = a.k LEFT JOIN c ON c.m = a.m GROUP BY a.id",
        "SELECT a.k, count(b.x), count(*), sum(a.x), max(b.s), sum(coalesce(b.x, 1)) FROM a LEFT JOIN b ON b.k = a.k AND b.x > 5 GROUP BY a.k",
        "SELECT b.s IS NULL, coalesce(b.m, 7), count(*), sum(a.x) FROM a LEFT JOIN b ON b.k = a.k GROUP BY 1, 2",
        "SELECT a.k, count(t.one), sum(t.one), sum(t.x), count(*) FROM a LEFT JOIN (SELECT k, x, 1 AS one FROM b) AS t ON t.k = a.k GROUP BY a.k",
        "SELECT a.k, b.k, count(*), count(a.x), count(b.x), sum(a.y), avg(b.money) FROM a FULL JOIN b ON b.k = a.k AND b.m > 2 GROUP BY a.k, b.k",
        "SELECT b.m, count(*), sum(a.x), sum(b.x) FROM a RIGHT JOIN b ON b.k = a.k GROUP BY b.m",
        "SELECT a.m, count(*), sum(c.x), count(b.id) FROM a LEFT JOIN (b JOIN c ON c.k = b.k) ON b.m = a.m GROUP BY a.m",
        // Rows that only have to have a match, or none.
        "SELECT a.k, count(*), sum(b.x) FROM a JOIN b ON b.k = a.k WHERE a.m IN (SELECT m FROM c WHERE x > 10) GROUP BY a.k",
        "SELECT a.k, count(*), sum(b.x) FROM a JOIN b ON b.k = a.k WHERE NOT EXISTS (SELECT * FROM c WHERE c.k = b.k AND c.m = a.m) GROUP BY a.k",
        "SELECT a.k, count(*), sum(b.x), count(*) FILTER (WHERE a.m IN (SELECT m FROM c)) FROM a JOIN b ON b.k = a.k GROUP BY a.k",
        // Within others, and with groups of their own.
        "SELECT id, (SELECT count(*) FROM b JOIN c ON c.m = b.m WHERE b.k = a.k), (SELECT sum(b.x) FROM b, c WHERE c.k = a.k) FROM a",
        "SELECT t.k, t.n, count(*) FROM (SELECT a.k, count(*) AS n FROM a JOIN b ON b.k = a.k GROUP BY a.k) AS t JOIN c ON c.k = t.k GROUP BY t.k, t.n",
        "SELECT a.k, sum(t.n), sum(t.n * b.x) FROM a JOIN b ON b.k = a.k JOIN (SELECT k, count(*) AS n FROM c GROUP BY k) AS t ON t.k = b.k GROUP BY a.k",
        "WITH q AS (SELECT k, m, x FROM a WHERE x > 0) SELECT q.k, count(*), sum(r.x) FROM q JOIN q AS r ON r.k = q.k GROUP BY q.k",
        "SELECT k, sum(n) FROM (SELECT a.k, count(*) AS n FROM a JOIN b ON b.k = a.k GROUP BY a.k UNION ALL SELECT c.m, sum(d.x) FROM c JOIN d ON d.m = c.m GROUP BY c.m) GROUP BY k",
    ]);
}

/// Joins of two to four tables with groups. Everything about them is made up.
fn random_query(random: &mut Random) -> String {
    let count = [2, 2, 3, 3, 3, 4][random.below(6)];
    let name = |random: &mut Random, count: usize| format!("t{}", random.below(count));
    let key = |table: &str, kind: usize, random: &mut Random| match kind {
        0 => format!("{table}.{}", random.pick(&["k", "k", "m", "x % 5"])),
        1 => format!("{table}.s"),
        _ => format!("{table}.day"),
    };
    let mut from = format!("{} AS t0", random.pick(&TABLES));
    for number in 1..count {
        let kind = random.pick(&["JOIN", "JOIN", "JOIN", "LEFT JOIN", "LEFT JOIN", "RIGHT JOIN", "FULL JOIN"]);
        let (other, own, of_key) = (name(random, number), format!("t{number}"), [0, 0, 0, 1, 2][random.below(5)]);
        let mut on = vec![format!("{} = {}", key(&own, of_key, random), key(&other, of_key, random))];
        // DuckDB can only run full joins with a condition like the first one.
        if random.below(3) == 0 && *kind != "FULL JOIN" {
            on.push(match random.below(5) {
                0 => format!("{own}.x > {}", random.below(20)),
                1 => format!("{own}.m <> {other}.m"),
                2 => format!("{own}.s >= 'b'"),
                3 => format!("({own}.x > 10 OR {other}.k = 3)"),
                _ => format!("{own}.m = {}.k", name(random, number)),
            });
        }
        from += &format!(" {kind} {} AS {own} ON {}", random.pick(&TABLES), on.join(" AND "));
    }
    let mut conditions = vec![];
    if random.below(4) == 0 {
        let of = name(random, count);
        conditions.push(match random.below(4) {
            0 => format!("{of}.x > 0"),
            1 => format!("({of}.m IS NULL OR {of}.m > 1)"),
            2 => format!("{of}.k IN (SELECT k FROM e WHERE x > 5)"),
            _ => format!("NOT EXISTS (SELECT * FROM d WHERE d.m = {of}.m AND d.x > 10)"),
        });
    }
    let filter = if conditions.is_empty() { String::new() } else { format!(" WHERE {}", conditions.join(" AND ")) };

    let group = |random: &mut Random| {
        let (a, b) = (name(random, count), name(random, count));
        match random.below(12) {
            0..4 => format!("{a}.{}", random.pick(&["k", "m", "k"])),
            4 | 5 => format!("{a}.s"),
            6 => format!("{a}.x % 3"),
            7 => format!("{a}.k + {b}.m"),
            8 => format!("coalesce({a}.m, {b}.k)"),
            9 => format!("{a}.m IS NULL"),
            10 => format!("date_trunc('week', {a}.day)"),
            _ => format!("CASE WHEN {a}.x > 5 THEN {b}.k END"),
        }
    };
    let mut groups: Vec<String> = (0..[0, 1, 1, 1, 2, 2, 3][random.below(7)]).map(|_| group(random)).collect();
    groups.dedup();
    let value = |random: &mut Random| {
        let (a, b) = (name(random, count), name(random, count));
        match random.below(15) {
            12 => format!("coalesce({a}.x, 0) + coalesce({b}.y, 0) - {}.m", name(random, count)),
            13 => format!("{a}.money + {b}.x - coalesce({}.money, 1)", name(random, count)),
            14 => format!("{a}.x * {b}.m + coalesce({}.y, 3)", name(random, count)),
            0..5 => format!("{a}.{}", random.pick(&["x", "y", "money", "m"])),
            5 | 6 => format!("{a}.{} * {b}.{}", random.pick(&["x", "money"]), random.pick(&["x", "y", "m"])),
            7 => format!("{a}.x + {b}.y"),
            8 => format!("coalesce({a}.x, {})", random.below(5)),
            9 => format!("{a}.x::DOUBLE * 0.25::DOUBLE"),
            10 => format!("{a}.x * {b}.m * {}.k", name(random, count)),
            _ => format!("CASE WHEN {a}.x > {b}.x THEN {a}.y END"),
        }
    };
    let aggregate = |random: &mut Random| {
        let only = if random.below(6) == 0 { format!(" FILTER (WHERE {}.x > {})", name(random, count), random.below(20)) } else { String::new() };
        let of = value(random);
        let call = match random.below(16) {
            0..3 => "count(*)".into(),
            3 => format!("count({of})"),
            4..8 => format!("sum({of})"),
            8 | 9 => format!("avg({of})"),
            10 => format!("{}({of})", random.pick(&["min", "max"])),
            11 => format!("{}({}.{})", random.pick(&["min", "max"]), name(random, count), random.pick(&["s", "day"])),
            12 => format!("count(DISTINCT {of})"),
            13 => format!("sum(DISTINCT {}.x)", name(random, count)),
            14 => format!("bool_or({}.x > {}.m)", name(random, count), name(random, count)),
            _ => format!("string_agg(DISTINCT {0}.s, '-' ORDER BY {0}.s)", name(random, count)),
        };
        call + &only
    };
    // One that's only possible with all rows, now and then.
    let mut aggregates: Vec<String> = (0..random.below(5)).map(|_| aggregate(random)).collect();
    if random.below(20) == 0 {
        aggregates.push(format!("median({}.x)", name(random, count)));
    }
    if groups.is_empty() && aggregates.is_empty() {
        aggregates.push("count(*)".into());
    }
    let numbers: Vec<String> = (1..=groups.len()).map(|number| number.to_string()).collect();
    let by = match random.below(8) {
        _ if groups.is_empty() => String::new(),
        0 => format!(" GROUP BY ROLLUP ({})", groups.join(", ")),
        1 => format!(" GROUP BY CUBE ({})", groups.join(", ")),
        _ => format!(" GROUP BY {}", numbers.join(", ")),
    };
    let having = match random.below(8) {
        0 => " HAVING count(*) > 3".into(),
        1 => format!(" HAVING coalesce(sum({}.x), 1) > 0", name(random, count)),
        _ => String::new(),
    };
    format!("SELECT {} FROM {from}{filter}{by}{having}", [groups, aggregates].concat().join(", "))
}

#[test]
fn random_groups() {
    for seed in random::seeds("GROUPED_SEED", "GROUPED_SETS", 1) {
        let mut random = Random(seed);
        let queries: Vec<String> = (0..80).map(|_| random_query(&mut random)).collect();
        compare_rewritten(&format!("grouped-{seed}"), &queries.iter().map(|query| (&query[..], &query[..])).collect::<Vec<_>>());
    }
}

/// An engine for these tests, with little memory.
fn engine_with(optimizer: OptimizerOptions, many_pairs: ManyPairs, spill: SpillOptions, tables: &[(&str, Vec<(&str, MemoryColumn)>)]) -> Engine {
    let joins = JoinOptions { many_pairs, ..Default::default() };
    let mut engine = make_engine(Options { threads: 3, query_memory: 100 << 20, optimizer, joins, spill, record: true, ..Default::default() });
    for (name, columns) in tables {
        engine.add(*name, MemoryTable::new(columns.iter().map(|(name, column)| (name.to_string(), column.clone())).collect()));
    }
    engine
}

fn numbers(rows: i64, of: impl Fn(i64) -> i64) -> MemoryColumn {
    MemoryColumn::int64(&(0..rows).map(of).collect::<Vec<_>>())
}

fn texts(rows: i64, of: impl Fn(i64) -> i64) -> MemoryColumn {
    let texts: Vec<String> = (0..rows).map(|row| format!("the text with the number {}", of(row))).collect();
    MemoryColumn::text(&texts.iter().map(Some).collect::<Vec<_>>())
}

fn groups_first(result: &QueryResult) -> bool {
    is_changed_by(result, Optimization::GroupingFirst)
}

fn has_many_pairs(result: &QueryResult) -> bool {
    has_given_up(result, |why| matches!(why, GaveUp::ManyPairs))
}

/// Ten billion pairs. It would take minutes to make them.
#[test]
fn far_too_many_pairs() {
    const ROWS: i64 = 200_000;
    let table = |name, rows| (name, vec![("k", numbers(rows, |row| row % 4)), ("s", texts(rows, |row| row % 4)), ("x", numbers(rows, |row| row % 10))]);
    let expected: Vec<Vec<Option<i128>>> = (0..4).map(|k| {
        let (rows, sum) = (ROWS as i128 / 4, (0..ROWS).filter(|row| row % 4 == k).map(|row| row % 10).sum::<i64>() as i128);
        vec![Some(k as i128), Some(rows * rows), Some(sum * rows), Some(sum * sum)]
    }).collect();
    // Also if a table is on disk, where most pairs are only made once the other rows have waited for it.
    for is_on_disk in [false, true] {
        let spill = if is_on_disk { all_on_disk(1 << 20) } else { SpillOptions::default() };
        let engine = engine_with(OptimizerOptions::default(), ManyPairs::default(), spill, &[table("a", ROWS), table("b", ROWS), table("few", 2000)]);
        let run = |sql: &str, times: i128| {
            let result = query_in_time(&engine, sql, 60).unwrap_or_else(|error| panic!("{sql}, on disk: {is_on_disk}: {error}"));
            let expected: Vec<Vec<Option<i128>>> = expected.iter().map(|row| row.iter().enumerate().map(|(at, value)| value.map(|value| if at > 0 { value * times } else { value })).collect()).collect();
            assert_eq!(rows(&result), expected, "{sql}");
            assert!(groups_first(&result), "{sql}, on disk: {is_on_disk}: {}", record_of(&result));
            result
        };
        let result = run("SELECT a.k, count(*), sum(b.x), sum(a.x * b.x) FROM a JOIN b ON b.k = a.k GROUP BY a.k ORDER BY 1", 1);
        assert!(!has_many_pairs(&result));
        // Nobody knows how many different texts there are. So that's only found out while they are joined.
        let result = run("SELECT right(a.s, 1)::BIGINT, count(*), sum(b.x), sum(a.x * b.x) FROM a JOIN b ON b.s = a.s GROUP BY a.s ORDER BY 1", 1);
        assert!(has_many_pairs(&result));
        assert_eq!(!waited_for(&result).is_empty(), is_on_disk, "whether rows have waited");
        // Each row of the last table has 25 million pairs, so a batch of them would take a minute.
        let result = run("SELECT right(a.s, 1)::BIGINT, count(*), sum(b.x), sum(a.x * b.x) FROM a JOIN b ON b.s = a.s JOIN few ON few.s = a.s GROUP BY a.s ORDER BY 1", 500);
        assert!(has_many_pairs(&result));
    }
}

/// A value that fails before the join, although it doesn't matter after it.
#[test]
fn values_that_only_fail_in_groups() {
    const LARGE: i64 = 1 << 62;
    let columns = |rows: &[[i64; 2]]| vec![("k", MemoryColumn::int64(&rows.iter().map(|row| row[0]).collect::<Vec<_>>())), ("x", MemoryColumn::int64(&rows.iter().map(|row| row[1]).collect::<Vec<_>>()))];
    let words = |rows: &[(i64, &str)]| vec![("k", MemoryColumn::int64(&rows.iter().map(|row| row.0).collect::<Vec<_>>())), ("s", MemoryColumn::text(&rows.iter().map(|row| Some(row.1)).collect::<Vec<_>>()))];
    let tables = [
        // The sum of 3 is too large, but it has no match. The one of 1 is 0 for any number of matches, but some of it isn't.
        ("a", columns(&[[1, LARGE], [1, -LARGE], [3, LARGE], [3, LARGE], [3, LARGE], [2, 5]])),
        ("b", columns(&[[1, 10], [1, 20], [1, 30], [2, 40]])),
        ("w", words(&[(1, "7"), (1, "8"), (2, "9"), (3, "none")])),
    ];
    let mut others = vec![];
    for seed in 0..8 {
        let engine = engine_with(OptimizerOptions { grouping: GroupingTables::Always(seed), ..Default::default() }, ManyPairs::default(), SpillOptions::default(), &tables);
        for (sql, expected) in [
            ("SELECT a.k, sum(a.x), count(*) FROM a JOIN b ON b.k = a.k GROUP BY a.k ORDER BY 1", vec![[1, 0, 6], [2, 5, 1]]),
            ("SELECT a.k, sum(w.s::BIGINT), count(*) FROM a JOIN b ON b.k = a.k JOIN w ON w.k = b.k GROUP BY a.k ORDER BY 1", vec![[1, 90, 12], [2, 9, 1]]),
        ] {
            let result = engine.query(sql).unwrap_or_else(|error| panic!("{sql}: {error}"));
            assert_eq!(rows(&result), expected.iter().map(|row| row.map(Some).to_vec()).collect::<Vec<_>>(), "{sql} with {seed}");
            others.push(has_given_up(&result, |why| matches!(why, GaveUp::Failed(_))));
        }
        let error = engine.query("SELECT sum(a.x) FROM a JOIN b ON b.k = a.k - 2").unwrap_err();
        assert_eq!(error.to_string(), engine.query("SELECT sum(x) FROM a WHERE k = 3").unwrap_err().to_string());
    }
    assert!(others.contains(&true));
}

/// A query that groups two tables is filtered by a third one. Then it's the same as the query that it's for, and without anything that stops it, its tables would be grouped again, and so on.
#[test]
fn the_same_tables_only_once() {
    crate::subqueries::compare_fixed("grouped-again", &[
        "SELECT DISTINCT l.k, a.x FROM (SELECT k, max(m) AS m FROM b GROUP BY k) AS l LEFT JOIN a ON a.k = l.k AND a.m = l.m JOIN (SELECT k, max(x) AS x FROM c GROUP BY k) AS f ON f.k = l.k AND f.x = coalesce(a.x, 0)",
        "SELECT DISTINCT l.k, a.x, a.money FROM (SELECT k, max(m) AS m FROM b GROUP BY k) AS l LEFT JOIN a ON a.k = l.k JOIN (SELECT m, max(k) AS k FROM c GROUP BY m) AS f ON f.k = l.k AND f.m = coalesce(a.m, 0)",
        "SELECT l.k, a.x, count(*) FROM (SELECT k, max(m) AS m FROM b GROUP BY k) AS l JOIN a ON a.k = l.k JOIN (SELECT k, max(x) AS x FROM c GROUP BY k) AS f ON f.k = l.k GROUP BY l.k, a.x",
    ]);
}

/// Whatever the reason is why tables are grouped again and again, the query runs without that in the end.
#[test]
fn at_most_so_often() {
    let table = |name, different: i64| (name, vec![("k", numbers(300, |row| row % 4)), ("x", numbers(300, |row| row % different))]);
    let tables = [table("a", 7), table("b", 11), table("c", 13)];
    let sql = "SELECT count(*), sum(n), min(n), max(n) FROM (SELECT a.x, b.x AS y, c.x AS z, count(*) AS n FROM a JOIN b ON b.k = a.k JOIN c ON c.k = a.k GROUP BY a.x, b.x, c.x)";
    let run = |optimizer: OptimizerOptions| engine_with(optimizer, ManyPairs::default(), SpillOptions::default(), &tables).query(sql).unwrap();
    let expected = rows(&run(OptimizerOptions { without: [Optimization::GroupingFirst].into(), ..Default::default() }));
    let stopped = (0..8).flat_map(|seed| [1, 2].map(|most| (seed, most))).map(|(seed, most)| {
        let result = run(OptimizerOptions { grouping: GroupingTables::Always(seed), most_grouped: Some(most), ..Default::default() });
        assert_eq!(rows(&result), expected, "{most} times with {seed}");
        has_given_up(&result, |why| matches!(why, GaveUp::GroupedTooOften))
    });
    assert!(stopped.collect::<Vec<bool>>().contains(&true));
}

/// Every row of a table would be a group of its own, which nobody knows before. Then the other one is grouped instead.
#[test]
fn too_many_groups() {
    const ROWS: i64 = 20_000;
    let table = |name, different: i64| (name, vec![("k", numbers(ROWS, |row| row % 4)), ("s", texts(ROWS, |row| row % different))]);
    let engine = engine_with(OptimizerOptions::default(), ManyPairs::default(), SpillOptions::default(), &[table("few", 20), table("many", ROWS)]);
    let in_vain = [("few", "many"), ("many", "few")].map(|(a, b)| {
        let result = engine.query(&format!("SELECT count(*), sum(n), min(n), max(n) FROM (SELECT a.s, b.s AS t, count(*) AS n FROM {a} AS a JOIN {b} AS b ON b.k = a.k GROUP BY a.s, b.s)")).unwrap();
        // Each text of the many ones has 5 of the few ones, which come 1,000 times each.
        assert_eq!(rows(&result), [[5 * ROWS as i128, 5000 * ROWS as i128, 1000, 1000].map(Some).to_vec()]);
        assert!(groups_first(&result));
        has_given_up(&result, |why| matches!(why, GaveUp::TooManyGroups))
    });
    assert!(in_vain.contains(&true));
}

/// If both sides turn out to have too many groups, all pairs are made after all. Conditions like `a.x < b.x` leave so few of them that nothing has to be tried.
#[test]
fn too_many_groups_on_both_sides() {
    const ROWS: i64 = 12_000;
    let table = |name| (name, vec![("k", numbers(ROWS, |row| row % 4)), ("s", texts(ROWS, |row| row)), ("x", numbers(ROWS, |row| row))]);
    let engine = engine_with(OptimizerOptions::default(), ManyPairs::default(), SpillOptions::default(), &[table("a"), table("b")]);
    let result = engine.query("SELECT max(length(a.s || b.s)), count(*) FROM a JOIN b ON b.k = a.k").unwrap();
    assert_eq!(rows(&result)[0][1], Some((ROWS * ROWS / 4) as i128));
    let failed = details(&result).filter(|detail| matches!(detail, Detail::Planner(Decision::GaveUp { why: GaveUp::TooManyGroups, .. }))).count();
    assert_eq!(failed, 2, "{}", record_of(&result));
    let result = engine.query("SELECT a.k, count(*) FROM a JOIN b ON b.k = a.k AND b.x > a.x AND b.x <= a.x + 8 GROUP BY a.k ORDER BY 1").unwrap();
    assert!(!groups_first(&result));
    assert_eq!(rows(&result)[0], [Some(0), Some(2 * ROWS as i128 / 4 - 3)]);
}

/// Two outer joins that multiply each other. Each ticket only belongs to a single customer, which nobody knows before. So there are far fewer groups than there could be.
#[test]
fn keys_that_belong_together() {
    const ROWS: i64 = 200_000;
    let sales = |name| (name, vec![("customer", numbers(ROWS, |row| row % 1000)), ("ticket", numbers(ROWS, |row| row % 3000)), ("x", numbers(ROWS, |row| row % 7))]);
    let tables = [("customers", vec![("id", numbers(1001, |row| row))]), sales("online"), sales("shops")];
    let engine = engine_with(OptimizerOptions::default(), ManyPairs::default(), SpillOptions::default(), &tables);
    let result = engine.query("SELECT id, count(DISTINCT o.ticket), count(DISTINCT s.ticket), count(*), sum(o.x) FROM customers LEFT JOIN online AS o ON o.customer = id LEFT JOIN shops AS s ON s.customer = id GROUP BY id ORDER BY id").unwrap();
    assert!(groups_first(&result) && !has_given_up(&result, |why| matches!(why, GaveUp::TooManyGroups)));
    let rows = rows(&result);
    let sum = |customer: i64| (0..ROWS).filter(|row| row % 1000 == customer).map(|row| row % 7).sum::<i64>() as i128 * 200;
    assert_eq!(rows.len(), 1001);
    assert_eq!(rows[17], [17, 3, 3, 40_000, sum(17)].map(Some));
    assert_eq!(rows[1000], [Some(1000), Some(0), Some(0), Some(1), None]);
}

/// Joins that stop after some pairs, because there will be far more. Everything that they have read has to be there again then, also if a table can only be read once.
#[test]
fn stopping_and_starting_again() {
    const ROWS: i64 = 12_000;
    let column = |name: &str, factor: i64| TestColumn::new(name, Type::Int64, (0..ROWS).map(|row| Some(row * factor % 7)).collect(), false);
    let mut texts = column("s", 1);
    (texts.ty, texts.texts) = (Type::Text, (0..7).map(|number| format!("the text with the number {number}")).collect());
    let columns = [texts, column("x", 3)];
    let many_pairs = ManyPairs { enough: 100_000, far_more: 8, far_longer: 0.0 };
    let engine = |without: &[Optimization]| {
        let optimizer = OptimizerOptions { without: without.iter().copied().collect(), ..Default::default() };
        make_engine(Options { threads: 3, optimizer, joins: JoinOptions { many_pairs, ..Default::default() }, record: true, ..Default::default() })
    };
    let [mut once, mut usual, mut without] = [engine(&[]), engine(&[]), engine(&[Optimization::GroupingFirst])];
    let files = ["a", "b"].map(|name| {
        [&mut usual, &mut without].into_iter().for_each(|engine| engine.add(name, table(&columns)));
        add_once(&mut once, name, &columns, true, &mut Random(3))
    });
    let sql = "SELECT a.s, count(*), sum(b.x), avg(a.x * b.x) FROM a JOIN b ON b.s = a.s GROUP BY a.s";
    let expected = cells(&without.query(sql).unwrap());
    for (name, engine) in [("usual", &usual), ("once", &once)] {
        files.iter().for_each(|file| file.start());
        let ours = engine.query(sql).unwrap_or_else(|error| panic!("{name}: {error}"));
        assert!(has_many_pairs(&ours) && groups_first(&ours), "{name}");
        check_any_order(name, &ours, &expected);
    }
    // The first try hasn't written anything to the file.
    let directory = Directory::new("grouped-first");
    let path = directory.0.join("groups.csv");
    let statement = format!("COPY ({sql} ORDER BY 1) TO '{}'", path.display());
    let count = usual.query(&statement).unwrap();
    assert!(has_many_pairs(&count));
    assert_eq!(rows(&count), [[Some(7)]]);
    assert_eq!(std::fs::read_to_string(path).unwrap().lines().count(), 8);
}

/// Multiplying a float with the number of rows is as exact as adding it up that often, and `NaN` and infinity stay what they are. The same goes for decimals that need more than 64 bits.
#[test]
fn numbers_of_all_sizes() {
    let floats = "(VALUES (0, 1e15::DOUBLE), (0, -3.25), (0, 1e-9), (0, 7e14), (1, 'nan'::DOUBLE), (1, 5.5), (2, 'inf'::DOUBLE), (2, -1), (3, 'inf'::DOUBLE), (3, '-inf'::DOUBLE), (4, 1e300), (4, -3e299), (5, NULL), (6, 0.1), (6, 0.2)) AS a(k, x)";
    let decimals = "(VALUES (0, 9999999999999999.99), (0, 9999999999999999.98), (1, -9999999999999999.99), (1, 0.01), (2, NULL), (3, 0.05), (3, 0.06)) AS a(k, x)";
    let others = "(SELECT i % 7 AS k, i % 5 AS y, (i % 3)::DECIMAL(9, 2) / 1 AS z FROM range(1000) AS r(i)) AS b";
    let sql = [
        format!("SELECT a.k, count(*), count(x), sum(x), avg(x), min(x), max(x), sum(x * y) FROM {floats} JOIN {others} ON b.k = a.k GROUP BY a.k"),
        format!("SELECT count(*), sum(x), avg(x) FROM {floats} JOIN {others} ON b.k = a.k WHERE a.k IN (0, 4, 6)"),
        format!("SELECT b.k, count(*), sum(x), avg(x) FROM {others} LEFT JOIN {floats} ON b.k = a.k + 1 GROUP BY b.k"),
        format!("SELECT a.k, count(*), count(x), sum(x), avg(x), min(x), max(x), sum(x * y) FROM {decimals} JOIN {others} ON b.k = a.k GROUP BY a.k"),
        format!("SELECT count(*), sum(x), avg(x), sum(y), avg(y) FROM {decimals} JOIN {others} ON b.k = a.k WHERE a.k <> 1"),
        // Nothing has a match.
        format!("SELECT count(*), count(x), sum(x), avg(x), min(x), count(DISTINCT x) FROM {decimals} JOIN {others} ON b.k = a.k + 100"),
        format!("SELECT count(*), sum(y), avg(y), max(x) FROM {floats} JOIN {others} ON b.k = a.k AND b.y > 100"),
    ];
    let expected = expected("", &sql);
    for seed in 0..6 {
        for only_large_decimals in [false, true] {
            let optimizer = OptimizerOptions { grouping: GroupingTables::Always(seed), only_large_decimals, ..Default::default() };
            let engine = engine_with(optimizer, ManyPairs::default(), SpillOptions::default(), &[]);
            for (sql, expected) in sql.iter().zip(&expected) {
                let ours = engine.query(sql).unwrap_or_else(|error| panic!("{sql}: {error}"));
                assert!(groups_first(&ours), "{sql}");
                check_any_order(sql, &ours, expected);
            }
        }
    }
}
