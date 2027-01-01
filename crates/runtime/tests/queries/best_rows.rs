//! Aggregates that return something of the best row of each group, such as `arg_max` and `first`, compared with DuckDB.
//!
//! There, any of several rows with the same key can win. So it gets them with an order instead, which ends with the number of the row. And `count_if` is null there if
//! all values are.

use crate::{common::*, memory::table, parquet_writer::{Contents, write}, random_files::InMemory, subqueries::compare_rewritten};
use compiler::Error;
use runtime::{Engine, Filtering, GroupOptions, Optimization, OptimizerOptions, Options, Storage, Strategy, Type};
use std::sync::Arc;

/// A call, and what's the same in DuckDB.
fn random_call(columns: &[TestColumn], random: &mut Random) -> (String, String) {
    let value = random.pick(columns).name.clone();
    // Values that have to be calculated are only calculated for the best row.
    let numbers: Vec<&TestColumn> = columns.iter().filter(|column| column.ty == Type::Int32 && !column.name.starts_with("extreme")).collect();
    let value = match random.below(8) {
        0 if !numbers.is_empty() => format!("{}::BIGINT + 1", random.pick(&numbers).name),
        1 if numbers.len() > 1 => format!("coalesce({}::BIGINT * 2, {})", random.pick(&numbers).name, random.pick(&numbers).name),
        2 => format!("coalesce({value}::VARCHAR || '!', 'nothing at all')"),
        _ => value,
    };
    let by = random.pick(columns).name.clone();
    // 0 and -0 are equal, so either of them can be in a list.
    let without_sign = |value: String| if ["float", "double"].iter().any(|ty| value.contains(ty)) && !value.contains("VARCHAR") { format!("abs({value})") } else { value };
    let filter = random.pick(&["", "", "", "id % 3 = 1", "small32_some > 20"]);
    let (only, and) = if filter.is_empty() { (String::new(), String::new()) } else { (format!(" FILTER (WHERE {filter})"), format!(" AND {filter}")) };
    match random.below(10) {
        // The first ones of several. With a few, threads only keep these.
        8 => {
            let (count, name) = (*random.pick(&[1, 2, 3, 20, 1000, 1001, 5000]), random.pick(&["arg_max", "arg_min", "max_by"]));
            let (value, direction) = (without_sign(value), if *name == "arg_min" { "" } else { " DESC" });
            (format!("{name}({value}, {by}, {count}){only}"), format!("(array_agg({value} ORDER BY {by}{direction}, id) FILTER (WHERE {value} IS NOT NULL AND {by} IS NOT NULL{and}))[1:{count}]"))
        }
        9 => {
            let count = *random.pick(&[1, 2, 3, 20, 1000, 1001, 5000]);
            let (name, direction) = *random.pick(&[("max", " DESC"), ("min", "")]);
            let (value, distinct) = (without_sign(value), *random.pick(&["", "", "DISTINCT "]));
            (format!("{name}({distinct}{value}, {count}){only}"), format!("(array_agg({distinct}{value} ORDER BY {value}{direction}) FILTER (WHERE {value} IS NOT NULL{and}))[1:{count}]"))
        }
        kind @ 0..=3 => {
            let (name, direction) = [("arg_max", " DESC"), ("max_by", " DESC"), ("arg_min", ""), ("min_by", "")][kind];
            (format!("{name}({value}, {by}){only}"), format!("first({value} ORDER BY {by}{direction}, id) FILTER (WHERE {value} IS NOT NULL AND {by} IS NOT NULL{and})"))
        }
        4 => {
            let name = random.pick(&["first", "last", "any_value"]);
            (format!("{name}({value}){only}"), format!("{name}({value} ORDER BY id){only}"))
        }
        _ => {
            let name = random.pick(&["first", "last", "any_value"]);
            let key = |by: &str, random: &mut Random| format!("{by}{}{}", random.pick(&["", " DESC"]), random.pick(&["", " NULLS FIRST", " NULLS LAST"]));
            let mut keys = key(&by, random);
            if random.below(2) == 0 {
                keys += &format!(", {}", key(&random.pick(columns).name.clone(), random));
            }
            (format!("{name}({value} ORDER BY {keys}){only}"), format!("{name}({value} ORDER BY {keys}, id){only}"))
        }
    }
}

fn random_query(columns: &[TestColumn], random: &mut Random) -> (String, String) {
    let some: Vec<TestColumn> = (0..2 + random.below(5)).map(|_| random.pick(columns).clone()).collect();
    let calls: Vec<(String, String)> = (0..1 + random.below(4)).map(|_| random_call(&some, random)).collect();
    let mut keys: Vec<String> = (0..random.below(3)).map(|_| random.pick(columns).name.clone()).collect();
    if random.below(4) == 0 {
        keys = vec![random.pick(&["id % 700", "id // 3", "id"]).to_string()];
    }
    let other = random.pick(columns).name.clone();
    let others = random.pick(&["".to_string(), "".into(), "count(*)".into(), format!("count(DISTINCT {other}), max({other})"), format!("max({other}), min(id), count({other})"), "median(id), string_agg(id, ',')".into()]).clone();
    let filter = random.pick(&["", "", " WHERE id % 5 <> 1", " WHERE small32_some > 20", " WHERE id < 0"]);
    let group = if keys.is_empty() { String::new() } else { format!(" GROUP BY {}", keys.join(", ")) };
    let having = if random.below(6) == 0 { format!(" HAVING {} IS NOT NULL", "{}") } else { String::new() };
    let query = |calls: Vec<&String>, others: &str| {
        let items: Vec<&str> = keys.iter().chain(calls.iter().copied()).map(|item| &item[..]).chain(Some(others).filter(|others| !others.is_empty())).collect();
        format!("SELECT {} FROM t{filter}{group}{}", items.join(", "), having.replace("{}", calls[0]))
    };
    (query(calls.iter().map(|call| &call.0).collect(), &others), query(calls.iter().map(|call| &call.1).collect(), &others.replace("string_agg(id, ',')", "string_agg(id, ',' ORDER BY id)")))
}

/// Of all types, by all types, and next to other aggregates. The keys can have any number of groups.
#[test]
fn random_groups() {
    let mut compared = 0;
    for seed in random::seeds("BEST_SEED", "BEST_TABLES", 6) {
        let mut random = Random(seed);
        let rows = *random.pick(&[0, 1, 2, 300, 3000, 9000]);
        let mut columns = columns(rows, seed);
        columns.push(TestColumn::new("id", Type::Int64, (0..rows as i64).map(Some).collect(), false));
        let directory = Directory::new(&format!("best-of-groups-{seed}"));
        let setup = create_table(&columns, &directory.0);
        let (queries, others): (Vec<String>, Vec<String>) = (0..60).map(|_| random_query(&columns, &mut random)).unzip();
        let expected = expected(&setup, &others);
        for (name, mut engine) in grouping_engines() {
            engine.add("t", table(&columns));
            for (query, expected) in queries.iter().zip(&expected) {
                check(&format!("{name}, seed {seed}: {query}"), engine.query(query), expected);
                compared += 1;
            }
        }
    }
    println!("compared {compared} results");
}

/// Other names, and all that can be around them.
#[test]
fn within_others() {
    compare_rewritten("best-rows", &[
        ("SELECT k, arg_max(id, x), arg_min(id, x) FROM a GROUP BY k", "SELECT k, first(id ORDER BY x DESC, id) FILTER (WHERE x IS NOT NULL), first(id ORDER BY x, id) FILTER (WHERE x IS NOT NULL) FROM a GROUP BY k"),
        ("SELECT argMax(s, id), argMin(s, id), max_by(x, id), min_by(x, id), arbitrary(id) FROM a", "SELECT arg_max(s, id), arg_min(s, id), max_by(x, id), min_by(x, id), first(id ORDER BY id) FROM a"),
        ("SELECT k, bool_and(x > 5), bool_or(x > 5), every(x > 5), count_if(x > 5) FROM a GROUP BY k", "SELECT k, bool_and(x > 5), bool_or(x > 5), bool_and(x > 5), count(CASE WHEN x > 5 THEN 1 END) FROM a GROUP BY k"),
        ("SELECT bool_and(x > 5) FILTER (WHERE k > 1), bool_or(NULL), count_if(x > 5) FILTER (WHERE k > 1), countif(NULL) FROM a", "SELECT bool_and(x > 5) FILTER (WHERE k > 1), bool_or(NULL), count(CASE WHEN x > 5 THEN 1 END) FILTER (WHERE k > 1), 0 FROM a"),
        ("SELECT bool_and(x > 5), count_if(x > 5), arg_max(id, x), first(x), any_value(x) FROM a WHERE id < 0", "SELECT bool_and(x > 5), 0, arg_max(id, x), first(x), any_value(x) FROM a WHERE id < 0"),
        ("SELECT k, bool_or(DISTINCT x > 5), arg_max(DISTINCT s, id), any_value(DISTINCT id) FROM a GROUP BY k", "SELECT k, bool_or(x > 5), arg_max(s, id), first(id ORDER BY id) FROM a GROUP BY k"),
        // Of several tables, where any of several rows can come first, so the order says which.
        ("SELECT a.k, arg_max(b.id, b.id * 1000 + a.id), first(a.s ORDER BY a.id, b.id), last(b.s ORDER BY a.id, b.id) FROM a JOIN b ON a.k = b.k GROUP BY a.k", "SELECT a.k, arg_max(b.id, b.id * 1000 + a.id), first(a.s ORDER BY a.id, b.id), last(b.s ORDER BY a.id, b.id) FROM a JOIN b ON a.k = b.k GROUP BY a.k"),
        ("SELECT a.id, arg_max(b.s, b.id) FROM a LEFT JOIN b ON a.k = b.k GROUP BY a.id", "SELECT a.id, arg_max(b.s, b.id) FROM a LEFT JOIN b ON a.k = b.k GROUP BY a.id"),
        ("SELECT id, (SELECT arg_max(b.s, b.id) FROM b WHERE b.k = a.k) FROM a", "SELECT id, (SELECT arg_max(b.s, b.id) FROM b WHERE b.k = a.k) FROM a"),
        ("SELECT id, (SELECT first(b.id ORDER BY b.x DESC, b.id) FROM b WHERE b.k < a.k) FROM a", "SELECT id, (SELECT first(b.id ORDER BY b.x DESC, b.id) FROM b WHERE b.k < a.k) FROM a"),
        // Of several sets of keys, and of groups.
        ("SELECT k, m, arg_max(s, id), first(x), count(DISTINCT x) FROM a GROUP BY ROLLUP (k, m)", "SELECT k, m, arg_max(s, id), first(x ORDER BY id), count(DISTINCT x) FROM a GROUP BY ROLLUP (k, m)"),
        ("SELECT k, m, last(s), sum(x) FROM a GROUP BY CUBE (k, m)", "SELECT k, m, last(s ORDER BY id), sum(x) FROM a GROUP BY CUBE (k, m)"),
        ("SELECT m, arg_max(n, k), arg_max(t, k), arg_min(k, n * 1000 + k) FROM (SELECT k, m, count(*) AS n, max(s) AS t FROM a WHERE k IS NOT NULL GROUP BY k, m) AS g GROUP BY m", "SELECT m, arg_max(n, k), arg_max(t, k), arg_min(k, n * 1000 + k) FROM (SELECT k, m, count(*) AS n, max(s) AS t FROM a WHERE k IS NOT NULL GROUP BY k, m) AS g GROUP BY m"),
        ("SELECT m, arg_max(upper(t) || '!', k) FROM (SELECT k, m, max(s) AS t FROM a WHERE k IS NOT NULL GROUP BY k, m) AS g GROUP BY m", "SELECT m, arg_max(upper(t) || '!', k) FROM (SELECT k, m, max(s) AS t FROM a WHERE k IS NOT NULL GROUP BY k, m) AS g GROUP BY m"),
        ("SELECT k, first(id), last(id) FROM a GROUP BY k HAVING first(id) < 20 ORDER BY last(id) DESC LIMIT 3", "SELECT k, first(id ORDER BY id), last(id ORDER BY id) FROM a GROUP BY k HAVING first(id ORDER BY id) < 20 ORDER BY last(id ORDER BY id) DESC LIMIT 3"),
        ("SELECT first(id) FROM (SELECT * FROM a UNION ALL SELECT * FROM b) AS t WHERE x > 5", "SELECT coalesce((SELECT id FROM a WHERE x > 5 ORDER BY id LIMIT 1), (SELECT id FROM b WHERE x > 5 ORDER BY id LIMIT 1))"),
        // Lists, JSON and rows without any value.
        ("SELECT k, arg_max(l, id), first(l), arg_max(id, l) FROM (SELECT k, m, id, [x, m, NULL] AS l FROM a) AS t GROUP BY k", "SELECT k, arg_max(l, id), first(l ORDER BY id), first(id ORDER BY l DESC, id) FROM (SELECT k, m, id, [x, m, NULL] AS l FROM a) AS t GROUP BY k"),
        ("SELECT k, arg_max((j->>'v')::INTEGER, id), arg_max(j->'v', id) FROM (SELECT k, id, ('{\"v\": ' || id || '}')::JSON AS j FROM a) AS t GROUP BY k", "SELECT k, max(id), max(id)::VARCHAR::JSON FROM a GROUP BY k"),
        ("SELECT k, arg_max(NULL, id), arg_max(id, NULL), first(NULL), arg_max(5, x) FROM a GROUP BY k", "SELECT k, NULL, NULL, NULL, CASE WHEN count(x) > 0 THEN 5 END FROM a GROUP BY k"),
        ("SELECT k, max(l, 2), min({'a': x, 'b': id}, 2), arg_max({'a': x, 'b': s}, id, 2) FROM (SELECT k, id, x, s, [x, m] AS l FROM a) GROUP BY k", "SELECT k, max(l, 2), min({'a': x, 'b': id}, 2), arg_max({'a': x, 'b': s}, id, 2) FROM (SELECT k, id, x, s, [x, m] AS l FROM a) GROUP BY k"),
        ("SELECT k, unnest(max(id, 2)), len(min(id, 3)), max(id, 3)[2] FROM a GROUP BY k", "SELECT k, unnest(max(id, 2)), len(min(id, 3)), max(id, 3)[2] FROM a GROUP BY k"),
        ("SELECT k, m, max(id, 2), count(*) FROM a GROUP BY ROLLUP (k, m)", "SELECT k, m, max(id, 2), count(*) FROM a GROUP BY ROLLUP (k, m)"),
        ("SELECT id, (SELECT max(b.id, 2) FROM b WHERE b.k = a.k) FROM a", "SELECT id, (SELECT max(b.id, 2) FROM b WHERE b.k = a.k) FROM a"),
        ("SELECT array_agg(id ORDER BY k, id LIMIT 3), array_agg(DISTINCT id ORDER BY id LIMIT 4) FROM a", "SELECT array_agg(id ORDER BY k, id)[1:3], array_agg(DISTINCT id ORDER BY id)[1:4] FROM a"),
        // As window functions. In a frame, these are the same as `first_value` and so on.
        ("SELECT id, arg_max(s, id) OVER (PARTITION BY k), first(id) OVER (PARTITION BY k), arg_min(x, id) OVER (), any_value(x) OVER (PARTITION BY k) FROM a", "SELECT id, arg_max(s, id) OVER (PARTITION BY k), min(id) OVER (PARTITION BY k), arg_min(x, id) OVER (), first_value(x IGNORE NULLS) OVER (PARTITION BY k ORDER BY id ROWS BETWEEN UNBOUNDED PRECEDING AND UNBOUNDED FOLLOWING) FROM a"),
        ("SELECT id, first(x) OVER w, last(x) OVER w, any_value(x) OVER w FROM a WINDOW w AS (PARTITION BY k ORDER BY id ROWS 3 PRECEDING)", "SELECT id, first_value(x) OVER w, last_value(x) OVER w, first_value(x IGNORE NULLS) OVER w FROM a WINDOW w AS (PARTITION BY k ORDER BY id ROWS 3 PRECEDING)"),
        ("SELECT id, first(x) OVER w, last(x) OVER w, bool_or(x > 5) OVER w, count_if(x > 5) OVER w FROM a WINDOW w AS (PARTITION BY k ORDER BY id)", "SELECT id, first_value(x) OVER w, last_value(x) OVER w, bool_or(x > 5) OVER w, count(CASE WHEN x > 5 THEN 1 END) OVER w FROM a WINDOW w AS (PARTITION BY k ORDER BY id)"),
        ("SELECT id, first(x ORDER BY id DESC) OVER (PARTITION BY k) FROM a", "SELECT id, last_value(x) OVER (PARTITION BY k ORDER BY id ROWS BETWEEN UNBOUNDED PRECEDING AND UNBOUNDED FOLLOWING) FROM a"),
        ("SELECT k, first(id ORDER BY id) FROM (SELECT k, id, first(x) OVER (PARTITION BY m ORDER BY id) AS n FROM a) AS t WHERE n > 1 GROUP BY k", "SELECT k, min(id) FROM (SELECT k, id, first_value(x) OVER (PARTITION BY m ORDER BY id) AS n FROM a) AS t WHERE n > 1 GROUP BY k"),
    ]);
}

#[test]
fn unsupported_calls() {
    let mut engine = engine();
    engine.add("t", table(&[TestColumn::new("a", Type::Int64, vec![Some(1)], false)]));
    let error = |sql: &str| match engine.query(sql) {
        Err(runtime::Error::Compiler(Error::Unsupported(reason))) => reason,
        other => panic!("{sql}: {:?}", other.err()),
    };
    for (item, reason) in [
        ("arg_max(a)", "needs a value, and another one"),
        ("arg_max(a, a, 0)", "from 1 to 999,999"),
        ("max(a, a)", "from 1 to 999,999"),
        ("string_agg(a, ',' LIMIT 3)", "LIMIT 3"),
        ("arg_max(a, a ORDER BY a)", "needs a value, and another one"),
        ("first(a, a)", "needs a single value"),
        ("first(*)", "needs a single value"),
        ("bool_and(a)", "`a` as a condition"),
        ("count_if(DISTINCT a > 1)", "count_if(DISTINCT a > 1)"),
        ("arg_max(a, a) OVER (ORDER BY a)", "only possible for whole partitions"),
        ("first(a ORDER BY a) OVER (ORDER BY a)", "only possible for whole partitions"),
    ] {
        let given = error(&format!("SELECT {item} FROM t"));
        assert!(given.contains(reason), "{item}: {given}");
    }
}

/// Rows that aren't better skip a part of the loop, but what comes after it still needs their values.
#[test]
fn what_comes_after_worse_rows() {
    use runtime::{MemoryColumn, MemoryTable};
    let (rows, text) = (0..50, |row: i64| format!("a longer text number {row}"));
    let numbers = |number: &dyn Fn(i64) -> i64| MemoryColumn::int64(&rows.clone().map(number).collect::<Vec<_>>());
    let texts: Vec<Option<String>> = rows.clone().map(|row| Some(text(row))).collect();
    let mut engine = engine();
    let columns = [("k", numbers(&|row| row % 3)), ("v", numbers(&|row| row * 7 % 50)), ("w", numbers(&|row| row)), ("s", MemoryColumn::text(&texts))];
    engine.add("t", MemoryTable::new(columns.map(|(name, column)| (name.to_string(), column)).into()));
    // The functions of text have several blocks of their own.
    let columns = "k, arg_max(substring(s, 3, 30), v), arg_max(substring(s, 5, 40), w), sum(w), sum(v)";
    for from in ["t", "(SELECT k, v, w, s, count(*) FROM t GROUP BY k, v, w, s)"] {
        let result = engine.query(&format!("SELECT {columns} FROM {from} GROUP BY k ORDER BY k")).unwrap();
        let found: Vec<Vec<String>> = result.rows.iter().map(|row| row.map(|value| value.unwrap().to_string()).collect()).collect();
        let expected = (0..3).map(|key| {
            let of_key = || rows.clone().filter(move |row| row % 3 == key);
            let best = of_key().max_by_key(|row| row * 7 % 50).unwrap();
            let sums = [of_key().sum::<i64>(), of_key().map(|row| row * 7 % 50).sum()];
            vec![key.to_string(), text(best)[2..].to_string(), text(of_key().max().unwrap())[4..].to_string(), sums[0].to_string(), sums[1].to_string()]
        });
        assert_eq!(found, expected.collect::<Vec<_>>(), "{from}");
    }
}

/// Values that can fail, or that come from parsing a text, for which there's also the address of an error.
#[test]
fn values_that_can_fail() {
    use runtime::{MemoryColumn, MemoryTable};
    let texts: Vec<Option<String>> = (0..50).map(|row| Some(if row == 13 { "not a number, but long".into() } else { format!("{}", 1_000_000_000_000i64 + row) })).collect();
    let numbers = |number: &dyn Fn(i64) -> i64| MemoryColumn::int64(&(0..50).map(number).collect::<Vec<_>>());
    let columns = [("k", numbers(&|row| row % 3)), ("w", numbers(&|row| row)), ("s", MemoryColumn::text(&texts))];
    let mut engine = engine();
    engine.add("t", MemoryTable::new(columns.map(|(name, column)| (name.to_string(), column)).into()));
    let run = |columns: &str, end: &str| -> Result<Vec<Vec<String>>, String> {
        let result = engine.query(&format!("SELECT {columns} FROM t {end}")).map_err(|error| error.to_string())?;
        Ok(result.rows.iter().map(|row| row.map(|value| value.map_or("NULL".into(), |value| value.to_string())).collect()).collect())
    };
    // The condition is never true, but that isn't known before.
    let within = "CASE WHEN k * k = 3 AND arg_max(w * 4611686018427387904, w) > 3 THEN 1 END";
    assert_eq!(run(within, "GROUP BY k").unwrap(), [["NULL"], ["NULL"], ["NULL"]]);
    let too_large = "the result of a calculation or a cast is out of range for its type";
    assert_eq!(run(&format!("{within}, arg_max(w * 4611686018427387904, w)"), "GROUP BY k").unwrap_err(), too_large);

    let parsed = "arg_max(CASE WHEN s::BIGINT > 1000000000048 THEN s || '!' ELSE substring(s, 1, 14) END, w)";
    assert_eq!(run(parsed, "WHERE w <> 13 GROUP BY k ORDER BY k").unwrap(), [["1000000000048"], ["1000000000049!"], ["1000000000047"]]);
    assert_eq!(run(&format!("arg_max(CASE WHEN TRY_CAST(s AS BIGINT) IS NULL THEN 'none' ELSE s END, w), {parsed}"), "WHERE w <> 13 GROUP BY k ORDER BY k").unwrap()[1], ["1000000000049", "1000000000049!"]);
    assert!(run(parsed, "WHERE w <= 13 GROUP BY k").unwrap_err().contains("cannot convert 'not a number, but long' to BIGINT"));
}

/// A better row can come again and again, and its text has to be copied each time. That must not take more and more memory.
#[test]
fn texts_that_are_replaced_all_the_time() {
    use runtime::{MemoryColumn, MemoryTable};
    const ROWS: usize = 300_000;
    let texts: Vec<Option<String>> = (0..ROWS).map(|row| Some(format!("{row} is the number of this row, {}", "and so on ".repeat(row % 10)))).collect();
    let numbers = |number: &dyn Fn(usize) -> i64| MemoryColumn::nullable(Type::Int64, &(0..ROWS).map(|row| Some(number(row))).collect::<Vec<_>>());
    let columns = vec![("s".to_string(), MemoryColumn::text(&texts)), ("k".into(), numbers(&|row| row as i64 % 5)), ("t".into(), numbers(&|row| row as i64))];
    // All texts together have about 20 MB.
    let mut engine = make_engine(Options { threads: 3, query_memory: 10 << 20, ..Default::default() });
    engine.add("t", MemoryTable::new(columns));
    let result = engine.query("SELECT k, arg_max(s, t), arg_max(s || '!', t) FROM t GROUP BY k").unwrap();
    let mut rows: Vec<Vec<String>> = result.rows.iter().map(|row| row.map(|value| value.unwrap().to_string()).collect()).collect();
    rows.sort();
    for (key, row) in rows.iter().enumerate() {
        let text = texts[ROWS - 5 + key].clone().unwrap();
        assert_eq!(row[..], [key.to_string(), text.clone(), text + "!"]);
    }
    assert_eq!(rows.len(), 5);
}

// ---- The first row of each partition ----

/// `row_number() = 1` in all kinds of ways, or the same with `DISTINCT ON`. The second one is only for tables, because the window function goes by the place in there.
fn first_row_of_each(columns: &[TestColumn], random: &mut Random) -> String {
    let name = |random: &mut Random| random.pick(columns).name.clone();
    let list = |count: usize, random: &mut Random| (0..count).map(|_| name(random)).collect::<Vec<_>>().join(", ");
    let partition = match random.below(6) {
        0 => random.pick(&["id % 700", "id // 3", "id", "small32_some + 1", "upper(randomvarchar_never)"]).to_string(),
        count => list(1 + count % 2, random),
    };
    let order: Vec<String> = (0..random.below(4)).map(|_| {
        let key = match random.below(5) {
            0 => "small32_none % 10".to_string(),
            1 => "length(randomvarchar_never)".into(),
            _ => name(random),
        };
        format!("{key}{}{}", random.pick(&["", " DESC"]), random.pick(&["", " NULLS FIRST", " NULLS LAST"]))
    }).collect();
    let order = if order.is_empty() { String::new() } else { format!(" ORDER BY {}", order.join(", ")) };
    let kept = match random.below(6) {
        0 => format!("{}, small32_none + 1 AS e, coalesce(extremevarchar_some, '-') || '!' AS f, {partition}", list(2, random)),
        1 => "*".into(),
        count => list(count * count, random),
    };
    let filter = random.pick(&["", "", " WHERE id % 5 <> 1", " WHERE small32_some > 20", " WHERE id < 0", " WHERE randomvarchar_never > 'b' AND id > 7"]);
    let number = format!("row_number() OVER (PARTITION BY {partition}{order})");
    let first = random.pick(&["n = 1", "n <= 1", "n < 2", "n = 1 AND id % 3 > 0", "n = 1 AND (small32_some > 0 OR n > 5)"]);
    match random.below(10) {
        // Some of these rows are left out by a function of a text, or looked up by it, and then others need the same text.
        8 | 9 => {
            let (text, other) = (*random.pick(&["randomvarchar_never", "extremevarchar_some"]), list(2, random));
            let w = format!("SELECT w.{text}, w.id, {}, length(w.{text}) AS l, {other} FROM (SELECT * FROM t{filter} QUALIFY {number} = 1) AS w", random.pick(&["1 AS o", "upper(w.randomvarchar_never) AS o"]));
            match random.below(3) {
                0 => format!("{w} WHERE length({text}) % 3 = 1"),
                1 => format!("{w} WHERE lower({text}) > 'c' AND id % 3 > 0 AND length({text}) % 5 > 0"),
                _ => format!("{w} JOIN (SELECT DISTINCT lower({text}) AS u FROM t WHERE id % 3 = 1) AS o ON o.u = lower(w.{text})"),
            }
        }
        0 | 1 => format!("SELECT {kept} FROM t{filter} QUALIFY {}", first.replace("n ", &format!("{number} "))),
        2 => format!("SELECT id, {kept}, {number} AS n FROM t{filter} QUALIFY {first}"),
        3 => format!("SELECT * FROM (SELECT *, {number} AS n FROM t{filter}) AS w WHERE {first}"),
        4 => format!("SELECT count(*), max(id), sum(n) FROM (SELECT id, small32_some, {number} AS n FROM t{filter}) AS w WHERE {first}"),
        // Any of them can be left.
        5 if random.below(2) == 0 => format!("SELECT count(*), count(a + 1) FROM (SELECT small32_none AS a, {} FROM t{filter} QUALIFY {} LIMIT {}) AS w", list(3, random), first.replace("n ", &format!("{number} ")), 1 + random.below(30)),
        5 => format!("SELECT w.*, u.id FROM (SELECT id AS i, small32_some, {number} AS n FROM t{filter}) AS w JOIN t AS u ON w.i = u.id + 1 WHERE {}", first.replace("id %", "u.id %").replace("small32_some >", "w.small32_some >")),
        6 => format!("SELECT id, {kept} FROM t{filter} QUALIFY {} ORDER BY id DESC LIMIT 7", first.replace("n ", &format!("{number} "))),
        _ => format!("SELECT DISTINCT ON ({partition}) id, {} FROM t{filter}{order}", list(3, random)),
    }
}

/// Without groups, the best key is found first. Everything else may only be read for the rows that have it.
fn best_of_all(columns: &[TestColumn], random: &mut Random) -> String {
    let name = |random: &mut Random| random.pick(columns).name.clone();
    let by = if random.below(4) == 0 { "small32_some + 1".to_string() } else { name(random) };
    let function = random.pick(&["arg_max", "arg_min"]);
    let value = name(random);
    let filter = random.pick(&["", "", " FILTER (WHERE id % 5 > 1)"]);
    let calls = match random.below(4) {
        0 => format!("{function}({value}, {by}){filter}, {function}(coalesce({value}, {value}), {by}){filter}"),
        1 => format!("{function}({value}, {by}){filter}, count(*)"),
        2 => format!("first({value} ORDER BY {by} DESC, {}){filter}", name(random)),
        _ => format!("{function}({value}, {by}){filter}"),
    };
    let condition = random.pick(&["", "", " WHERE id % 5 <> 1", " WHERE small32_some > 20", " WHERE id < 0", " WHERE randomvarchar_never > 'b'", " WHERE small32_some = 7"]);
    if random.below(5) == 0 { format!("SELECT * FROM (SELECT {calls} FROM t{condition}) AS w JOIN t AS u ON u.id < 3") } else { format!("SELECT {calls} FROM t{condition}") }
}

/// Everything about a result, also which kind of zero a float is. The order of the rows doesn't count.
fn exact_rows(engine: &Engine, sql: &str) -> Vec<String> {
    let result = engine.query(sql).unwrap_or_else(|error| panic!("{sql}: {error}"));
    let mut rows: Vec<String> = result.rows.iter().map(|row| row.zip(&result.names).map(|(value, name)| format!("{name} {value:?}")).collect::<Vec<_>>().join("|")).collect();
    rows.sort();
    rows
}

/// The columns of a row that are different in two results.
fn differences(row: Option<&String>, expected: Option<&String>) -> String {
    let columns = |row: Option<&String>| row.map_or(vec![], |row| row.split('|').map(String::from).collect::<Vec<_>>());
    let (row, expected) = (columns(row), columns(expected));
    (0..row.len().max(expected.len())).filter(|at| row.get(*at) != expected.get(*at)).map(|at| format!("{:?} instead of {:?}", row.get(at), expected.get(at))).collect::<Vec<_>>().join(", ")
}

/// Groups find the same rows as the window function, which sorts, whether they keep all of a row or only its place. In memory, and in files.
#[test]
fn groups_find_the_same_rows_as_sorting() {
    let optimizer = |without: &[Optimization], most_kept: usize| OptimizerOptions { without: without.iter().copied().collect(), most_kept: Some(most_kept), ..Default::default() };
    let groups = |hash_mask: u32, strategy: Strategy| GroupOptions { hash_mask, strategy, table_size: 0, ..Default::default() };
    let mut compared = 0;
    for seed in random::seeds("BEST_SEED", "BEST_TABLES", 6) {
        let mut random = Random(seed ^ 55);
        let rows = *random.pick(&[1, 2, 300, 3000, 9000]);
        let mut columns = columns(rows, seed);
        columns.push(TestColumn::new("id", Type::Int64, (0..rows as i64).map(Some).collect(), false));
        // Files have small row groups and pages, and most of them say how large their values are. There are no floats in these.
        let columns: Vec<TestColumn> = columns.into_iter().filter(|column| seed % 2 == 0 || !column.ty.is_float()).collect();
        let mut ends: Vec<usize> = (0..random.below(3)).map(|_| random.below(rows + 1)).chain([0, rows]).collect();
        ends.sort();
        let files: Vec<Arc<Vec<u8>>> = ends.windows(2).map(|ends| Arc::new(write(&columns, ends[0]..ends[1], Contents::Same, &mut random).bytes)).collect();
        let engine = |optimizer, groups, filtering| {
            let mut engine = make_engine(Options { threads: 3, optimizer, groups, filtering, ..Default::default() });
            if seed % 2 == 0 {
                engine.add("t", table(&columns));
            } else {
                let files = engine.open_storage("parquet", &[], files.iter().map(|file| Arc::new(InMemory(file.clone())) as Arc<dyn Storage>).collect()).unwrap();
                engine.add("t", files);
            }
            engine
        };
        let sorts = engine(optimizer(&[Optimization::BestRows], 0), GroupOptions::default(), Filtering::Adaptive);
        let others = [
            ("keeps rows", engine(optimizer(&[], usize::MAX), GroupOptions::default(), Filtering::Adaptive)),
            ("keeps places", engine(optimizer(&[], 0), GroupOptions::default(), Filtering::Adaptive)),
            ("keeps rows, tiny tables, filters first", engine(optimizer(&[], usize::MAX), groups(u32::MAX, Strategy::Adaptive), Filtering::First)),
            ("keeps places, always direct, filters first", engine(optimizer(&[], 0), groups(0xc0fc_0000, Strategy::Partition), Filtering::First)),
            ("keeps places, tiny tables, filters together", engine(optimizer(&[], 0), groups(u32::MAX, Strategy::Aggregate), Filtering::Together)),
        ];
        for _ in 0..60 {
            let query = if random.below(4) == 0 { best_of_all(&columns, &mut random) } else { first_row_of_each(&columns, &mut random) };
            let expected = exact_rows(&sorts, &query);
            for (name, engine) in &others {
                let rows = exact_rows(engine, &query);
                let differs = rows.iter().zip(&expected).position(|(own, expected)| own != expected).unwrap_or(rows.len().min(expected.len()));
                assert!(rows == expected, "{name}, seed {seed}: {query}: {} rows instead of {}, and row {differs} has {:.2000}", rows.len(), expected.len(), differences(rows.get(differs), expected.get(differs)));
                compared += 1;
            }
        }
    }
    println!("compared {compared} results");
}

/// Only the best rows are read of a file, then a filter or a join leaves out some of them, by something that's calculated from a column. After that, others need the same column in the rows that are
/// left. That's for all formats, and for texts, JSON, lists, and columns with a dictionary.
#[test]
fn several_things_of_the_same_column() {
    let folder = Directory::new("best-rows");
    // Each key has 20 rows, and each of the texts comes a few times.
    let rows = "SELECT i AS id, (i * 7919) % 3000 AS k, 'a text with the number ' || (i * 31) % 9000 AS t, CASE WHEN i % 5 > 0 THEN 'text ' || (i * 17) % 40 END AS few, \
        CASE WHEN i % 7 > 0 THEN repeat('z', i % 30) || i END AS u, json_object('a', i % 11, 'b', 'value ' || i, 'c', [i, i + 1]) AS j FROM range(60000) AS r(i)";
    let mut engines: Vec<(String, Engine)> = vec![];
    let everything: std::collections::BTreeSet<_> = Optimization::ALL.into_iter().collect();
    for (name, options) in [
        ("without optimizations", Options { optimizer: OptimizerOptions { without: everything, ..Default::default() }, ..Default::default() }),
        ("default", Options::default()),
        ("filters first", Options { filtering: Filtering::First, optimizer: OptimizerOptions { most_kept: Some(0), ..Default::default() }, ..Default::default() }),
        ("filters together", Options { filtering: Filtering::Together, optimizer: OptimizerOptions { most_kept: Some(0), ..Default::default() }, ..Default::default() }),
    ] {
        engines.push((name.into(), make_engine(Options { threads: 3, ..options })));
    }
    let path = |ending: &str| folder.0.join(format!("t.{ending}")).display().to_string();
    for (ending, options) in [("parquet", " (ROW_GROUP_SIZE 7000)"), ("csv", ""), ("json", "")] {
        engines[0].1.query(&format!("COPY ({rows}) TO '{}'{options}", path(ending))).unwrap();
    }
    let best = "(SELECT * FROM {t} QUALIFY row_number() OVER (PARTITION BY k ORDER BY id DESC) = 1) AS w";
    let queries = [
        format!("SELECT id, t, few, u FROM {best} WHERE upper(t) LIKE '%7'"),
        format!("SELECT id, t, few, upper(few), u FROM {best} WHERE length(few) = 7"),
        format!("SELECT id, t, few, u, lower(u) FROM {best} WHERE length(u) % 4 = 1 AND id % 3 > 0"),
        format!("SELECT id, u FROM {best} WHERE upper(t) LIKE '%7' AND length(u) % 2 = 0 AND length(t) > 26"),
        format!("SELECT id, j->>'b', j, j->'c'->>1 FROM {best} WHERE (j->>'a')::BIGINT = 3"),
        format!("SELECT few, count(*), max(id), max(j->>'b') FROM {best} WHERE upper(few) > 'TEXT 3' AND j->>'b' > 'value 3' GROUP BY few"),
        format!("SELECT w.id, w.t, o.t, w.u FROM {best} JOIN (SELECT t, id FROM {{t}} WHERE id < 5000) AS o ON upper(o.t) = upper(w.t)"),
        // Stored for one more join.
        format!("SELECT w.id, w.t, o.t, g.t, g.n FROM {best} JOIN (SELECT t, id FROM {{t}} WHERE id BETWEEN 3000 AND 4000) AS o ON upper(o.t) = upper(w.t) JOIN (SELECT t, count(*) AS n FROM {{t}} GROUP BY t) AS g ON g.t = w.t"),
        "SELECT id, t, upper(t), u FROM {t} WHERE length(u) % 3 = 1 ORDER BY upper(t), id LIMIT 300".to_string(),
        format!("SELECT id, t, few, j->>'b' FROM {best} WHERE upper(t) LIKE '%7' AND j->>'a' = '5' ORDER BY id % 100, id LIMIT 20"),
    ];
    for query in &queries {
        let expected = exact_rows(&engines[0].1, &query.replace("{t}", &format!("({rows})")));
        assert!(expected.len() > 3, "{query}");
        for ending in ["parquet", "csv", "json"] {
            for (name, engine) in &engines {
                let sql = query.replace("{t}", &format!("'{}'", path(ending)));
                let own = exact_rows(engine, &sql);
                let differs = own.iter().zip(&expected).position(|(own, expected)| own != expected).unwrap_or(own.len().min(expected.len()));
                assert!(own == expected, "{ending}, {name}: {sql}: {} rows instead of {}, and row {differs} has {}", own.len(), expected.len(), differences(own.get(differs), expected.get(differs)));
            }
        }
    }
}

/// What a statement says about it, and that this is the right decision: small rows stay in the groups, and large ones are read again, unless they are from a join.
#[test]
fn how_best_rows_are_found() {
    use runtime::{MemoryColumn, MemoryTable};
    const ROWS: i64 = 10_000;
    let column = |name: &str, value: &dyn Fn(i64) -> i64| (name.to_string(), MemoryColumn::typed(Type::Int64, &(0..ROWS).map(value).collect::<Vec<_>>()));
    let mut engine = make_engine(Options { record: true, ..Options::default() });
    let others = ["a", "b", "c", "d", "e"].map(|name| column(name, &|row| (row as u64).wrapping_mul(0x9e37_79b9_7f4a_7c15) as i64));
    engine.add("t", MemoryTable::new([vec![column("k", &|row| row % 100), column("x", &|row| row * 7919 % ROWS)], others.into()].concat()));
    engine.add("u", MemoryTable::new(vec![column("k", &|row| row), column("y", &|row| row * 31 % ROWS)]));
    let parts = |sql: &str| {
        let texts: Vec<String> = engine.query(sql).unwrap().record.iter().map(|note| note.text.clone()).collect();
        let is_part = |text: &&String| text.starts_with("part ") && text.contains(": ");
        texts.iter().filter(is_part).map(|text| text.split_once(": ").unwrap().1.to_string()).collect::<Vec<_>>()
    };
    let first = "row_number() OVER (PARTITION BY t.k ORDER BY x DESC) = 1";
    assert_eq!(parts(&format!("SELECT k, x, a FROM t QUALIFY {first}")), ["t → group by 1"]);
    assert_eq!(parts(&format!("SELECT * FROM t QUALIFY {first}")), ["t → group by 1", "the rows of t at the places in part 0"]);
    assert_eq!(parts("SELECT DISTINCT ON (k) * FROM t WHERE a > 0 ORDER BY k, x DESC"), ["t → filter → group by 1", "the rows of t at the places in part 0 → sort"]);
    // The rows aren't stored in between.
    assert_eq!(parts(&format!("SELECT count(*), max(a + b % 5 + c % 5 + d % 5 + e % 5) FROM (SELECT * FROM t QUALIFY {first}) AS l")), ["t → group by 1", "the rows of t at the places in part 0 → total"]);
    assert_eq!(parts(&format!("SELECT t.*, u.k FROM t JOIN u ON t.k = u.k QUALIFY {first}")), ["(t ⋈ u) → group by 1"]);
    // Everything else still needs a window, and so do large rows of a join.
    let texts = ["a", "b", "c", "d", "e"].map(|name| format!("{name}::VARCHAR")).join(", ");
    assert_eq!(parts(&format!("SELECT {texts}, u.k FROM t JOIN u ON t.k = u.k QUALIFY {first}")), ["(t ⋈ u) → 1 window functions → filter"]);
    assert_eq!(parts(&format!("SELECT * FROM t QUALIFY {}", first.replace("= 1", "<= 2"))), ["t → 1 window functions → filter"]);
    // Without groups, there's a value to look for.
    assert_eq!(parts("SELECT arg_max(a, x), arg_max(b, x) FROM t WHERE k > 5"), ["t → filter → total", "t → filter → total"]);
    // Other tables can still filter the rows before they are grouped.
    let parts = parts(&format!("SELECT * FROM u JOIN (SELECT * FROM t QUALIFY {first}) AS l ON l.k = u.k WHERE u.y < 100"));
    assert!(parts.iter().any(|part| part.contains("semi") && part.contains("group by")), "{parts:#?}");
}
