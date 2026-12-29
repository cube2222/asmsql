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
    let value = |random: &mut Random| if random.below(4) == 0 { constant(random) } else { derived(columns, depth.saturating_sub(1), random) };
    let simple = ["[a-z]+", "([\\pL\\pN_]+) ?([\\pL\\pN_]*)", "^(.*?)[ /]", "[^a-f]", ".$", "(a|b)*", "([^ ]+) (.*)"];
    match random.below(if depth == 0 { 1 } else { 14 }) {
        0 | 1 => column.name.clone(),
        9 => format!("regexp_replace({}, '{}', '{}', '{}')", derived(columns, depth - 1, random), random.pick(&simple), random.pick(&["", "<\\0>", "a longer replacement"]), random.pick(&["", "g"])),
        10 => format!("regexp_extract({}, '{}')", derived(columns, depth - 1, random), random.pick(&simple)),
        11 => format!("{}({})", random.pick(&["upper", "lower"]), derived(columns, depth - 1, random)),
        12 => format!("({} || '{}' || {})", derived(columns, depth - 1, random), random.pick(&["", "/", " and É ", "something longer in between"]), value(random)),
        13 => format!("concat({}, n, {})", value(random), derived(columns, depth - 1, random)),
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
    let op = *random.pick(&["=", "<>", "<", "<=", ">", ">=", "IS DISTINCT FROM", "IS NOT DISTINCT FROM"]);
    let not = *random.pick(&["", "", "NOT "]);
    match random.below(13) {
        0 | 1 => format!("{name} {op} {}", quoted(&sample(random))),
        11 => format!("{not}regexp_matches({name}, '{}')", random.pick(&["[0-9]{2}", "^[^a]", "a.*b.*c", "foo|bar|the", "[a-z]$"])),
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
        match random.below(11) {
            8 => format!("SELECT {text} AS x, count(DISTINCT {}), count(DISTINCT n), min({}) FROM t WHERE {filter} GROUP BY x", derived(columns, 2, random), derived(columns, 1, random)),
            9 => format!("SELECT count(DISTINCT {text}), max({}), count(DISTINCT ({other})) FROM t WHERE {filter}", derived(columns, 1, random)),
            10 => format!("SELECT DISTINCT {text}, {other} FROM t WHERE {filter}"),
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
        // Then the result has all of the keys, because it can't be sorted by anything else.
        let distinct = random.below(3) == 0;
        let select = if distinct { "SELECT DISTINCT" } else { "SELECT" };
        let used = if distinct { keys.join(", ") } else { keys[random.below(keys.len())].clone() };
        let outputs = [other, "'a constant that is longer'".into(), used].join(", ");
        let order: Vec<String> = keys.iter().map(|key| format!("{key}{}{}", random.pick(&["", " DESC"]), random.pick(&["", " NULLS FIRST"]))).collect();
        let (from, order) = (format!("FROM t WHERE {filter}{group_by}"), order.join(", "));
        let (limit, offset) = (*random.pick(&[None, Some(1), Some(10), Some(500)]), *random.pick(&[0, 0, 3]));
        let end = limit.map_or(String::new(), |limit| format!(" LIMIT {limit}")) + &format!(" OFFSET {offset}");
        RowQuery {
            sql: format!("{select} {outputs} {from} ORDER BY {order}{end}"),
            all: format!("{select} {outputs}, false, {} {from} ORDER BY {order}", keys.join(", ")),
            outputs: if distinct { 2 + keys.len() } else { 3 },
            sorts: true,
            grouped: grouped || distinct,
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
                        Some(file) => {
                            let t = engine.open(&[file]).unwrap();
                            engine.add("t", t);
                        }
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

/// A regular expression that often matches some of the texts below.
fn regex(depth: usize, random: &mut Random) -> String {
    const PARTS: [&str; 45] = [
        "a", "b", "aa", "ab", "k", "é", "€", " ", ".", "[ab]", "[^a]", "[a-z]", "[A-Z_]", "\\w", "\\W", "\\d", "\\D", "\\s", "\\S", "[é-€]", "[^é]", "[[:alpha:]]", "www\\.", "https?", "://", "/", "[^/]", "com", "^", "$", "\\b",
        "\\B", "(?i:K)", "(?i)é", "(?s:.)", "(?m:^)", "(?m:$)", "\\x61", "\\pL", "\\PL", "\\p{Lu}", "\\p{^Latin}", "[\\p{Greek}\\p{Nd}_]", "(?i:\\p{Ll})", "[^\\pL]",
    ];
    const REPEATED: [&str; 16] = ["*", "+", "?", "*", "+", "*?", "+?", "??", "{2}", "{2,}", "{1,3}", "{0,2}?", "{0,}?", "{2,3}?", "{0}", "{3}"];
    match random.below(if depth == 0 { 3 } else { 10 }) {
        0..3 => random.pick(&PARTS).to_string(),
        3..5 => (0..2 + random.below(3)).map(|_| regex(depth - 1, random)).collect(),
        5 => (0..2 + random.below(2)).map(|_| regex(depth - 1, random)).collect::<Vec<_>>().join("|"),
        6 => format!("({})", regex(depth - 1, random)),
        _ => format!("{}{}){}", random.pick(&["(", "(?:"]), regex(depth - 1, random), random.pick(&REPEATED)),
    }
}

/// All three functions with random patterns. They have to match the same part of a string as in DuckDB, which uses RE2, with
/// the same groups.
///
/// The exception is `\w` and everything like it, which is only about ASCII there, so it's only tested with that. RE2 also finds
/// `\B` between the bytes of a character. Then `regexp_replace` tears the character apart, and DuckDB stops working altogether.
#[test]
fn regular_expressions() {
    let setting = |name: &str, default: usize| std::env::var(name).map_or(default, |value| value.parse().unwrap());
    let random = &mut Random(1);
    let words = ["a", "b", "aab", "k", "K", "é", "É", "€", " ", "\n", "_", "7", "42", "www.", "https://", "http://", "/", "example.com", "ab", "aaaaaaaaaaaaaaaaaaaa", "\u{212a}", "λΣ", "Жж", "٣", "字", "×"];
    let mut texts: Vec<String> = (0..60).map(|i| (0..random.below([3, 8, 25][i % 3])).map(|_| *random.pick(&words)).collect()).collect();
    // Some are long, with many places that match.
    texts[..3].iter_mut().for_each(|text| *text = (0..400).map(|_| *random.pick(&["a", "b", "ab ", "aab", "k", "é"])).collect());
    texts.push(String::new());
    let rows = 300;
    let values = |random: &mut Random| (0..rows).map(|_| (random.below(20) > 0).then(|| random.below(61) as i64)).collect();
    let column = |name: &str, random: &mut Random| TestColumn { texts: texts.clone(), ..TestColumn::new(name, Type::Text, values(random), true) };
    let ascii = texts.iter().map(|text| text.chars().filter(char::is_ascii).collect()).collect();
    let ascii = TestColumn { texts: ascii, ..column("u", random) };
    let columns = [column("s", random), column("t", random), ascii, TestColumn::new("n", Type::Int32, (0..rows as i64).map(Some).collect(), false)];
    let mut patterns: Vec<String> = [
        "^https?://(?:www\\.)?([^/]+)/.*$", "(a+)+$", "(a*)*", "(a*)+", "(a|b|ab)*k", "(|a)*", "(|a)+", "(a|)*b", "((a*)*)*", "(a?){20}a{20}", "(?:(a)|b)*", "(a)|b", "(a*?)*?b", "(\\b|a)*", "(^)*a", "(a{2}|b){2,}", "x*", "",
        "(a+?)(a*)", "(?:a|(k))+", "[^/]+/", "(.*)a(.*)", "(.*?)a(.*?)", "\\w+$", "((a)|(b)|)+",
    ].map(String::from).to_vec();
    patterns.extend((0..setting("REGEX_ROUNDS", 300)).map(|i| regex(1 + i % 4, random) + ["", "", "", "$"][random.below(4)]));
    let queries: Vec<String> = patterns.iter().map(|pattern| {
        let is_about_ascii = ["\\w", "\\W", "\\d", "\\D", "\\s", "\\S", "\\b", "\\B"].iter().any(|class| pattern.contains(class));
        let [s, t] = if is_about_ascii { ["u"; 2] } else { ["s", "t"] };
        // Now and then, there are fewer than needed.
        let groups = pattern.matches('(').count() - pattern.matches("(?").count() + (random.below(20) == 0) as usize;
        let (group, pattern) = (random.below(3).min(groups), quoted(pattern));
        let with = ["", "<\\0>", "x", "a longer replacement for it, \\0\\0", "\\1", "[\\1]", "\\1-\\2", "[\\2]"];
        let with = quoted(random.pick(&with[..[4, 6, 8][groups.min(2)]]));
        let [a, b, c, d] = [(); 4].map(|()| *random.pick(&["", ", 'i'", ", 's'"]));
        let functions = [
            format!("regexp_matches({s}, {pattern}{a})"),
            format!("regexp_extract({t}, {pattern}, {group}{b})"),
            format!("regexp_replace({s}, {pattern}, {with}{c})"),
            format!("regexp_replace({t}, {pattern}, {with}, '{}g')", d.trim_matches([',', ' ', '\''])),
        ];
        match random.below(4) {
            0 => format!("SELECT n, {} FROM t WHERE {}", functions[1..].join(", "), functions[0]),
            1 => format!("SELECT {} AS x, count(*), min({}), max(n) FROM t GROUP BY x", functions[1 + random.below(3)], functions[1 + random.below(3)]),
            2 => format!("SELECT n, length({}), {} LIKE '%a%' FROM t WHERE n % 3 = 0", functions[2], functions[3]),
            _ => format!("SELECT n, {} FROM t", functions.join(", ")),
        }
    }).collect();
    let directory = Directory::new("regex-test");
    let file = directory.0.join("t.parquet");
    let setup = format!("{}COPY t TO '{}' (FORMAT parquet);\n", create_table(&columns, &directory.0), file.display());
    let expected = results(&setup, &queries);
    let mut engine = engine();
    engine.add("t", table(&columns));
    let mut from_file = crate::common::engine();
    from_file.add("t", from_file.open(&[&file]).unwrap());
    let mut rejected = 0;
    for (query, expected) in queries.iter().zip(&expected) {
        for engine in [&engine, &from_file] {
            match (engine.query(query), expected) {
                (Err(_), Err(_)) => rejected += 1,
                // For DuckDB, a group that doesn't exist is an empty string, or an error if there's a row that needs it.
                (Err(error), Ok(_)) if ["doesn't have", "the replacement needs"].iter().any(|reason| error.to_string().contains(reason)) => rejected += 1,
                (ours, Ok(expected)) => check(query, ours, expected),
                (Ok(_), Err(error)) => panic!("{query}: should have failed with {error}"),
            }
        }
    }
    println!("{} queries, of which {} are rejected", queries.len(), rejected / 2);
    assert!(rejected / 2 < queries.len() / 2);
}

/// A query can need new strings and also something that's made from them, and each of the two for other rows, because filters
/// leave fewer and fewer of them.
#[test]
fn new_strings_that_are_needed_more_than_once() {
    let mut random = Random(5);
    let rows = 20_000;
    // Some of them are in dictionaries, and the others are too many for that.
    let texts: Vec<String> = (0..rows).map(|i| format!("{} item {}, of {i} pieces", random.pick(&["one", "another", "no"]), random.below(100))).collect();
    let all = |values: Vec<i64>| values.into_iter().map(Some).collect::<Vec<_>>();
    let nulls = (0..rows as i64).map(|i| (random.below(4) > 0).then_some(i)).collect();
    let columns = [
        TestColumn { texts: texts.clone(), ..TestColumn::new("many", Type::Text, all((0..rows as i64).collect()), false) },
        TestColumn { texts: texts.clone(), ..TestColumn::new("few", Type::Text, all((0..rows).map(|_| random.below(500) as i64).collect()), false) },
        TestColumn { texts, ..TestColumn::new("nulls", Type::Text, nulls, true) },
        TestColumn { texts: vec!["one".into(), "no item".into(), "a".into()], ..TestColumn::new("other", Type::Text, all((0..rows).map(|_| random.below(3) as i64).collect()), false) },
        TestColumn::new("n", Type::Int32, all((0..rows as i64).collect()), false),
        TestColumn::new("m", Type::Int32, all((0..rows).map(|_| random.below(1000) as i64).collect()), false),
    ];
    let mut queries = vec![];
    for column in ["many", "few", "nulls"] {
        let new = format!("regexp_replace({column}, '[0-9]+', '<the number \\0>', 'g')");
        let again = format!("regexp_replace({new}, '[a-z]+', '\\0 and \\0', 'g')");
        let parts = [
            format!("length({new})"), format!("substring({new}, 3, 20)"), again.clone(), format!("regexp_extract({new}, '<[^>]*>')"), format!("length({again})"), format!("upper({new})"),
            format!("({new} || n || other)"), format!("length({column} || other)"), format!("lower(upper({column}) || n || ' Pieces')"),
        ];
        for filter in ["m < 300", "m < 30", "m < 30 AND n % 3 > 0", "TRUE"] {
            for condition in [
                format!("{new} LIKE '%number 1%'"),
                format!("length({new}) > 45"),
                format!("{} LIKE '%1%'", parts[1]),
                format!("{} <> 'x' AND {new} NOT LIKE '%7%'", parts[3]),
                // These need the strings and not only something about them.
                format!("{new} > other"),
                format!("{} > other", parts[1]),
                format!("{} <> other AND {new} > other", parts[3]),
            ] {
                let (one, other) = (random.pick(&parts).clone(), random.pick(&parts).clone());
                let lists = [format!("n, {new}, {one}, {other}"), format!("n, {one}, {new}, {other}"), format!("n, {one}, {other}, {new}")];
                queries.push(format!("SELECT {} FROM t WHERE {filter} AND {condition}", random.pick(&lists)));
                queries.push(format!("SELECT {} FROM t WHERE {condition} AND {filter}", random.pick(&lists)));
            }
        }
    }
    let directory = Directory::new("new-strings-test");
    let file = directory.0.join("t.parquet");
    let setup = format!("{}COPY t TO '{}' (FORMAT parquet, ROW_GROUP_SIZE 10000);\n", create_table(&columns, &directory.0), file.display());
    let expected = expected(&setup, &queries);
    for (name, mut engine) in ["first", "together", "adaptive", "any order"].iter().zip(filtering_engines()) {
        engine.add("t", table(&columns));
        engine.add("file", engine.open(&[&file]).unwrap());
        for (query, expected) in queries.iter().zip(&expected) {
            for sql in [query.clone(), query.replace("FROM t ", "FROM file ")] {
                check(&format!("{sql} -- {name}"), engine.query(&sql), expected);
            }
        }
    }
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
    // A null in a list only matters if nothing else is the same.
    assert_eq!(matching("x IN ('ab', NULL, 's')"), ["ab", "s"]);
    assert_eq!(matching("x NOT IN ('ab', NULL)"), [""; 0]);
    // A null never matches, and a text as its own pattern only if there's no wildcard before a backslash in it.
    assert_eq!(matching("x LIKE NULL OR x NOT LIKE NULL OR x LIKE 'a%' ESCAPE NULL"), [""; 0]);
    assert_eq!(matching("x NOT LIKE x"), ["a\\b"]);
    for filter in ["x LIKE 'a!' ESCAPE '!'", "x LIKE 'a' ESCAPE 'ab'", "x LIKE 1", "x IN (1)", "length(1) = 1"] {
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

/// What comes after a string in memory is no part of it: another string, or its length in a file, which is a point for 46 bytes.
#[test]
fn floats_in_front_of_other_strings() {
    let texts = ["1234567890123456", ".5", "-1234567890123456", ".25", "1234567890123456", "0.00000000000000000000000000000000000000001234"];
    assert_eq!(texts[5].len(), b'.' as usize);
    let expected = [1234567890123456.0, 0.5, -1234567890123456.0, 0.25, 1234567890123456.0, 1.234e-41];
    let directory = Directory::new("text-test-floats");
    let file = directory.0.join("t.parquet");
    let rows = texts.iter().enumerate().map(|(number, text)| format!("({number}, '{text}')")).collect::<Vec<_>>().join(", ");
    duckdb(&format!("COPY (SELECT s FROM (VALUES {rows}) AS v (n, s) ORDER BY n) TO '{}' (FORMAT parquet);\n", file.display()));
    let mut engine = engine();
    engine.add("memory", runtime::MemoryTable::new(vec![("s".into(), runtime::MemoryColumn::text(&texts.map(Some)))]));
    engine.add("file", engine.open(&[&file]).unwrap());
    for table in ["memory", "file"] {
        let result = engine.query(&format!("SELECT CAST(s AS DOUBLE) FROM {table}")).unwrap();
        let floats: Vec<f64> = result.rows.iter().map(|mut row| if let Some(Some(runtime::Value::Float64(float))) = row.next() { float } else { panic!("it's a float") }).collect();
        assert_eq!(floats, expected, "{table}");
    }
}
