//! Aggregates that return something of the best row of each group, such as `arg_max` and `first`, compared with DuckDB.
//!
//! There, any of several rows with the same key can win. So it gets them with an order instead, which ends with the number of the row. And `count_if` is null there if
//! all values are.

use crate::{common::*, memory::table, subqueries::compare_rewritten};
use compiler::Error;
use runtime::{Engine, Type};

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
    let filter = random.pick(&["", "", "", "id % 3 = 1", "small32_some > 20"]);
    let (only, and) = if filter.is_empty() { (String::new(), String::new()) } else { (format!(" FILTER (WHERE {filter})"), format!(" AND {filter}")) };
    match random.below(8) {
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
    let seed = std::env::var("BEST_SEED").map_or(1, |seed| seed.parse().unwrap());
    let tables: u64 = std::env::var("BEST_TABLES").map_or(6, |count| count.parse().unwrap());
    let mut compared = 0;
    for seed in seed..seed + tables {
        let mut random = Random(seed);
        let rows = *random.pick(&[0, 1, 2, 300, 3000, 9000]);
        let mut columns = columns(rows, seed);
        columns.push(TestColumn::new("id", Type::Int64, (0..rows as i64).map(Some).collect(), false));
        let directory = Directory::new(&format!("best-rows-{seed}"));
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
        ("arg_max(a, a, 3)", "needs a value, and another one"),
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

/// A better row can come again and again, and its text has to be copied each time. That must not take more and more memory.
#[test]
fn texts_that_are_replaced_all_the_time() {
    use runtime::{MemoryColumn, MemoryTable, Options};
    const ROWS: usize = 300_000;
    let texts: Vec<Option<String>> = (0..ROWS).map(|row| Some(format!("{row} is the number of this row, {}", "and so on ".repeat(row % 10)))).collect();
    let numbers = |number: &dyn Fn(usize) -> i64| MemoryColumn::nullable(Type::Int64, &(0..ROWS).map(|row| Some(number(row))).collect::<Vec<_>>());
    let columns = vec![("s".to_string(), MemoryColumn::text(&texts)), ("k".into(), numbers(&|row| row as i64 % 5)), ("t".into(), numbers(&|row| row as i64))];
    // All texts together have about 20 MB.
    let mut engine = Engine::new(Options { threads: 3, query_memory: 10 << 20, ..Default::default() });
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
