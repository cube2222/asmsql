//! `LIKE` with patterns that are calculated. The same pattern as a constant has to match the same texts, and DuckDB has to agree.

use crate::{common::*, memory::table};
use compiler::Pattern;
use runtime::{Engine, Options, Type};

const WORDS: [&str; 24] = ["a", "ab", "b", "%", "%", "_", "\\", "é", "É", "日", "kiosk", "KİOSK", "50%", "a_b", ",", "7", "42", "x y", "aaaa", "straße", "STRAẞE", "\\%", "Ab", "eleven byte"];

/// With a length that's often around 12 bytes.
fn text(random: &mut Random) -> String {
    let len = *random.pick(&[0, 3, 8, 12, 12, 14, 30, 80]);
    let mut text = String::new();
    while text.len() < len {
        text += random.pick(&WORDS);
    }
    text
}

/// A part of a text, sometimes with something else in the middle of it.
fn part(text: &str, random: &mut Random) -> String {
    let mut chars: Vec<char> = text.chars().collect();
    let from = random.below(chars.len() + 1);
    let to = from + random.below((chars.len() - from).min(14) + 1);
    chars = chars[from..to].to_vec();
    if random.below(4) == 0 {
        let at = random.below(chars.len() + 1);
        chars.splice(at..(at + random.below(3)).min(chars.len()), random.pick(&["%", "_", "\\", "\\%", "\\_", "\\\\"]).chars());
    }
    if random.below(3) == 0 {
        chars.retain(|char| !['%', '_', '\\'].contains(char));
    }
    chars.into_iter().collect()
}

/// `s`, two parts of it, and a number that's often in there, all of them with some nulls.
fn columns(rows: usize, nulls: usize, random: &mut Random) -> Vec<TestColumn> {
    let texts: Vec<String> = (0..rows).map(|_| text(random)).collect();
    let parts = ["a", "b"].map(|name| (name, texts.iter().map(|text| part(text, random)).collect::<Vec<_>>()));
    let numbers: Vec<i64> = texts.iter().map(|text| if text.contains("42") { 42 } else if text.contains('7') { 7 } else { random.below(100) as i64 - 20 }).collect();
    let mut column = |name: &str, texts: Vec<String>| {
        let values = (0..rows).map(|row| (random.below(100) >= nulls).then_some(row as i64)).collect();
        TestColumn { texts, ..TestColumn::new(name, Type::Text, values, nulls > 0) }
    };
    let s = column("s", texts);
    let [a, b] = parts.map(|(name, parts)| column(name, parts));
    let number = |row: usize| (random.below(100) >= nulls).then_some(numbers[row]);
    let i = TestColumn::new("i", Type::Int32, (0..rows).map(number).collect(), nulls > 0);
    vec![TestColumn::new("n", Type::Int32, (0..rows as i64).map(Some).collect(), false), s, a, b, i]
}

fn quoted(text: &str) -> String {
    format!("'{}'", text.replace('\'', "''"))
}

/// What a pattern is made of: constants, and the columns with these numbers.
#[derive(Clone)]
enum Piece {
    Constant(&'static str),
    Column(usize),
}

fn random_pattern(random: &mut Random) -> Vec<Piece> {
    let constants = ["%", "%", "%", "%,", ",%", "a%", "_", "\\%", "\\", "a", "%%", "", "é", "\\a", "42"];
    let columns = [2, 2, 3, 4];
    let mut pieces: Vec<Piece> = vec![];
    // Usually with something around it, as most people write it.
    if random.below(4) > 0 {
        pieces.push(Piece::Constant("%"));
    }
    for _ in 0..1 + random.below(3) {
        pieces.push(Piece::Column(*random.pick(&columns)));
        if random.below(3) > 0 {
            pieces.push(Piece::Constant(random.pick(&constants)));
        }
    }
    if random.below(3) == 0 {
        pieces.push(Piece::Constant("%"));
    }
    pieces
}

fn sql(pattern: &[Piece], columns: &[TestColumn]) -> String {
    let pieces: Vec<String> = pattern.iter().map(|piece| match piece {
        Piece::Constant(text) => quoted(text),
        Piece::Column(number) => columns[*number].name.clone(),
    }).collect();
    // A single number isn't a text.
    if pieces.len() == 1 { format!("({} || '')", pieces[0]) } else { format!("({})", pieces.join(" || ")) }
}

/// The pattern in a row, unless it's null.
fn in_row(pattern: &[Piece], columns: &[TestColumn], row: usize) -> Option<String> {
    pattern.iter().map(|piece| match piece {
        Piece::Constant(text) => Some(text.to_string()),
        Piece::Column(number) => columns[*number].value(row).map(|value| value.to_string()),
    }).collect()
}

/// Every row has another pattern, in all places where a condition can be.
#[test]
fn a_pattern_for_each_row() {
    let mut random = Random(1);
    for (rows, nulls) in [(1, 0), (70, 0), (300, 15), (5000, 5)] {
        let columns = columns(rows, nulls, &mut random);
        let mut engines = filtering_engines();
        engines.iter_mut().for_each(|engine| engine.add("t", table(&columns)));
        let count = if rows > 1000 { 60 } else { 150 };
        let mut for_duckdb = vec![];
        let mut all_expected = vec![];
        for number in 0..count {
            let pattern = random_pattern(&mut random);
            let ignores_case = random.below(3) == 0;
            let escape = *random.pick(&[None, None, Some(""), Some("\\"), Some("!"), Some("é")]);
            let (operator, not) = (if ignores_case { "ILIKE" } else { "LIKE" }, *random.pick(&["", "", "NOT "]));
            let condition = format!("s {not}{operator} {}{}", sql(&pattern, &columns), escape.map_or(String::new(), |escape| format!(" ESCAPE '{escape}'")));
            let char = escape.map_or(Some('\\'), |escape| escape.chars().next());
            let patterns: Vec<Option<String>> = (0..rows).map(|row| in_row(&pattern, &columns, row)).collect();
            // There, it's an error if a pattern ends with an escape character, unless nothing says which one it is.
            let is_wrong = |pattern: &String| char.is_some_and(|char| pattern.chars().rev().take_while(|other| *other == char).count() % 2 == 1);
            let wrong: Vec<String> = (0..rows).filter(|row| patterns[*row].as_ref().is_some_and(is_wrong)).map(|row| row.to_string()).collect();
            let expected: Vec<Option<bool>> = (0..rows).map(|row| {
                let (text, pattern) = (columns[1].value(row)?.to_string(), patterns[row].as_ref()?);
                Some(Pattern::new(pattern, char, ignores_case).matches(text.as_bytes()) == not.is_empty())
            }).collect();
            let engine = &engines[number % engines.len()];
            // Then it's the same for us, if the text isn't null either.
            let fails = escape.is_some() && (0..rows).any(|row| expected[row].is_some() && patterns[row].as_ref().is_some_and(is_wrong));
            let result = engine.query(&format!("SELECT n, {condition} FROM t"));
            if fails {
                assert!(result.is_err_and(|error| error.to_string().contains("escape character")), "{condition}");
                continue;
            }
            let ours: Vec<Option<bool>> = cells(&result.unwrap_or_else(|error| panic!("{condition}: {error}"))).iter().map(|row| row[1].as_ref().map(|cell| *cell == Cell::Text("true".into()))).collect();
            for row in 0..rows {
                assert_eq!(ours[row], expected[row], "{condition} in row {row}, where s is {:?}, and the pattern {:?}", columns[1].value(row).map(|text| text.to_string()), patterns[row]);
            }
            let numbers = |wanted: &dyn Fn(Option<bool>) -> bool| -> Vec<Vec<Option<i128>>> { (0..rows).filter(|row| wanted(expected[*row])).map(|row| vec![Some(row as i128)]).collect() };
            let run = |sql: String| crate::common::rows(&engine.query(&sql).unwrap_or_else(|error| panic!("{sql}: {error}")));
            assert_eq!(run(format!("SELECT n FROM t WHERE {condition}")), numbers(&|matches| matches == Some(true)), "{condition}");
            assert_eq!(run(format!("SELECT n FROM t WHERE n % 3 = 0 AND NOT ({condition}) AND length(s) > 2")), {
                let mut rows = numbers(&|matches| matches == Some(false));
                rows.retain(|row| row[0].unwrap() % 3 == 0 && columns[1].value(row[0].unwrap() as usize).unwrap().to_string().chars().count() > 2);
                rows
            }, "{condition}");
            assert_eq!(run(format!("SELECT CASE WHEN {condition} THEN n ELSE -1 END AS x FROM t WHERE CASE WHEN {condition} THEN n ELSE -1 END >= 0")), numbers(&|matches| matches == Some(true)), "{condition}");
            // In DuckDB, it can only have one byte.
            if escape == Some("é") {
                continue;
            }
            // Without `ESCAPE`, there's no escape character there.
            let escaped = if escape.is_none() { format!("{condition} ESCAPE '\\'") } else { condition.clone() };
            let left_out = if wrong.is_empty() { "false".into() } else { format!("n IN ({})", wrong.join(", ")) };
            for_duckdb.push(format!("SELECT n, CASE WHEN {left_out} THEN NULL ELSE {escaped} END FROM t ORDER BY n"));
            all_expected.push((expected, wrong));
        }
        let directory = Directory::new(&format!("calculated-like-{rows}"));
        for ((query, result), (expected, wrong)) in for_duckdb.iter().zip(expected(&create_table(&columns, &directory.0), &for_duckdb)).zip(all_expected) {
            for (row, theirs) in result.iter().enumerate().filter(|(row, _)| !wrong.contains(&row.to_string())) {
                assert_eq!(theirs[1], expected[row].map(|value| Cell::Text(value.to_string())), "DuckDB: {query}, row {row}");
            }
        }
    }
}

/// A single pattern as a constant, and split into constants and values, which are known at different times.
#[test]
fn the_same_as_a_constant() {
    let mut random = Random(2);
    let columns = columns(400, 5, &mut random);
    let numbers = |engine: &Engine, sql: &str| crate::common::rows(&engine.query(sql).unwrap_or_else(|error| panic!("{sql}: {error}")));
    let mut matching = 0;
    for _ in 0..250 {
        let text = text(&mut random);
        let pattern: Vec<String> = (0..1 + random.below(3)).map(|_| part(&text, &mut random)).collect();
        let pattern = format!("{}{}{}", random.pick(&["%", "%", ""]), pattern.join("%"), random.pick(&["%", "%", ""]));
        // Some are values of another table with a single row.
        let (mut rest, mut values, mut parts): (Vec<char>, Vec<String>, Vec<String>) = (pattern.chars().collect(), vec![], vec![]);
        while !rest.is_empty() {
            let part: String = rest.drain(..1 + random.below(rest.len())).collect();
            if random.below(3) == 0 {
                parts.push(quoted(&part));
            } else {
                parts.push(format!("v{}", values.len()));
                values.push(part);
            }
        }
        if values.is_empty() {
            parts.push("v0".into());
            values.push(String::new());
        }
        let mut engine = engine();
        engine.add("t", table(&columns));
        let of_value = |(number, text): (usize, &String)| TestColumn { texts: vec![text.clone()], ..TestColumn::new(format!("v{number}"), Type::Text, vec![Some(0)], false) };
        engine.add("p", table(&values.iter().enumerate().map(of_value).collect::<Vec<_>>()));
        let operator = *random.pick(&["LIKE", "NOT LIKE", "ILIKE", "NOT ILIKE"]);
        let expected = numbers(&engine, &format!("SELECT n FROM t WHERE s {operator} {}", quoted(&pattern)));
        matching += expected.len();
        let calculated = parts.join(" || ");
        let as_subqueries = parts.iter().map(|part| if part.starts_with('v') { format!("(SELECT {part} FROM p)") } else { part.clone() }).collect::<Vec<_>>().join(" || ");
        for query in [
            format!("SELECT n FROM t, p WHERE s {operator} {calculated}"),
            format!("SELECT n FROM t WHERE s {operator} {as_subqueries}"),
            format!("SELECT n FROM t WHERE EXISTS (SELECT * FROM p WHERE s {operator} {calculated})"),
            format!("SELECT n FROM t JOIN (SELECT {calculated} AS pattern FROM p) AS p ON s {operator} pattern"),
            format!("SELECT n FROM t LEFT JOIN p ON s {operator} {calculated} WHERE v0 IS NOT NULL"),
        ] {
            assert_eq!(numbers(&engine, &query), expected, "{query} with `{pattern}`, where the values are {values:?}");
        }
    }
    assert!(matching > 10_000, "only {matching} match");
}

/// Conditions between two tables, compared with DuckDB. Some of the names have wildcards in them, or are empty or null.
#[test]
fn between_tables() {
    let mut random = Random(3);
    for (rows, names) in [(50, 3), (700, 60), (3000, 40)] {
        let columns = columns(rows, 5, &mut random);
        let texts: Vec<String> = (0..names).map(|_| {
            let row = random.below(rows);
            let mut name = part(&columns[1].texts[row], &mut random);
            // Those at the end are an error in DuckDB, and one before a `%` in the query means something else.
            name.retain(|char| char != '\\');
            name.chars().take(1 + random.below(12)).collect()
        }).collect();
        let name = TestColumn { texts, ..TestColumn::new("name", Type::Text, (0..names as i64).map(|name| (name % 11 != 5).then_some(name)).collect(), true) };
        let other = [TestColumn::new("k", Type::Int32, (0..names as i64).map(Some).collect(), false), name];
        let mut conditions: Vec<String> = [
            "s LIKE '%' || name || '%'", "s ILIKE '%' || name || '%'", "s LIKE name || '%'", "s LIKE '%' || name", "s LIKE name", "s ILIKE name || '%' || name", "s LIKE '%' || k || '%'",
            "s LIKE '%' || left(name, 1) || '%' || k || '%'", "s LIKE '_' || name || '%'", "s LIKE '%' || lower(name) || '_%'", "name LIKE '%' || left(s, 2) || '%'",
        ].map(|condition| format!("{condition} ESCAPE '\\'").replace("|| left(s, 2)", "|| replace(left(s, 2), '\\', '')")).to_vec();
        conditions.extend(["contains(s, name)", "starts_with(s, name)", "ends_with(s, name || '%')", "prefix(name, left(s, 1))", "suffix(s, k || '')"].map(String::from));
        let mut queries = vec![];
        for condition in &conditions {
            queries.extend([
                format!("SELECT n, k FROM t JOIN u ON {condition}"),
                format!("SELECT n, k FROM t LEFT JOIN u ON {condition}"),
                format!("SELECT n, k FROM t LEFT JOIN u ON n % 20 = k AND {condition}"),
                format!("SELECT k, count(*) FROM u LEFT JOIN t ON {condition} AND n % 3 = 0 GROUP BY k"),
                format!("SELECT n FROM t WHERE EXISTS (SELECT * FROM u WHERE {condition})"),
                format!("SELECT n FROM t WHERE NOT EXISTS (SELECT * FROM u WHERE {condition} AND k > 1)"),
                format!("SELECT k, (SELECT count(*) FROM t WHERE {condition}) FROM u"),
                format!("SELECT n % 7, max(CASE WHEN {condition} THEN n END) FROM t JOIN u ON n % 20 = k GROUP BY 1"),
                format!("SELECT k, count(*) FROM (SELECT k, name, max(s) AS s FROM t JOIN u ON n % 20 = k GROUP BY k, name) AS x GROUP BY k, name, s HAVING NOT ({condition}) OR s IS NULL"),
            ]);
        }
        let directory = Directory::new(&format!("calculated-like-tables-{rows}"));
        let setup = create_table(&columns, &directory.0) + &create_named_table("u", &other, &directory.0);
        let mut engine = Engine::new(Options { threads: 3, ..Default::default() });
        engine.add("t", table(&columns));
        engine.add("u", table(&other));
        let expected = expected(&setup, &queries);
        for (query, expected) in queries.iter().zip(&expected) {
            check(query, engine.query(query), expected);
        }
        println!("{} rows from {} queries", expected.iter().map(Vec::len).sum::<usize>(), queries.len());
    }
}

/// Patterns with very many parts, some of which are calculated.
#[test]
fn many_parts() {
    let mut random = Random(4);
    let columns = columns(100, 0, &mut random);
    let mut engine = engine();
    engine.add("t", table(&columns));
    for count in [30, 31, 32, 33, 34, 300] {
        for part in ["(n % 10)", "left(a, 1)"] {
            let parts = |separator: &str| (0..count).map(|number| if number % 3 == 0 { part.to_string() } else { format!("'{}'", number % 10) }).collect::<Vec<_>>().join(&format!(" || '{separator}' || "));
            // The text has something in between.
            let sql = |separator: &str| format!("SELECT count(*) FILTER (WHERE ({}) || 'x' LIKE ({}) || '%'), count(*) FILTER (WHERE ({}) || 'x' LIKE ({})) FROM t WHERE left(a, 1) NOT IN ('%', '_', '\\', '', 'x')", parts("ab"), parts(separator), parts("ab"), parts(separator));
            let count = |separator: &str| rows(&engine.query(&sql(separator)).unwrap())[0].clone();
            let all = rows(&engine.query("SELECT count(*) FROM t WHERE left(a, 1) NOT IN ('%', '_', '\\', '', 'x')").unwrap())[0][0];
            assert_eq!(count("%"), [all, Some(0)]);
            assert_eq!(count("%b"), [all, Some(0)]);
            assert_eq!(count("%c"), [Some(0), Some(0)]);
        }
    }
}
