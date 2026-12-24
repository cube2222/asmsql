//! Conditions on text and functions of it, compared with DuckDB.

use crate::{common::*, memory::table};
use runtime::{Engine, Filtering, Options, Type};
use std::path::PathBuf;

/// Texts of a certain kind.
fn texts(kind: &str, random: &mut Random) -> Vec<String> {
    let words = ["kiosk", "Kiosk", "KİOSK", "görl", "GÖRL", "straße", "рост", "РОСТ", "😀", "a", "b", "é", "É", "_", "%", "x-1", "The", "end"];
    let mut word = || random.pick(&words).to_string();
    let mut texts: Vec<String> = match kind {
        // At most 12 bytes, and around that.
        "short" => (0..150).map(|i| [word(), " ".repeat(i % 3), word()].concat().chars().take(i % 13).collect()).collect(),
        "urls" => (0..300).map(|i| format!("https://example{}.com/{}/{}?id={}", i % 7, word(), word(), i * 7919 % 1000)).collect(),
        "sentences" => (0..200).map(|i| (0..i % 40).map(|_| word()).collect::<Vec<_>>().join(" ")).collect(),
        // They only differ after the first 260 bytes, which is more than DuckDB has in the footer.
        "long" => (0..40).map(|i| format!("{}{:03}{}", "same ".repeat(52), i, word())).collect(),
        _ => unreachable!("there is no {kind}"),
    };
    texts.push(String::new());
    texts.sort();
    texts
}

fn text_columns(rows: usize, random: &mut Random) -> Vec<TestColumn> {
    let mut column = |kind: &str, is_sorted: bool, nulls: usize| {
        let texts = texts(kind, random);
        let mut values: Vec<i64> = (0..rows).map(|_| random.below(texts.len()) as i64).collect();
        if is_sorted {
            values.sort();
        }
        let values = values.into_iter().map(|value| (random.below(100) >= nulls).then_some(value)).collect();
        let name = format!("{kind}{}_{nulls}", if is_sorted { "_sorted" } else { "" });
        TestColumn { texts, ..TestColumn::new(name, Type::Text, values, nulls > 0) }
    };
    let mut columns = vec![
        column("short", false, 0),
        column("short", false, 20),
        column("short", true, 0),
        column("urls", false, 0),
        column("urls", true, 5),
        column("sentences", false, 30),
        column("sentences", true, 0),
        column("long", true, 0),
        column("long", false, 90),
    ];
    let numbers = (0..rows).map(|row| Some(row as i64)).collect();
    columns.push(TestColumn::new("n", Type::Int32, numbers, false));
    let numbers = (0..rows).map(|_| (random.below(5) > 0).then(|| random.below(100) as i64)).collect();
    columns.push(TestColumn::new("m", Type::Int64, numbers, true));
    columns
}

fn quoted(text: &str) -> String {
    format!("'{}'", text.replace('\'', "''"))
}

/// A pattern that often matches this text.
fn pattern(text: &str, random: &mut Random) -> String {
    let mut pattern = String::new();
    let mut chars = text.chars().peekable();
    while chars.peek().is_some() {
        match random.below(8) {
            0 | 1 => {
                pattern.push('%');
                let skipped = *random.pick(&[0, 1, 5, 40]);
                (0..skipped).for_each(|_| _ = chars.next());
            }
            2 => pattern.extend(chars.next().map(|_| '_')),
            _ => {
                for char in chars.by_ref().take(1 + random.below(12)) {
                    pattern.extend(if ['%', '_'].contains(&char) { Some('\\') } else { None });
                    pattern.push(char);
                }
            }
        }
    }
    pattern
}

/// One of the columns, or something that's made from them and is text again.
fn derived(columns: &[TestColumn], depth: usize, random: &mut Random) -> String {
    let texts: Vec<&TestColumn> = columns.iter().filter(|column| column.ty == Type::Text).collect();
    let column = *random.pick(&texts);
    let constant = |random: &mut Random| quoted(random.pick(&column.texts));
    let mut value = |random: &mut Random| if random.below(4) == 0 { constant(random) } else { derived(columns, depth.saturating_sub(1), random) };
    match random.below(if depth == 0 { 1 } else { 9 }) {
        0 | 1 => column.name.clone(),
        2 | 3 => {
            let (start, len) = (random.below(40) as i64 - 20, random.below(30));
            let text = derived(columns, depth - 1, random);
            [format!("substring({text}, {start}, {len})"), format!("substring({text}, {start})"), format!("substring({text} FROM {start} FOR {len})")][random.below(3)].clone()
        }
        4 | 5 => format!("CASE WHEN {} THEN {} ELSE {} END", condition(columns, random), value(random), value(random)),
        6 => format!("CASE WHEN {} THEN {} WHEN {} THEN {} END", condition(columns, random), value(random), condition(columns, random), value(random)),
        7 => format!("coalesce({}, {})", derived(columns, depth - 1, random), value(random)),
        _ => format!("nullif({}, {})", derived(columns, depth - 1, random), value(random)),
    }
}

/// Something about one or two of the columns.
fn condition(columns: &[TestColumn], random: &mut Random) -> String {
    let texts: Vec<&TestColumn> = columns.iter().filter(|column| column.ty == Type::Text).collect();
    let column = *random.pick(&texts);
    let name = &if random.below(6) == 0 { derived(columns, 1, random) } else { column.name.clone() };
    let sample = |random: &mut Random| {
        let text = random.pick(&column.texts);
        // Also some that aren't in the column.
        let most = *random.pick(&[3, 11, 1000, 1000]);
        text.chars().take(most).collect::<String>()
    };
    let op = *random.pick(&["=", "<>", "<", "<=", ">", ">="]);
    let not = *random.pick(&["", "", "NOT "]);
    match random.below(12) {
        0 | 1 => format!("{name} {op} {}", quoted(&sample(random))),
        2 => format!("{name} {not}BETWEEN {} AND {}", quoted(&sample(random)), quoted(&sample(random))),
        3 | 4 => {
            let size = *random.pick(&[1, 3, 8, 60]);
            let list: Vec<String> = (0..size).map(|_| quoted(&sample(random))).collect();
            format!("{name} {not}IN ({})", list.join(", "))
        }
        5..8 => {
            let text = sample(random);
            let pattern = pattern(&text, random);
            format!("{name} {not}{} {} ESCAPE '\\'", random.pick(&["LIKE", "ILIKE"]), quoted(&pattern))
        }
        8 => format!("{name} {op} {}", if random.below(3) == 0 { derived(columns, 1, random) } else { random.pick(&texts).name.clone() }),
        9 => format!("{}({name}) {op} {}", random.pick(&["length", "strlen"]), random.below(60)),
        10 => format!("{name} IS {not}NULL"),
        _ => format!("{} {op} {}", random.pick(&["n", "m"]), random.below(100)),
    }
}

fn queries(columns: &[TestColumn], count: usize, random: &mut Random) -> Vec<String> {
    let mut query = || {
        let mut filter = condition(columns, random);
        for _ in 0..random.below(4) {
            let not = random.pick(&["", "", "NOT "]);
            filter = format!("{not}({filter}) {} {}", random.pick(&["AND", "AND", "OR"]), condition(columns, random));
        }
        let text = &if random.below(2) == 0 { derived(columns, 2, random) } else { columns[random.below(9)].name.clone() };
        let other = condition(columns, random);
        match random.below(8) {
            6 => format!("SELECT {text} AS x, count(*), min({}) FROM t WHERE {filter} GROUP BY x", derived(columns, 2, random)),
            7 => format!("SELECT max({text}), min({}), substring(max({text}), 2, 15) FROM t WHERE {filter}", derived(columns, 1, random)),
            0 => format!("SELECT n, {text}, length({text}), {other} FROM t WHERE {filter}"),
            1 => format!("SELECT strlen({text}) AS s, count(*), sum(n) FROM t WHERE {filter} GROUP BY s"),
            2 => format!("SELECT {other} AS c, count({text}), max(length({text})) FROM t WHERE {filter} GROUP BY c"),
            _ => format!("SELECT count(*), sum(n), count({text}), sum(length({text})) FROM t WHERE {filter}"),
        }
    };
    let mut queries: Vec<String> = (0..count).map(|_| query()).collect();
    // Several filters that need the same columns, some of which are also part of the result.
    for _ in 0..count / 5 {
        let mut compared = || format!("{} {} {}", columns[random.below(3)].name, random.pick(&["<>", "<", ">="]), columns[random.below(3)].name);
        let [a, b, c, d] = [compared(), compared(), compared(), compared()];
        let e = format!("{} > 'k'", columns[random.below(3)].name);
        let filter = format!("{b} AND {c} AND n + 1 > 5 AND ({d} OR n < 50) AND ({e} OR n > 90) AND ({e} OR m < 50)");
        queries.push(format!("SELECT n, {a}, {} FROM t WHERE {filter}", columns[random.below(3)].name));
    }
    queries
}

fn compare(rows: usize, count: usize) {
    let random = &mut Random(rows as u64);
    let columns = text_columns(rows, random);
    let queries = queries(&columns, count, random);
    let directory = Directory::new(&format!("text-test-{rows}"));
    let mut setup = create_table(&columns, &directory.0);
    let files: Vec<PathBuf> = [("v1", 2048), ("v2", 2048), ("v1", 122_880)].iter().map(|(version, size)| {
        let path = directory.0.join(format!("{version}_{size}.parquet"));
        setup += &format!("COPY t TO '{}' (FORMAT parquet, PARQUET_VERSION {version}, ROW_GROUP_SIZE {size});\n", path.display());
        path
    }).collect();
    let expected = expected(&setup, &queries);
    std::thread::scope(|scope| {
        for file in [None].into_iter().chain(files.iter().map(Some)) {
            let (columns, queries, expected) = (&columns, &queries, &expected);
            scope.spawn(move || {
                let mut engines = filtering_engines();
                for engine in &mut engines {
                    match file {
                        None => engine.add("t", table(columns)),
                        Some(file) => engine.add("t", engine.open(&[file]).unwrap()),
                    }
                }
                for (i, (query, expected)) in queries.iter().zip(expected).enumerate() {
                    // Each file gets another way to filter.
                    let engine = &engines[(i + file.map_or(0, |file| file.as_os_str().len() + file.to_string_lossy().contains("v1") as usize)) % engines.len()];
                    check(&format!("{query} -- {file:?}"), engine.query(query), expected);
                }
            });
        }
    });
    let filtered = expected.iter().filter(|rows| rows.is_empty() || matches!(&rows[0][0], Some(Cell::Number(0)))).count();
    println!("{} queries over {rows} rows, {filtered} without any rows left", queries.len());
}

#[test]
fn few_rows() {
    [0, 1, 70].into_iter().for_each(|rows| compare(rows, 300));
}

#[test]
fn many_rows() {
    compare(20_000, 600);
}

/// Rows and groups that are sorted by strings that are made from others, often together with other keys.
fn sorted_queries(columns: &[TestColumn], count: usize, random: &mut Random) -> Vec<RowQuery> {
    let mut query = || {
        let filter = condition(columns, random);
        let mut keys: Vec<String> = (0..1 + random.below(2)).map(|_| derived(columns, 2, random)).collect();
        let column = &columns[random.below(3)].name;
        keys.insert(random.below(keys.len() + 1), random.pick(&["n", "m", "n % 3", column]).to_string());
        let grouped = random.below(3) == 0;
        let other = if grouped { "count(*)".into() } else { derived(columns, 2, random) };
        let group_by = if grouped { format!(" GROUP BY {}", keys.join(", ")) } else { String::new() };
        let outputs = [other, "'a constant that is longer'".into(), keys[random.below(keys.len())].clone()].join(", ");
        let order: Vec<String> = keys.iter().map(|key| format!("{key}{}{}", random.pick(&["", " DESC"]), random.pick(&["", " NULLS FIRST"]))).collect();
        let (from, order) = (format!("FROM t WHERE {filter}{group_by}"), order.join(", "));
        let (limit, offset) = (*random.pick(&[None, Some(1), Some(10), Some(500)]), *random.pick(&[0, 0, 3]));
        let end = limit.map_or(String::new(), |limit| format!(" LIMIT {limit}")) + &format!(" OFFSET {offset}");
        RowQuery {
            sql: format!("SELECT {outputs} {from} ORDER BY {order}{end}"),
            all: format!("SELECT {outputs}, false, {} {from} ORDER BY {order}", keys.join(", ")),
            outputs: 3,
            sorts: true,
            grouped,
            offset,
            limit,
        }
    };
    (0..count).map(|_| query()).collect()
}

/// Sorts by strings, and rows with strings by something else.
fn compare_rows(rows: usize, count: usize) {
    let random = &mut Random(rows as u64);
    let columns = text_columns(rows, random);
    let queries = [row_queries(&columns, "t", count, rows as u64), sorted_queries(&columns, count / 2, random)].concat();
    let directory = Directory::new(&format!("text-rows-test-{rows}"));
    let mut setup = create_table(&columns, &directory.0);
    let files = [("v1", 2048), ("v2", 2048), ("v2", 122_880)].map(|(version, size)| {
        let path = directory.0.join(format!("{version}_{size}.parquet"));
        setup += &format!("COPY t TO '{}' (FORMAT parquet, PARQUET_VERSION {version}, ROW_GROUP_SIZE {size});\n", path.display());
        path
    });
    let expected = expected_in_order(&setup, &queries);
    std::thread::scope(|scope| {
        for file in [None].into_iter().chain(files.iter().map(Some)) {
            let (columns, queries, expected) = (&columns, &queries, &expected);
            scope.spawn(move || {
                let mut engines = sorting_engines();
                for (_, engine) in &mut engines {
                    match file {
                        None => engine.add("t", table(columns)),
                        Some(file) => engine.add("t", engine.open(&[file]).unwrap()),
                    }
                }
                for (query, expected) in queries.iter().zip(expected) {
                    for (name, engine) in &engines {
                        check_rows(&format!("{name}, {file:?}, {rows} rows"), query, engine.query(&query.sql), expected);
                    }
                }
            });
        }
    });
}

#[test]
fn few_sorted_rows() {
    [0, 1, 9, 100].into_iter().for_each(|rows| compare_rows(rows, 300));
}

#[test]
fn many_sorted_rows() {
    compare_rows(2049, 200);
    compare_rows(20_003, 120);
}

/// `LIKE` where DuckDB is different, or where both others were a reason to choose something.
#[test]
fn unusual_patterns() {
    let texts = ["a%b", "axb", "a\\", "a\\b", "ab", "", "\u{212a}", "k", "İ", "i", "ς", "σ", "ſ", "s", "Å", "å", "e\u{301}"];
    let values = (0..texts.len() as i64).map(Some).collect();
    let columns = [TestColumn { texts: texts.map(String::from).to_vec(), ..TestColumn::new("x", Type::Text, values, false) }];
    let mut engine = engine();
    engine.add("t", table(&columns));
    let matching = |filter: &str| -> Vec<String> {
        let result = engine.query(&format!("SELECT x FROM t WHERE {filter}")).unwrap();
        result.rows.iter().map(|mut row| row.next().unwrap().unwrap().to_string()).collect()
    };
    // Without `ESCAPE`, a backslash is an ordinary character in DuckDB.
    assert_eq!(matching("x LIKE 'a\\%b'"), ["a%b"]);
    assert_eq!(matching("x LIKE 'a\\\\b'"), ["a\\b"]);
    assert_eq!(matching("x LIKE 'a\\b'"), ["ab"]);
    assert_eq!(matching("x LIKE 'a\\'"), ["a\\"]);
    assert_eq!(matching("x LIKE 'a\\%' ESCAPE ''"), ["a\\", "a\\b"]);
    assert_eq!(matching("x LIKE 'a!%b' ESCAPE '!'"), ["a%b"]);
    assert_eq!(matching("x ~~ 'a_b' AND x !~~ '%x%'"), ["a%b", "a\\b"]);
    // Both others agree on the first and the last one. For those in between, it's as in DuckDB.
    assert_eq!(matching("x ILIKE 'K'"), ["\u{212a}", "k"]);
    assert_eq!(matching("x ILIKE 'I'"), ["İ", "i"]);
    assert_eq!(matching("x ILIKE 'Σ'"), ["σ"]);
    assert_eq!(matching("x ILIKE 'S'"), ["s"]);
    assert_eq!(matching("x ILIKE 'å'"), ["Å", "å"]);
    assert_eq!(matching("x LIKE '__'"), ["a\\", "ab", "e\u{301}"]);
    for filter in ["x LIKE 'a!' ESCAPE '!'", "x LIKE 'a' ESCAPE 'ab'", "x LIKE x", "x LIKE NULL", "x IN ('a', NULL)", "x IN (1)", "length(1) = 1"] {
        assert!(matches!(engine.query(&format!("SELECT x FROM t WHERE {filter}")), Err(runtime::Error::Compiler(_))), "{filter}");
    }
}

/// Whether a query fails only depends on the rows that pass all other conditions, and not on the order of these, or on which
/// one is faster.
#[test]
fn conditions_that_can_fail() {
    let random = &mut Random(1);
    let rows = 30_000;
    let mut columns = text_columns(rows, random);
    // Large numbers only come with a certain word.
    let urls = columns.iter().find(|column| column.name == "urls_0").unwrap();
    let is_large: Vec<bool> = (0..rows).map(|row| urls.texts[urls.values[row].unwrap() as usize].contains("рост")).collect();
    let large = is_large.iter().map(|is_large| Some(if *is_large { i32::MAX as i64 } else { 5 })).collect();
    columns.push(TestColumn::new("large", Type::Int32, large, false));
    let directory = Directory::new("text-test-failing");
    let file = directory.0.join("t.parquet");
    duckdb(&format!("{}COPY t TO '{}' (FORMAT parquet, ROW_GROUP_SIZE 2048);\n", create_table(&columns, &directory.0), file.display()));
    for filtering in [Filtering::First, Filtering::Together, Filtering::Adaptive, Filtering::AnyOrder] {
        let mut engine = Engine::new(Options { threads: 3, filtering, ..Default::default() });
        engine.add("memory", table(&columns));
        engine.add("file", engine.open(&[&file]).unwrap());
        for table in ["memory", "file"] {
            let run = |filter: &str| engine.query(&format!("SELECT count(*) FROM {table} WHERE {filter}"));
            let others = "short_0 <> 'x' AND length(urls_0) > 5 AND n >= 0";
            for filter in [
                format!("large + n > 5 AND {others} AND urls_0 NOT LIKE '%рост%'"),
                format!("urls_0 NOT LIKE '%рост%' AND {others} AND large + n > 5"),
            ] {
                assert!(run(&filter).is_ok(), "{filtering:?}, {filter}");
            }
            for filter in [format!("large + n > 5 AND {others}"), format!("urls_0 LIKE '%рост%' AND {others} AND large + n > 5")] {
                let error = run(&filter).unwrap_err();
                assert!(matches!(error, runtime::Error::Compiler(compiler::Error::OutOfRange)), "{filtering:?}, {filter}: {error}");
            }
        }
    }
}
