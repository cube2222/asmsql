//! Regular expressions that are calculated, compared with DuckDB and with the same pattern as a constant.

use crate::{common::*, memory::table};
use runtime::{Engine, Options, Type};

/// All of them are valid, and mean the same in DuckDB as long as there's only ASCII.
const PATTERNS: [&str; 26] = [
    "a", "", "kiosk", "^a", "b$", "[a-c]+", "(a|b)+c", "\\w+,\\d+", "\\d{2}", "a.*b", "a.*?b", "([a-z]+) ([a-z]+)", "(x)?y", "(?i)KIOSK", "[^a-z]", "\\bend\\b", "\\s", "^$", "a|b|c", "(a)(b)?", "x*", "k.{2,4}k", "(\\w)\\w*$",
    "longer than twelve", "\\.", "\\\\",
];
const WORDS: [&str; 16] = ["a", "b", "c", "ab", "abc", "kiosk", "Kiosk", "12", "7", ",", " ", " end ", "x", "y", ".", "longer than twelve bytes"];
const REPLACEMENTS: [&str; 6] = ["", "x", "<\\0>", "\\0\\0", "a longer replacement", "\\\\"];

fn columns(rows: usize, nulls: usize, random: &mut Random) -> Vec<TestColumn> {
    let texts = |random: &mut Random| (0..rows.max(1)).map(|_| (0..random.below(9)).map(|_| *random.pick(&WORDS)).collect::<String>()).collect::<Vec<_>>();
    let all = [("s", texts(random)), ("p", PATTERNS.map(String::from).to_vec()), ("w", REPLACEMENTS.map(String::from).to_vec())];
    let mut columns = vec![TestColumn::new("n", Type::Int32, (0..rows as i64).map(Some).collect(), false)];
    columns.extend(all.map(|(name, texts)| {
        let values = (0..rows).map(|_| (random.below(100) >= nulls).then(|| random.below(texts.len()) as i64)).collect();
        TestColumn { texts, ..TestColumn::new(name, Type::Text, values, nulls > 0) }
    }));
    columns
}

/// Everything that takes a pattern, wherever an expression can be. With many rows, most patterns come often enough for a kernel.
#[test]
fn a_pattern_for_each_row() {
    let functions = [
        "regexp_matches(s, p)", "s ~ p", "s ~* p", "s !~ p", "s !~* p", "regexp_matches(s, p, 'i')", "regexp_matches(s, '^' || p)", "s ~ (left(s, 1) || '.')", "regexp_extract(s, p)", "regexp_extract(s, '(' || p || ')', 1)", "regexp_extract(s, p, 0, 'i')",
        "regexp_replace(s, p, '#')", "regexp_replace(s, p, w)", "regexp_replace(s, p, w, 'g')", "regexp_replace(s, 'a', w)", "regexp_replace(upper(s), p, '-', 'gi')", "regexp_matches(s, p, 'l')", "length(regexp_replace(s, p, '', 'g'))",
    ];
    let mut random = Random(1);
    for (rows, nulls) in [(0, 0), (1, 0), (300, 20), (30_000, 3)] {
        let columns = columns(rows, nulls, &mut random);
        let mut queries = vec![];
        for function in functions {
            let is_condition = function.contains('~') || function.contains("matches");
            queries.push(format!("SELECT n, {function} FROM t"));
            queries.push(format!("SELECT {function} AS x, count(*), min(n) FROM t WHERE n % 3 > 0 GROUP BY x"));
            queries.push(format!("SELECT n % 5, max(CASE WHEN n % 2 = 0 THEN {function} END) FROM t GROUP BY 1").replace("max(CASE", if is_condition { "count(CASE" } else { "max(CASE" }));
            queries.push(if is_condition { format!("SELECT n, s FROM t WHERE {function} AND n % 7 < 5") } else { format!("SELECT n FROM t WHERE length({function} || '') > 5 ORDER BY {function}, n LIMIT 20").replace("ORDER BY", "ORDER BY length(s),") });
        }
        let directory = Directory::new(&format!("calculated-regex-{rows}"));
        let expected = expected(&create_table(&columns, &directory.0), &queries);
        let mut engines = filtering_engines();
        engines.iter_mut().for_each(|engine| engine.add("t", table(&columns)));
        for ((query, expected), engine) in queries.iter().zip(&expected).zip(engines.iter().cycle()) {
            check(query, engine.query(query), expected);
        }
    }
}

/// Patterns of another table, for each of which the constant has to return the same.
#[test]
fn patterns_of_another_table() {
    let mut random = Random(2);
    let mut engine = Engine::new(Options { threads: 3, ..Default::default() });
    let of_texts = columns(3000, 5, &mut random);
    let patterns = TestColumn { texts: PATTERNS.map(String::from).to_vec(), ..TestColumn::new("p", Type::Text, (0..PATTERNS.len() as i64).map(Some).collect(), false) };
    let of_patterns = [TestColumn::new("k", Type::Int32, (0..PATTERNS.len() as i64).map(Some).collect(), false), patterns];
    engine.add("t", table(&of_texts));
    engine.add("u", table(&of_patterns));
    let run = |sql: &str| cells(&engine.query(sql).unwrap_or_else(|error| panic!("{sql}: {error}")));
    let sorted = |sql: &str| { let mut rows = run(sql); rows.sort(); rows };
    for operator in ["~", "!~*"] {
        let mut by_constant = vec![];
        for (k, pattern) in PATTERNS.iter().enumerate() {
            by_constant.extend(sorted(&format!("SELECT {k}, n FROM t WHERE s {operator} '{pattern}'")));
        }
        by_constant.sort();
        assert_eq!(sorted(&format!("SELECT k, n FROM t JOIN u ON s {operator} u.p")), by_constant, "{operator}");
        assert_eq!(sorted(&format!("SELECT k, n FROM u LEFT JOIN t ON s {operator} u.p WHERE n IS NOT NULL")), by_constant, "{operator}");
        let some = sorted(&format!("SELECT DISTINCT n FROM t JOIN u ON s {operator} u.p AND k % 5 = 3"));
        assert_eq!(sorted(&format!("SELECT n FROM t WHERE EXISTS (SELECT * FROM u WHERE s {operator} u.p AND k % 5 = 3)")), some, "{operator}");
    }
    for (k, pattern) in PATTERNS.iter().enumerate() {
        for function in ["regexp_extract(s, {})", "regexp_replace(s, {}, '<\\0>', 'g')", "regexp_matches(s, {})"] {
            let [constant, value, joined] = [format!("'{pattern}'"), format!("(SELECT p FROM u WHERE k = {k})"), "u.p".into()].map(|pattern| function.replace("{}", &pattern));
            let expected = sorted(&format!("SELECT n, {constant} FROM t"));
            assert_eq!(sorted(&format!("SELECT n, {value} FROM t")), expected, "{value}");
            assert_eq!(sorted(&format!("SELECT n, {joined} FROM t, u WHERE k = {k}")), expected, "{joined}");
        }
    }
}

/// A broken pattern is an error, but only for rows that the query gets to.
#[test]
fn broken_patterns() {
    let mut engine = Engine::new(Options { threads: 2, ..Default::default() });
    let text = |name: &str, texts: &[Option<&str>]| {
        let values = texts.iter().enumerate().map(|(number, text)| text.map(|_| number as i64)).collect();
        TestColumn { texts: texts.iter().map(|text| text.unwrap_or("").to_string()).collect(), ..TestColumn::new(name, Type::Text, values, true) }
    };
    // The third row has no text, and the last one is broken.
    let columns = [TestColumn::new("n", Type::Int32, (0..5).map(Some).collect(), false), text("s", &[Some("abc"), Some("b"), None, Some("c"), Some("d")]), text("p", &[Some("b"), Some("^b$"), Some("("), None, Some("[a")])];
    engine.add("t", table(&columns));
    engine.add("empty", table(&[TestColumn { texts: vec![], ..TestColumn::new("s", Type::Text, vec![], false) }]));
    let run = |sql: &str| engine.query(sql).map(|result| cells(&result).iter().map(|row| row.iter().map(|cell| cell.as_ref().map_or("NULL".into(), |cell| match cell { Cell::Number(number) => number.to_string(), Cell::Text(text) => text.clone() })).collect::<Vec<_>>().join(",")).collect::<Vec<_>>().join(";"));
    for (sql, expected) in [
        ("SELECT n, s ~ p FROM t WHERE n < 4 ORDER BY n", "0,true;1,true;2,NULL;3,NULL"),
        ("SELECT count(*) FROM t WHERE s ~ p AND n < 4", "2"),
        ("SELECT n, CASE WHEN n < 4 THEN regexp_extract(s, p) ELSE 'none' END FROM t ORDER BY n", "0,b;1,b;2,NULL;3,NULL;4,none"),
        ("SELECT s ~ p FROM t LIMIT 3", "true;true;NULL"),
        ("SELECT n, regexp_replace(s, p, 'x') FROM t ORDER BY n LIMIT 2", "0,axc;1,x"),
        ("SELECT count(*) FROM t AS a JOIN t AS b ON a.n = b.n AND a.s ~ b.p JOIN (VALUES (0), (3)) AS v(k) ON v.k = a.n", "1"),
        ("SELECT count(*) FROM empty WHERE s ~ (SELECT '(' FROM t WHERE n = 0)", "0"),
        ("SELECT coalesce(s ~ NULL, true), regexp_extract(NULL, p) FROM t WHERE n = 4", "true,NULL"),
    ] {
        assert_eq!(run(sql).unwrap_or_else(|error| panic!("{sql}: {error}")), expected, "{sql}");
    }
    for (sql, reason) in [
        ("SELECT s ~ p FROM t", "`[a`"), ("SELECT count(*) FROM t WHERE regexp_extract(s, p) = ''", "`[a`"), ("SELECT max(regexp_replace(s, 'd', '\\' || n)) FROM t", "needs"),
        ("SELECT s ~ (SELECT '(' FROM t WHERE n = 0) FROM t", "`(`"), ("SELECT 'a' ~ (SELECT '(' FROM t WHERE n = 0)", "`(`"), ("SELECT count(*) FROM t WHERE s ~ lower('(')", "`(`"), ("SELECT s ~ '(' FROM empty", "`(`"), ("SELECT regexp_extract(s, p, 1) FROM t WHERE n = 0", "`b`"),
        ("SELECT count(*) FROM t AS a JOIN t AS b ON a.s ~ b.p", "`"), ("SELECT regexp_matches(s, p, 'q') FROM t", "options"),
    ] {
        let result = run(sql);
        assert!(result.as_ref().is_err_and(|error| error.to_string().contains(reason)), "{sql}: {result:?}");
    }
}
