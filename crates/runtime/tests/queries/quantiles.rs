//! Quantiles of all kinds, and `mode`, compared with DuckDB.
//!
//! There, a fraction is rounded to a float for `quantile_cont`, so this only uses some that floats have exactly. And of several values that come equally often, any can
//! win, so `mode` becomes something else there.

use crate::{common::*, memory::table, parquet_writer::{Contents, write}, random_files::InMemory, subqueries::compare_rewritten};
use compiler::Error;
use runtime::{Engine, GroupOptions, Options, SortOptions, Storage, Strategy, Type};
use std::sync::Arc;

/// A fraction, or a list with some, for an engine that has a function with this name.
fn random_fractions(name: &str, random: &mut Random) -> String {
    let exact = ["0.5", "0.25", "0.75", "0.125", "0", "1", "1/2", "0.875::DOUBLE", "0.0625"];
    let others = ["0.1", "0.3", "0.07", "0.99", "0.999", "1/3", "0.6::DOUBLE", "0.000001"];
    let one = |random: &mut Random| if name.ends_with("disc") && random.below(2) == 0 { *random.pick(&others) } else { *random.pick(&exact) };
    match random.below(4) {
        0 => format!("[{}]", (0..1 + random.below(5)).map(|_| one(random)).collect::<Vec<_>>().join(", ")),
        // Many of them.
        1 if random.below(4) == 0 => format!("[{}]", (0..=16).map(|part| format!("{}", part as f64 / 16.0)).collect::<Vec<_>>().join(", ")),
        _ => one(random).to_string(),
    }
}

/// A call, and what's the same in DuckDB.
fn random_call(columns: &[TestColumn], random: &mut Random) -> (String, String) {
    let column = random.pick(columns);
    let (name, is_small) = (&column.name[..], column.name.starts_with("small") || column.name.starts_with("repeated"));
    let value = match random.below(6) {
        0 if column.ty == Type::Int32 && is_small => format!("(DATE '2020-01-01' + {name})"),
        1 if column.ty == Type::Int32 && is_small => format!("(DATE '2020-01-01' + {name})::TIMESTAMP"),
        2 if column.ty == Type::Int32 && is_small => format!("({name} * 0.01)::DECIMAL(12, 2)"),
        3 if column.ty == Type::Int32 && is_small => format!("{name} % 7"),
        _ => name.to_string(),
    };
    let filter = random.pick(&["", "", "", "id % 3 = 1", "small32_some > 20"]);
    let only = if filter.is_empty() { String::new() } else { format!(" FILTER (WHERE {filter})") };
    // Most of them aren't exactly between two others.
    let has_middle = !matches!(column.ty, Type::Text | Type::Boolean) && !name.starts_with("extreme") && !name.starts_with("random");
    let name = match random.below(6) {
        0 => {
            let direction = random.pick(&["", " DESC"]);
            let ours = if direction.is_empty() && random.below(2) == 0 { format!("mode({value}){only}") } else { format!("mode() WITHIN GROUP (ORDER BY {value}{direction}){only}") };
            let sign = if direction.is_empty() { "" } else { "-" };
            // Texts can't be in the opposite order.
            if column.ty != Type::Text || direction.is_empty() {
                let last = if direction.is_empty() { "e.key".to_string() } else { format!("{sign}hugeint_of(e.key)") };
                let duckdb = format!("list_sort(list_transform(map_entries(histogram({value}){only}), lambda e: {{'n': -(e.value::BIGINT), 'o': {last}, 'v': e.key}}))[1].v");
                if direction.is_empty() || column.ty == Type::Int32 && !value.contains("DATE") && !value.contains("DECIMAL") {
                    return (ours, duckdb.replace("hugeint_of(e.key)", "(e.key::HUGEINT)"));
                }
            }
            return (format!("mode({value}){only}"), format!("list_sort(list_transform(map_entries(histogram({value}){only}), lambda e: {{'n': -(e.value::BIGINT), 'v': e.key}}))[1].v"));
        }
        1 | 2 if has_middle => "cont",
        _ => "disc",
    };
    let distinct = random.pick(&["", "", "DISTINCT "]);
    let fractions = random_fractions(name, random);
    let is_list = fractions.starts_with('[');
    // Only floats of their own are compared as numbers. In a list, it makes a difference which kind of zero they are, and how they are rounded.
    let value = match is_list {
        true if column.ty.is_float() => format!("({value} + 0)"),
        true if value.contains("DECIMAL") => column.name.clone(),
        _ => value,
    };
    // The result would be a decimal there. Floats with 32 bits are rounded in another way.
    let to_float = name == "cont" && (value.contains("DECIMAL") || column.ty == Type::Float32);
    let (value, theirs) = match (to_float, column.ty) {
        (true, Type::Float32) => (format!("{value}::DOUBLE"), format!("{value}::DOUBLE")),
        (true, _) => (value.clone(), format!("{value}::DOUBLE")),
        _ => (value.clone(), value),
    };
    let calls = if distinct.is_empty() && random.below(2) == 0 {
        let direction = random.pick(&["", " DESC", " ASC NULLS FIRST"]);
        [value, theirs].map(|value| format!("percentile_{name}({fractions}) WITHIN GROUP (ORDER BY {value}{direction}){only}"))
    } else {
        [value, theirs].map(|value| format!("quantile_{name}({distinct}{value}, {fractions}){only}"))
    };
    // Between -0.08 and 0.56, there can be a 0 that's only close to it there. It can't round lists.
    let [ours, theirs] = if to_float && !is_list { calls.map(|call| format!("round({call}, 8)")) } else { calls };
    (ours, theirs)
}

fn random_query(columns: &[TestColumn], random: &mut Random) -> (String, String) {
    let some: Vec<TestColumn> = (0..1 + random.below(3)).map(|_| random.pick(columns).clone()).collect();
    let calls: Vec<(String, String)> = (0..1 + random.below(4)).map(|_| random_call(&some, random)).collect();
    let mut keys: Vec<String> = (0..random.below(3)).map(|_| random.pick(columns).name.clone()).collect();
    if random.below(4) == 0 {
        keys = vec![random.pick(&["id % 700", "id // 3", "id"]).to_string()];
    }
    let other = random.pick(&some).name.clone();
    let others = random.pick(&["".to_string(), "".into(), "count(*)".into(), format!("count(DISTINCT {other}), max({other})"), format!("max({other}), min(id), count({other})"), "median(id), string_agg(id, ',' ORDER BY id)".into(), "first(id ORDER BY id)".into()]).clone();
    let filter = random.pick(&["", "", " WHERE id % 5 <> 1", " WHERE small32_some > 20", " WHERE id < 0"]);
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

/// Engines that sort and group in unusual ways.
fn engines() -> Vec<(&'static str, Engine)> {
    let groups = GroupOptions { strategy: Strategy::Adaptive, table_size: 0, hash_mask: 0xc0fc_0000, ..Default::default() };
    // Parts that small have several groups, or are a small piece of one. And everything that needs a sample has enough rows for it.
    let tiny = SortOptions { part_size: 100, ..Default::default() };
    let engine = |sort, groups| make_engine(Options { threads: 3, sort, groups, ..Default::default() });
    vec![
        ("default", engine(SortOptions::default(), GroupOptions::default())),
        ("tiny parts", engine(tiny.clone(), GroupOptions::default())),
        ("tiny parts, bad hashes", engine(tiny, groups)),
        ("small parts", engine(SortOptions { part_size: 1 << 12, digit_bits: 4, moves: 0, ..Default::default() }, GroupOptions::default())),
    ]
}

/// Of all types, by all types, and next to other aggregates. In memory for even seeds, and in files for others.
#[test]
fn random_quantiles() {
    let mut compared = 0;
    for seed in random::seeds("QUANTILES_SEED", "QUANTILES_TABLES", 8) {
        let mut random = Random(seed);
        // The last one is enough for a sample of all rows, but then there are only a few columns.
        let rows = *random.pick(&[0, 1, 2, 300, 3000, 9000, 50_000]);
        let mut columns = columns(rows, seed);
        if rows > 9000 {
            let some = random.below(7);
            columns = columns.into_iter().enumerate().filter(|(number, column)| number % 7 == some || column.name == "small32_some").map(|(_, column)| column).collect();
        }
        columns.push(TestColumn::new("id", Type::Int64, (0..rows as i64).map(Some).collect(), false));
        let directory = Directory::new(&format!("quantiles-{seed}"));
        let setup = create_table(&columns, &directory.0);
        let (queries, others): (Vec<String>, Vec<String>) = (0..60).map(|_| random_query(&columns, &mut random)).unzip();
        let expected = expected(&setup, &others);
        let file = Arc::new(write(&columns, 0..rows, Contents::Same, &mut random).bytes);
        for (name, mut engine) in engines() {
            if seed % 2 == 0 || columns.iter().any(|column| column.ty.is_float()) {
                engine.add("t", table(&columns));
            } else {
                engine.add("t", engine.open_storage("parquet", &[], vec![Arc::new(InMemory(file.clone())) as Arc<dyn Storage>]).unwrap());
            }
            for (query, expected) in queries.iter().zip(&expected) {
                check(&format!("{name}, seed {seed}: {query}"), engine.query(query), expected);
                compared += 1;
            }
        }
    }
    println!("compared {compared} results");
}

/// In all places where aggregates can be.
#[test]
fn within_others() {
    let mode = |value: &str| format!("list_sort(list_transform(map_entries(histogram({value})), lambda e: {{'n': -(e.value::BIGINT), 'v': e.key}}))[1].v");
    let queries = [
        ("SELECT id, quantile_cont(x, 0.25) OVER (PARTITION BY k), quantile_disc(s, [0.1, 0.9]) OVER (), median(x) OVER (PARTITION BY m) FROM a".to_string(), None),
        ("SELECT id, mode(x) OVER (PARTITION BY k) FROM a".into(), Some(format!("SELECT a.id, g.v FROM a JOIN (SELECT k, {} AS v FROM a GROUP BY k) AS g ON a.k IS NOT DISTINCT FROM g.k", mode("x")))),
        ("SELECT id, (SELECT quantile_disc(b.x, 0.3) FROM b WHERE b.k = a.k), (SELECT quantile_cont(b.id, [0.25, 0.5]) FROM b WHERE b.k < a.k) FROM a".into(), None),
        ("SELECT id, (SELECT mode(b.x) FROM b WHERE b.k = a.k) FROM a".into(), Some(format!("SELECT id, (SELECT {} FROM b WHERE b.k = a.k) FROM a", mode("b.x")))),
        ("SELECT a.k, quantile_disc(b.s, 0.5), quantile_cont(b.id - a.id, 0.75), mode(b.k) FROM a JOIN b ON a.k = b.k GROUP BY a.k".into(), Some(format!("SELECT a.k, quantile_disc(b.s, 0.5), quantile_cont(b.id - a.id, 0.75), {} FROM a JOIN b ON a.k = b.k GROUP BY a.k", mode("b.k")))),
        ("SELECT k, m, quantile_cont(x, [0.5, 0.25]), mode(s), count(DISTINCT s), count(*) FROM a GROUP BY CUBE (k, m)".into(), Some(format!("SELECT k, m, quantile_cont(x, [0.5, 0.25]), {}, count(DISTINCT s), count(*) FROM a GROUP BY CUBE (k, m)", mode("s")))),
        // Of groups, of what a query returns, and in conditions.
        ("SELECT quantile_disc(n, 0.9), quantile_cont(n, 0.125) FROM (SELECT k, count(*) AS n FROM a GROUP BY k) AS g".into(), None),
        ("SELECT m, quantile_disc(n, 0.9) FROM (SELECT k, m, count(*) AS n FROM a GROUP BY k, m) AS g GROUP BY m".into(), None),
        ("SELECT mode(n) FROM (SELECT k, count(*) AS n FROM a GROUP BY k) AS g".into(), Some(format!("SELECT {} FROM (SELECT k, count(*) AS n FROM a GROUP BY k) AS g", mode("n")))),
        ("SELECT k FROM a GROUP BY k HAVING quantile_disc(x, 0.9) > quantile_disc(x, 0.1) + 5 AND mode(k) = k".into(), Some("SELECT k FROM a GROUP BY k HAVING quantile_disc(x, 0.9) > quantile_disc(x, 0.1) + 5 AND k IS NOT NULL".into())),
        ("SELECT id FROM a WHERE x > (SELECT quantile_cont(b.x, 0.75) FROM b WHERE b.k = a.k)".into(), None),
        ("SELECT id FROM a WHERE x > (SELECT quantile_cont(x, 0.875) FROM a)".into(), None),
        ("SELECT k, quantile_disc(upper(s) || '!', 0.4), quantile_disc(length(s), 0.4) + 1, quantile_disc(k, 0.5) FROM a GROUP BY k".into(), None),
    ];
    let queries: Vec<(&str, &str)> = queries.iter().map(|(ours, theirs)| (&ours[..], theirs.as_deref().unwrap_or(ours))).collect();
    compare_rewritten("quantiles", &queries);
}

/// What only we do like that, or what's hard to compare.
#[test]
fn unusual_quantiles() {
    let mut engine = engine();
    let floats = |values: &[f64]| values.iter().map(|value| Some(value.to_bits() as i64)).collect::<Vec<_>>();
    engine.add("n", table(&[TestColumn::new("x", Type::Int32, vec![Some(1), Some(2), Some(4), Some(10), None], true)]));
    engine.add("f", table(&[TestColumn::new("x", Type::Float64, floats(&[f64::NEG_INFINITY, -1e308, 1e308, f64::INFINITY]), false)]));
    engine.add("nans", table(&[TestColumn::new("x", Type::Float64, floats(&[f64::NAN, 1.0, 2.0]), false)]));
    engine.add("large", table(&[TestColumn::new("x", Type::Int64, vec![Some(i64::MAX - 10), Some(i64::MAX)], false)]));
    engine.add("ties", table(&[TestColumn::new("x", Type::Int32, vec![Some(3), Some(1), Some(3), Some(1), Some(2), None, None, None], true)]));
    let query = |sql: &str| engine.query(sql).unwrap_or_else(|error| panic!("{sql}: {error}")).rows.iter().map(|row| row.map(|value| value.map_or("NULL".into(), |value| value.to_string())).collect::<Vec<_>>().join(" ")).collect::<Vec<_>>().join("; ");
    for (sql, expected) in [
        // Exactly the fraction that was written. With floats, 0.7 of the way from 4 to 10 would be 8.200000000000001.
        ("SELECT quantile_cont(x, 0.9), quantile_cont(x, 0.3), quantile_cont(x, 0.3::FLOAT) FROM n", "8.2 1.9 1.9"),
        ("SELECT quantile_disc(x, [0.25, 0.250001]) FROM n", "[1, 2]"),
        // A decimal becomes a float, as for the average. DuckDB returns 1.90, a decimal.
        ("SELECT quantile_cont(x::DECIMAL(9, 2), 0.3), median(x::DECIMAL(9, 2)) FROM n", "1.9 3.0"),
        // The approximate ones are exact, but have the type of the values.
        ("SELECT approx_quantile(x, 0.5), approx_quantile(x, 0.3), approx_quantile(x, [0.5, 1]), approx_median(x) FROM n", "3 2 [3, 10] 3"),
        ("SELECT approx_percentile_cont(x, 0.5), approx_percentile_cont(0.3) WITHIN GROUP (ORDER BY x DESC) FROM n", "3 5"),
        ("SELECT approx_quantile(DATE '2020-01-01' + x, 0.5), approx_quantile(x::DECIMAL(9, 2), 0.3), approx_quantile(x::DOUBLE, 0.3) FROM n", "2020-01-04 1.90 1.9"),
        ("SELECT approx_quantile(x, 0.5), approx_quantile(-x, 0.5), approx_quantile(DATE '2020-01-01' + x, 0.5) FROM n WHERE x < 3", "2 -2 2020-01-03"),
        ("SELECT approx_quantile(x, 0.5), approx_quantile(x, 0.2) FROM large", "9223372036854775802 9223372036854775799"),
        // So far apart that their distance doesn't fit.
        ("SELECT approx_quantile(x, [0, 0.5, 1]), approx_quantile(x, 0.25) = -4611686018427387904 FROM (VALUES ('-9223372036854775808'::BIGINT), ('9223372036854775807')) AS far (x)", "[-9223372036854775808, 0, 9223372036854775807] true"),
        ("SELECT approx_quantile(x, 0.5) FROM (VALUES (TIMESTAMP '0001-01-01'), ('294247-01-01')) AS far (x)", "147124-01-02 00:00:00"),
        ("SELECT quantile_cont(x * INTERVAL '1 hour', 0.25), median(x * INTERVAL '1 hour'), quantile_disc(x * INTERVAL '1 hour', 0.3), mode(x * INTERVAL '1 day'), approx_quantile(x * INTERVAL '1 hour', 0.5) FROM n", "01:45:00 03:00:00 02:00:00 1 day 03:00:00"),
        // Infinite values, and very large ones.
        ("SELECT quantile_cont(x, 0.1), quantile_cont(x, 0.5), quantile_cont(x, 0.4), quantile_cont(x, 0.9), quantile_cont(x, 1) FROM f", "-inf 0.0 -6.000000000000001e+307 inf inf"),
        ("SELECT quantile_cont(x, 0.5), quantile_cont(x, 0.9), quantile_disc(x, 1), mode(x) FROM nans", "2.0 nan nan 1.0"),
        ("SELECT mode(x), mode() WITHIN GROUP (ORDER BY x DESC), mode(x) FILTER (WHERE x < 3), mode(x) FILTER (WHERE x > 3) FROM ties", "1 3 1 NULL"),
        // There's no list without any values.
        ("SELECT quantile_cont(x, [0.5]), quantile_disc(x, [0.5]), quantile_disc(x, 0.5) FROM n WHERE x > 100", "NULL NULL NULL"),
        ("SELECT x IS NULL, quantile_disc(x, [0.5]) FROM n GROUP BY 1 ORDER BY 1", "false [2]; true NULL"),
        ("SELECT median(x) + quantile_cont(x, 0.5) + quantile_cont(x, 1/2) FROM n", "9.0"),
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
        ("quantile_cont(a, 1.5)", "`1.5` isn't between 0 and 1"),
        ("quantile_cont(a, -0.5)", "`-0.5` isn't between 0 and 1"),
        ("quantile_cont(a, [0.5, 2])", "`2` isn't between 0 and 1"),
        ("quantile_cont(a, a)", "`a` isn't a constant number"),
        ("quantile_cont(a, NULL)", "`NULL` isn't a constant number"),
        ("quantile_cont(a, '0.5')", "isn't a constant number"),
        ("quantile_cont(a)", "quantile_cont(a)"),
        ("quantile_cont(a, [])", "without any fractions"),
        ("quantile_cont(s, 0.5)", "nothing between two values of VARCHAR"),
        ("approx_quantile(s, 0.5)", "nothing between two values of VARCHAR"),
        ("quantile_cont([a], 0.5)", "it's of BIGINT[]"),
        ("percentile_cont(0.5) WITHIN GROUP (ORDER BY a, s)", "can only have one order"),
        ("percentile_cont(0.5 ORDER BY a)", "its order comes after `WITHIN GROUP`"),
        ("mode(DISTINCT a)", "mode(DISTINCT a)"),
        ("mode()", "needs a value"),
        ("median(a, 0.5)", "median(a, 0.5)"),
        ("mode(a) OVER (ORDER BY a)", "only possible for whole partitions"),
        ("quantile_disc(s, 0.5) OVER (ORDER BY a)", "only possible for whole partitions"),
        ("median(DISTINCT a) OVER (ORDER BY a)", "only possible for whole partitions"),
    ] {
        let given = error(&format!("SELECT {item} FROM t"));
        assert!(given.contains(reason), "{item}: {given}");
    }
}
