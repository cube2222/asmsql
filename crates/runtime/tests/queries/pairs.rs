//! Correlations and other aggregates about pairs of numbers, `product`, bits, and approximate counts, compared with DuckDB.
//!
//! In DuckDB, a correlation is NaN if one side is always the same, and the last digits depend on the order of the rows. So results are rounded here. And its approximate
//! counts aren't exact, but ours are for so few rows.

use crate::{common::*, memory::table, subqueries::compare_rewritten};
use compiler::Error;
use runtime::Type;

const OF_PAIRS: [&str; 12] = ["corr", "covar_pop", "covar_samp", "regr_slope", "regr_intercept", "regr_r2", "regr_count", "regr_avgx", "regr_avgy", "regr_sxx", "regr_syy", "regr_sxy"];

/// A call, and what's the same in DuckDB. `over` is a window.
fn random_call(columns: &[TestColumn], over: &str, random: &mut Random) -> (String, String) {
    let name = |random: &mut Random| random.pick(columns).name.clone();
    let filter = random.pick(&["", "", "", "id % 3 = 1", "small32_some > 20"]);
    let only = if filter.is_empty() { String::new() } else { format!(" FILTER (WHERE {filter})") };
    let distinct = if over.is_empty() { *random.pick(&["", "", "DISTINCT "]) } else { "" };
    let x = name(random);
    match random.below(10) {
        0 | 1 => {
            let function = random.pick(&["bit_and", "bit_or", "bit_xor"]);
            let call = format!("{function}({distinct}{x}){only}{over}");
            (call.clone(), call)
        }
        2 => {
            // Powers of 2, so that they aren't rounded.
            let call = format!("product(CASE WHEN {x} % 2 = 0 THEN 2 WHEN {x} % 2 = 1 THEN 0.5 WHEN {x} % 2 = -1 THEN -0.5 END){only}{over}");
            (call.clone(), call)
        }
        3 if over.is_empty() => (format!("{}({x}){only}", random.pick(&["approx_count_distinct", "approx_distinct"])), format!("count(DISTINCT {x}){only}")),
        _ => {
            let y = if random.below(8) == 0 { random.pick(&["5", "id", "id * 0.25"]).to_string() } else { name(random) };
            let (function, are_small) = (*random.pick(&OF_PAIRS), x.starts_with("small") && y.starts_with("small"));
            let call = format!("{function}({y}, {x}){only}{over}");
            let digits = match function {
                "regr_count" => return (call.clone(), call),
                "corr" | "regr_r2" => 8,
                // The squares are large, but the result can be small.
                "covar_pop" | "covar_samp" => if are_small { 6 } else { -2 },
                "regr_sxx" | "regr_sxy" | "regr_syy" => if are_small { 4 } else { -6 },
                // It can be far away from all pairs. Then DuckDB is only right for about 9 digits.
                "regr_intercept" => if are_small { 3 } else { -3 },
                _ => if are_small { 6 } else { 1 },
            };
            // Hardly any numbers are halfway between two others after that.
            let rounded = format!("round({call} * 0.7310585786300049, {digits})");
            (rounded.clone(), format!("CASE WHEN NOT isnan({call}) THEN {rounded} END"))
        }
    }
}

fn random_query(columns: &[TestColumn], random: &mut Random) -> (String, String) {
    let filter = random.pick(&["", "", " WHERE id % 5 <> 1", " WHERE small32_some > 20", " WHERE id < 0"]);
    if random.below(3) == 0 {
        let frame = random.pick(&["", "", " ROWS BETWEEN 5 PRECEDING AND 3 FOLLOWING", " ROWS 100 PRECEDING", " ROWS BETWEEN CURRENT ROW AND UNBOUNDED FOLLOWING"]);
        let order = if frame.is_empty() && random.below(2) == 0 { String::new() } else { format!(" ORDER BY id{frame}") };
        let over = format!(" OVER (PARTITION BY {}{order})", random.pick(&["repeated32_none", "id % 7", "NULL"]));
        let calls: Vec<(String, String)> = (0..1 + random.below(3)).map(|_| random_call(columns, &over, random)).collect();
        let query = |calls: Vec<&String>| format!("SELECT id, {} FROM t{filter}", calls.into_iter().cloned().collect::<Vec<_>>().join(", "));
        return (query(calls.iter().map(|call| &call.0).collect()), query(calls.iter().map(|call| &call.1).collect()));
    }
    let calls: Vec<(String, String)> = (0..1 + random.below(5)).map(|_| random_call(columns, "", random)).collect();
    let mut keys: Vec<String> = (0..random.below(3)).map(|_| random.pick(columns).name.clone()).collect();
    if random.below(3) == 0 {
        keys = vec![random.pick(&["id % 700", "id // 3", "id"]).to_string()];
    }
    let other = random.pick(columns).name.clone();
    let others = random.pick(&["".to_string(), "".into(), "count(*)".into(), format!("count(DISTINCT {other}), max({other})"), format!("stddev(id), min(id), count({other})"), "median(id)".into()]).clone();
    let group = match keys.len() {
        0 => String::new(),
        2 if random.below(3) == 0 => format!(" GROUP BY ROLLUP ({})", keys.join(", ")),
        _ => format!(" GROUP BY {}", keys.join(", ")),
    };
    let query = |calls: Vec<&String>| {
        let items: Vec<&str> = keys.iter().chain(calls).map(|item| &item[..]).chain(Some(&others[..]).filter(|others| !others.is_empty())).collect();
        format!("SELECT {} FROM t{filter}{group}", items.join(", "))
    };
    (query(calls.iter().map(|call| &call.0).collect()), query(calls.iter().map(|call| &call.1).collect()))
}

#[test]
fn random_groups_and_windows() {
    let mut compared = 0;
    for seed in random::seeds("PAIRS_SEED", "PAIRS_TABLES", 6) {
        let mut random = Random(seed);
        let rows = *random.pick(&[0, 1, 2, 300, 3000, 9000]);
        // The squares of larger numbers have more digits than a float.
        let is_suitable = |column: &TestColumn| matches!(column.ty, Type::Int32 | Type::Int64) && ["small", "sorted", "repeated", "skewed"].iter().any(|kind| column.name.starts_with(kind));
        let mut columns: Vec<TestColumn> = columns(rows, seed).into_iter().filter(is_suitable).collect();
        columns.push(TestColumn::new("id", Type::Int64, (0..rows as i64).map(Some).collect(), false));
        let directory = Directory::new(&format!("pairs-{seed}"));
        let setup = create_table(&columns, &directory.0);
        columns.pop();
        let (queries, others): (Vec<String>, Vec<String>) = (0..60).map(|_| random_query(&columns, &mut random)).unzip();
        columns.push(TestColumn::new("id", Type::Int64, (0..rows as i64).map(Some).collect(), false));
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

#[test]
fn within_others() {
    let same = |query: &'static str| (query, query);
    compare_rewritten("pairs", &[
        same("SELECT id, (SELECT bit_or(b.id) FROM b WHERE b.k = a.k), (SELECT regr_count(b.x, b.id) FROM b WHERE b.k < a.k) FROM a"),
        ("SELECT id, (SELECT round(corr(b.x, b.id), 8) FROM b WHERE b.k = a.k) FROM a", "SELECT id, (SELECT CASE WHEN NOT isnan(corr(b.x, b.id)) THEN round(corr(b.x, b.id), 8) END FROM b WHERE b.k = a.k) FROM a"),
        // Counts are 0 without any rows, also in different forms.
        ("SELECT id, (SELECT count_if(b.x > 5) FROM b WHERE b.k = a.k), (SELECT approx_count_distinct(b.x) FROM b WHERE b.k = a.k) FROM a", "SELECT id, (SELECT count(CASE WHEN b.x > 5 THEN 1 END) FROM b WHERE b.k = a.k), (SELECT count(DISTINCT b.x) FROM b WHERE b.k = a.k) FROM a"),
        ("SELECT id, (SELECT count_if(b.x > 5) + regr_count(b.x, b.id) FROM b WHERE b.k < a.k HAVING count(*) < 9) FROM a", "SELECT id, (SELECT count(CASE WHEN b.x > 5 THEN 1 END) + regr_count(b.x, b.id) FROM b WHERE b.k < a.k HAVING count(*) < 9) FROM a"),
        // Over ranges that grow from one row to the next, so that groups are added up.
        same("SELECT id, (SELECT bit_xor(b.id) FROM b WHERE b.id <= a.id), (SELECT round(covar_pop(b.id, b.id * b.id), 4) FROM b WHERE b.id < a.id), (SELECT product(CASE WHEN b.id % 2 = 0 THEN 2 ELSE -0.5 END) FROM b WHERE b.id > a.id) FROM a"),
        same("SELECT a.id, bit_or(b.id), round(regr_sxy(b.id, b.id * 2), 2), product(CASE WHEN b.x > 5 THEN -1 END), count(b.x) FROM a JOIN b ON b.id >= a.id GROUP BY a.id"),
        ("SELECT a.id, mode(b.m), quantile_disc(b.id, 0.3) FROM a JOIN b ON b.id >= a.id GROUP BY a.id", "SELECT a.id, list_sort(list_transform(map_entries(histogram(b.m)), lambda e: {'n': -(e.value::BIGINT), 'v': e.key}))[1].v, quantile_disc(b.id, 0.3) FROM a JOIN b ON b.id >= a.id GROUP BY a.id"),
        // One side is a subquery, and other windows have stored the rows already.
        ("SELECT id, count(DISTINCT x) OVER (PARTITION BY k), arg_max(id, (SELECT max(b.id) FROM b WHERE b.k = a.k) * 1000 + id) OVER (PARTITION BY m), regr_count(id, (SELECT max(b.x) FROM b WHERE b.k = a.k)) OVER (PARTITION BY m) FROM a",
            "SELECT id, count(DISTINCT x) OVER (PARTITION BY k), arg_max(id, one * 1000 + id) OVER (PARTITION BY m), regr_count(id, two) OVER (PARTITION BY m) FROM (SELECT *, (SELECT max(b.id) FROM b WHERE b.k = a.k) AS one, (SELECT max(b.x) FROM b WHERE b.k = a.k) AS two FROM a) AS a"),
        same("SELECT a.k, round(covar_pop(b.id, a.id), 6), bit_xor(b.id + a.id), regr_count(b.x, a.x) FROM a JOIN b ON a.k = b.k GROUP BY a.k"),
        same("SELECT a.k, bit_and(b.id), round(regr_sxy(b.id, b.id), 6) FROM a LEFT JOIN b ON a.k = b.k GROUP BY a.k"),
        same("SELECT k, m, bit_xor(id), round(covar_samp(id, id * 2), 6), bit_and(id) FROM a GROUP BY CUBE (k, m)"),
        same("SELECT k FROM a GROUP BY k HAVING bit_or(id) > 20 AND regr_sxx(id, id) > 5"),
        ("SELECT approx_count_distinct(k), approx_count_distinct(s), approx_count_distinct(m) FILTER (WHERE id > 5) FROM a", "SELECT count(DISTINCT k), count(DISTINCT s), count(DISTINCT m) FILTER (WHERE id > 5) FROM a"),
        ("SELECT m, approx_count_distinct(s), approx_count_distinct(k) FROM a GROUP BY m", "SELECT m, count(DISTINCT s), count(DISTINCT k) FROM a GROUP BY m"),
    ]);
}

/// What only we do like that, or what's hard to compare.
#[test]
fn unusual_pairs() {
    let mut engine = engine();
    let floats = |values: &[f64]| values.iter().map(|value| Some(value.to_bits() as i64)).collect::<Vec<_>>();
    let float = |name: &str, values: &[f64]| TestColumn::new(name, Type::Float64, floats(values), false);
    // A number that floats don't have exactly, in so many rows that they are added up in several batches and by several threads.
    let many = 100_000;
    engine.add("same", table(&[float("a", &vec![0.1; many]), float("b", &(0..many).map(|row| row as f64).collect::<Vec<_>>()), TestColumn::new("k", Type::Int32, (0..many as i64).map(|row| Some(row % 3)).collect(), false)]));
    engine.add("line", table(&[float("x", &(0..many).map(|row| 1e9 + row as f64 / 8.0).collect::<Vec<_>>()), float("y", &(0..many).map(|row| 7.0 - row as f64 / 4.0).collect::<Vec<_>>())]));
    engine.add("nans", table(&[float("a", &[1.0, 2.0, f64::NAN]), float("b", &[1.0, 2.0, 3.0])]));
    engine.add("bits", table(&[TestColumn::new("a", Type::Int32, vec![Some(i32::MIN as i64), Some(-1), None], true), TestColumn::new("b", Type::Int64, vec![Some(i64::MIN), Some(i64::MAX), Some(1)], true)]));
    let query = |sql: &str| engine.query(sql).unwrap_or_else(|error| panic!("{sql}: {error}")).rows.iter().map(|row| row.map(|value| value.map_or("NULL".into(), |value| value.to_string())).collect::<Vec<_>>().join(" ")).collect::<Vec<_>>().join("; ");
    for (sql, expected) in [
        // One side is always the same, so there's no correlation. That must not depend on how 0.1 is rounded.
        ("SELECT corr(a, b), corr(b, a), regr_slope(b, a), regr_slope(a, b), regr_r2(a, b), regr_r2(b, a), covar_pop(a, b), regr_sxx(b, a), var_pop(a) FROM same", "NULL NULL NULL 0.0 1.0 NULL 0.0 0.0 0.0"),
        ("SELECT k, corr(a, b), regr_r2(a, b), stddev(a) FROM same GROUP BY k ORDER BY k", "0 NULL 1.0 0.0; 1 NULL 1.0 0.0; 2 NULL 1.0 0.0"),
        // The largest one is exactly 1, although the numbers are large.
        ("SELECT corr(x, x), corr(y, x), regr_slope(y, x), regr_r2(y, x), regr_count(y, x) FROM line", "1.0 -1.0 -2.0 1.0 100000"),
        ("SELECT corr(y, x ORDER BY x), corr(x, x ORDER BY y DESC, x) FROM line", "-1.0 1.0"),
        ("SELECT corr(a, b), covar_pop(a, b), regr_count(a, b), regr_avgx(a, b) FROM nans", "nan nan 3 2.0"),
        ("SELECT corr(a, b), covar_samp(a, b), covar_pop(a, b), regr_sxy(a, b), regr_count(a, b) FROM nans WHERE b = 1", "NULL NULL 0.0 0.0 1"),
        ("SELECT corr(a, b), covar_pop(a, b), regr_sxx(a, b), regr_count(a, b), product(a), bit_or(b::BIGINT) FROM nans WHERE b > 5", "NULL NULL NULL 0 NULL NULL"),
        ("SELECT bit_and(a), bit_or(a), bit_xor(a), bit_and(b), bit_or(b), bit_xor(b), bit_xor(DISTINCT b % 2) FROM bits", "-2147483648 -1 2147483647 0 -1 -2 1"),
        ("SELECT product(b), product(a) FROM nans", "6.0 nan"),
        ("SELECT corr(NULL, b), covar_pop(b, NULL), product(NULL::INTEGER) FROM nans", "NULL NULL NULL"),
        ("SELECT approx_count_distinct(NULL), approx_count_distinct(a), approx_count_distinct(k) FROM same", "0 1 3"),
    ] {
        assert_eq!(query(sql), expected, "{sql}");
    }
}

#[test]
fn unsupported_calls() {
    let mut engine = engine();
    engine.add("t", table(&[TestColumn::new("a", Type::Int64, vec![Some(1)], false), TestColumn { texts: vec!["a".into()], ..TestColumn::new("s", Type::Text, vec![Some(0)], false) }]));
    let error = |sql: &str| match engine.query(sql) {
        Err(runtime::Error::Compiler(Error::Unsupported(reason))) => reason,
        other => panic!("{sql}: {:?}", other.err()),
    };
    for (item, reason) in [
        ("corr(a)", "corr(a)"),
        ("corr(a, s)", "`s` is of VARCHAR"),
        ("corr(DISTINCT a, a)", "corr(DISTINCT a, a)"),
        ("bit_and(s)", "it's of VARCHAR"),
        ("bit_or(a > 1)", "it's of BOOLEAN"),
        ("bit_or(1.5)", "it's of DECIMAL"),
        ("product(s)", "it's of VARCHAR"),
    ] {
        let given = error(&format!("SELECT {item} FROM t"));
        assert!(given.contains(reason), "{item}: {given}");
    }
}
