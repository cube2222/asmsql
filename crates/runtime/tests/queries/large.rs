//! Expressions that are very long or very deep, as other programs write them. None of them may end the process, whatever the stack of the thread is like. These tests run
//! on threads with 2 MB.

use crate::common::*;
use compiler::Error;
use runtime::{Engine, MemoryColumn, MemoryTable, Value};

/// A table `t` with 6,000 rows: the numbers `x`, as text in `s`, and `y`, which is null for each tenth one.
fn with_table() -> Engine {
    let mut engine = engine();
    let numbers: Vec<i32> = (0..6000).collect();
    let texts: Vec<Option<Vec<u8>>> = numbers.iter().map(|number| Some(format!("name {number}").into_bytes())).collect();
    let some: Vec<Option<i64>> = numbers.iter().map(|number| (number % 10 > 0).then_some(*number as i64)).collect();
    let table = MemoryTable::new(vec![("x".into(), MemoryColumn::int32(&numbers)), ("s".into(), MemoryColumn::text(&texts)), ("y".into(), MemoryColumn::nullable(compiler::Type::Int64, &some))]);
    engine.add("t", table);
    engine
}

/// One of these for each number, with something in between.
fn chain(count: usize, between: &str, part: impl Fn(usize) -> String) -> String {
    (0..count).map(part).collect::<Vec<_>>().join(between)
}

fn number(engine: &Engine, sql: &str) -> Result<i64, String> {
    let result = engine.query(sql).map_err(|error| error.to_string())?;
    let Some(Some(Value::Integer(number))) = result.rows.iter().next().and_then(|mut row| row.next()) else { panic!("{sql:.200} has another result") };
    Ok(number)
}

fn is_too_deep(engine: &Engine, sql: &str) -> bool {
    matches!(engine.query(sql), Err(runtime::Error::Compiler(Error::TooDeep)))
}

#[test]
fn thousands_of_conditions() {
    let engine = with_table();
    let conditions = [
        (chain(10_000, " OR ", |i| format!("x = {}", 2 * i)), "x % 2 = 0"),
        (chain(10_000, " OR ", |i| format!("(x = {})", 2 * i)), "x % 2 = 0"),
        (chain(10_000, " AND ", |i| format!("x <> {}", 2 * i)), "x % 2 = 1"),
        (chain(3000, " OR ", |i| format!("x = {} AND y = {}", 3 * i, 3 * i)), "x % 3 = 0 AND y IS NOT NULL"),
        (chain(3000, " AND ", |i| format!("(x <> {} OR y <> {})", 3 * i, 3 * i)), "x % 3 > 0 OR y IS NULL AND x < 0"),
        (format!("NOT ({})", chain(2500, " OR ", |i| format!("y = {}", 2 * i))), "y % 2 = 1 OR y >= 5000"),
        // Tests of the same text or number become a single one.
        (chain(50_000, " OR ", |i| format!("{} = x * y", 6 * i)), "x * y % 6 = 0 AND x * y < 300000"),
        (chain(50_000, " OR ", |i| format!("s = 'name {}'", 2 * i)), "x % 2 = 0"),
        (format!("{} OR x < 10 OR s = 'name 11'", chain(5000, " OR ", |i| format!("'name {}' = s", 2 * i))), "x % 2 = 0 OR x < 10 OR x = 11"),
        (chain(1500, " OR ", |i| format!("s LIKE '%e {}'", 2 * i)), "x % 2 = 0 AND x < 3000"),
        // Any of them can fail, but only for rows that the first one has decided already.
        (format!("x < 5000 OR {}", chain(1000, " OR ", |i| format!("10 // (x - {i}) = 1"))), "x < 5000 OR 10 // (x - 999) = 1"),
        // They are also in brackets, as some programs do it.
        (format!("{}x = 0{}", "(".repeat(900), chain(900, "", |i| format!(" OR x = {})", 2 * i))), "x % 2 = 0 AND x < 1800"),
    ];
    for (long, short) in &conditions {
        let expected = number(&engine, &format!("SELECT count(*) FROM t WHERE {short}")).unwrap();
        assert!(expected > 0);
        // As a filter, for each row, for each group, in a join, and from the query around it.
        for select in ["SELECT count(*) FROM t WHERE {}", "SELECT count(*) FROM (SELECT ({}) AS c FROM t) AS q WHERE c", "SELECT count(*) FILTER (WHERE {}) FROM t"] {
            assert_eq!(number(&engine, &select.replace("{}", long)), Ok(expected), "{select} with {long:.100}");
        }
    }
    for (long, short) in &conditions[..3] {
        let expected = number(&engine, &format!("SELECT count(*) FROM t WHERE {short}")).unwrap();
        for select in ["SELECT count(*) FROM (SELECT x FROM t GROUP BY x HAVING {}) AS q", "SELECT count(*) FROM (SELECT x FROM t QUALIFY {} AND row_number() OVER (ORDER BY x) > 0) AS q", "SELECT count(*) FROM t JOIN (SELECT x AS z FROM t) AS u ON x = z AND ({})"] {
            assert_eq!(number(&engine, &select.replace("{}", long)), Ok(expected), "{select} with {long:.100}");
        }
    }
}

/// The names of columns are what somebody has written, whatever becomes of it.
#[test]
fn names_of_long_conditions() {
    let engine = with_table();
    for condition in [chain(7, " OR ", |i| format!("x = {i}")), chain(6, " AND ", |i| format!("x <> {i}")), "x = 1 OR x = 2 AND x = 3 OR (x = 4 OR x = 5) OR x = 6 AND NOT x = 7".into()] {
        assert_eq!(engine.query(&format!("SELECT {condition} FROM t LIMIT 1")).unwrap().names, [condition]);
    }
}

#[test]
fn deep_expressions() {
    let engine = with_table();
    let nested = |count: usize, start: &str, inner: &str| format!("{}{inner}{}", start.repeat(count), ")".repeat(count));
    // Each of them has a result for 5 rows, and for this many parts.
    let shapes: [(&str, &dyn Fn(usize) -> String, &dyn Fn(i64) -> i64); 8] = [
        ("a sum", &|count| chain(count, " + ", |_| "x".into()), &|count| 10 * count),
        ("a sum of products", &|count| chain(count, " + ", |i| format!("x * {i}")), &|count| 10 * count * (count - 1) / 2),
        ("text", &|count| format!("length({})", chain(count, " || ", |i| if i % 2 == 0 { "s".into() } else { format!("'{i}'") })), &|count| 5 * (6 * ((count + 1) / 2) + (0..count).filter(|i| i % 2 == 1).map(|i| i.to_string().len() as i64).sum::<i64>())),
        ("brackets", &|count| nested(count, "(", "x"), &|_| 10),
        ("signs", &|count| nested(count, "-(", "x"), &|count| if count % 2 == 0 { 10 } else { -10 }),
        ("functions", &|count| nested(count, "abs(", "x"), &|_| 10),
        ("NOT", &|count| format!("CASE WHEN {} THEN 1 ELSE 0 END", nested(count, "NOT (", "x < 2")), &|count| if count % 2 == 0 { 2 } else { 3 }),
        ("casts", &|count| format!("x{}", "::BIGINT::INTEGER".repeat(count / 2)), &|_| 10),
    ];
    for (name, shape, expected) in shapes {
        let query = |count: usize| format!("SELECT sum({}) FROM t WHERE x < 5", shape(count));
        assert_eq!(number(&engine, &query(900)), Ok(expected(900)), "{name}");
        let too_many = if name == "brackets" { 3100 } else { 1100 };
        for count in [too_many, 10_000, 100_000] {
            assert!(is_too_deep(&engine, &query(count)), "{count} levels of {name}");
        }
    }
    // Some are several levels of an expression each, and next to each other in SQL.
    for (sql, expected) in [
        (format!("SELECT CASE {} END FROM t WHERE x = 7", chain(1000, " ", |i| format!("WHEN x = {i} THEN {}", 2 * i))), 14),
        (format!("SELECT CAST(greatest({}) AS BIGINT) FROM t WHERE x = 7", chain(500, ", ", |i| format!("x + {i}"))), 506),
        (format!("WITH a0 AS (SELECT x FROM t WHERE x = 7), {} SELECT x FROM a900", chain(900, ", ", |i| format!("a{} AS (SELECT x + 1 AS x FROM a{i})", i + 1))), 907),
        (format!("SELECT CAST(sum(x) AS BIGINT) FROM ({}) AS u", chain(5000, " UNION ALL ", |i| format!("SELECT {i} AS x"))), 12_497_500),
        ((0..100).fold("SELECT x FROM t WHERE x = 7".into(), |inner, i| format!("SELECT x + 1 AS x FROM ({inner}) AS q WHERE x <> {i} + 200")), 107),
    ] {
        assert_eq!(number(&engine, &sql), Ok(expected), "{sql:.200}");
    }
    assert!(is_too_deep(&engine, &(0..400).fold("SELECT x FROM t".into(), |inner, _| format!("SELECT x FROM ({inner}) AS q"))));
}

/// The arguments of `coalesce` are within each other. Nothing may take memory for the square of how many there are, which would be more than 10 GB here.
#[test]
fn many_arguments() {
    let engine = with_table();
    let query = |count: usize, argument: &dyn Fn(usize) -> String| format!("SELECT CAST(sum(length(CAST(coalesce({}) AS VARCHAR))) AS BIGINT) FROM t WHERE x < 5", chain(count, ", ", argument));
    assert_eq!(number(&engine, &query(4000, &|_| "y".into())), Ok(4));
    assert_eq!(number(&engine, &query(300, &|i| format!("nullif(x, {i})"))), Ok(5));
    assert_eq!(number(&engine, &query(300, &|i| format!("nullif(10 // (x - {}), -3)", i + 5))), Ok(11));
    let error = number(&engine, &query(4000, &|i| format!("nullif(y, {i})"))).unwrap_err();
    assert_eq!(error, "not supported: so many columns, conditions or calculations at once. The code for them would get too large");
    // Each of these texts can fail, so it repeats all conditions around it, and those have other texts in them.
    assert_eq!(number(&engine, &query(5, &|i| format!("nullif('a' || (x * {i}), 'a0')"))), Ok(8));
    assert!(matches!(engine.query(&query(100, &|i| format!("nullif('a' || (x * {i}), 'a0')"))), Err(runtime::Error::Compiler(Error::TooLarge))));
}

/// Each name from `WITH` uses the one before it several times. If anything goes through all ways to get to the first one, that never ends.
#[test]
fn names_that_use_others_several_times() {
    const LEVELS: usize = 40;
    let engine = with_table();
    // They all return the rows that they get.
    let steps = [
        "SELECT p.k, q.v FROM {} p JOIN {} q ON p.k = q.k",
        "SELECT p.k, q.v FROM {} p LEFT JOIN {} q ON p.k = q.k AND q.v >= 0",
        "SELECT coalesce(p.k, q.k) AS k, p.v FROM {} p FULL JOIN {} q ON p.k = q.k",
        "SELECT p.k, q.v FROM {} p JOIN (SELECT k, max(v) AS v FROM {} GROUP BY k) q ON p.k = q.k",
        "SELECT p.k, p.v FROM {} p JOIN (SELECT k, row_number() OVER (ORDER BY k) AS number FROM {}) q ON p.k = q.k WHERE number > 0",
        "SELECT p.k, l.v FROM {} p, LATERAL (SELECT max(q.v) AS v FROM {} q WHERE q.k = p.k) l",
        "SELECT k, max(v) AS v FROM (SELECT * FROM {} UNION ALL SELECT * FROM {}) GROUP BY k",
        "SELECT * FROM (SELECT * FROM {} WHERE k < 50 UNION ALL SELECT * FROM {} WHERE k >= 50)",
        "SELECT * FROM {} INTERSECT SELECT * FROM {}",
        "SELECT k, v + (SELECT min(k) FROM {}) AS v FROM {}",
        "SELECT k, (SELECT max(q.v) FROM {} q WHERE q.k = p.k) AS v FROM {} p",
        "SELECT * FROM {} p WHERE EXISTS (SELECT 1 FROM {} q WHERE q.k = p.k AND q.v = p.v)",
        "SELECT * FROM {} WHERE k IN (SELECT k FROM {} WHERE v >= 0)",
        "SELECT * FROM {} WHERE k NOT IN (SELECT k + 1000 FROM {})",
        "SELECT p.k, p.v FROM {} p LEFT JOIN {} q ON p.k = q.k AND EXISTS (SELECT 1 FROM {} r WHERE r.k = p.k AND r.v = q.v)",
        "WITH own AS (SELECT * FROM {}) SELECT a.k, b.v FROM own a JOIN own b ON a.k = b.k",
        "WITH RECURSIVE own AS (SELECT * FROM {} UNION SELECT own.k, other.v FROM own JOIN {} other ON own.k = other.k) SELECT * FROM own",
    ];
    let names = |step: &str| chain(LEVELS, "", |level| format!(", t{} AS ({})", level + 1, step.replace("{}", &format!("t{level}"))));
    for step in steps {
        let sql = format!("WITH t0 AS (SELECT x AS k, x % 7 AS v FROM t WHERE x < 100){} SELECT count(*) * 1000 + sum(v) FROM t{LEVELS}", names(step));
        assert_eq!(number(&engine, &sql), Ok(100_295), "{step}");
    }
    // The same within a recursion, where the first one has the rows of the last round.
    for step in [steps[0], "SELECT p.k, coalesce(p.v, q.v) AS v FROM {} p JOIN {} q ON p.k = q.k"] {
        // No column can fail, so that all of them are looked at.
        let round = format!("WITH t0 AS (SELECT r.k, t.x AS v FROM r JOIN t ON t.x = r.v + 1 WHERE r.v < 3){} SELECT k, v FROM t{LEVELS}", names(step));
        assert_eq!(number(&engine, &format!("WITH RECURSIVE r(k, v) AS (SELECT x, 0 FROM t WHERE x < 100 UNION ALL ({round})) SELECT count(*) * 1000 + sum(v) FROM r")), Ok(400_600), "{step}");
    }
    // Nothing can run here, whichever way leads to the recursion.
    let endless = format!("WITH RECURSIVE t0 AS (SELECT 1 AS k, 1 AS v UNION ALL SELECT k, v FROM t0){} SELECT count(*) FROM t{LEVELS}", names(steps[0]));
    assert!(matches!(engine.query(&endless), Err(runtime::Error::Compiler(Error::Endless))));
}

/// A mistake at the end of a long statement, when the parser has all of it already.
#[test]
fn long_statements_with_mistakes() {
    let engine = with_table();
    for between in [" OR ", " + ", " || "] {
        let long = chain(100_000, between, |i| i.to_string());
        for end in [format!("{between})"), " FROM".into(), " FROM t WHERE".into()] {
            assert!(matches!(engine.query(&format!("SELECT {long}{end}")), Err(runtime::Error::Compiler(Error::Syntax(_)))), "{between} and {end}");
        }
    }
    assert!(matches!(engine.query(&format!("SELECT count(*) FROM t WHERE {} OR z = 1", chain(10_000, " OR ", |i| format!("x = {i}")))), Err(runtime::Error::Compiler(Error::UnknownColumn(_)))));
}

/// Only while generating the code, it turns out how much it is.
#[test]
fn too_much_code() {
    let engine = with_table();
    let columns = |count: usize| format!("SELECT count(*) FROM (SELECT * FROM t WHERE {}) AS q", chain(count, " OR ", |i| format!("s LIKE '{i}%'")));
    for sql in [
        format!("SELECT count(*) FROM t WHERE {}", chain(30_000, " OR ", |i| format!("x * {i} = y"))),
        format!("SELECT count(*) FROM t WHERE {}", chain(20_000, " AND ", |i| format!("x * y <> {i}"))),
        format!("SELECT {} FROM t", chain(30_000, " OR ", |i| format!("x * {i} = y"))),
        columns(2500),
        columns(5000),
    ] {
        let error = engine.query(&sql).err().map(|error| error.to_string());
        assert_eq!(error.as_deref(), Some("not supported: so many columns, conditions or calculations at once. The code for them would get too large"), "{sql:.200}");
        // The engine still works.
        assert_eq!(number(&engine, "SELECT count(*) FROM t WHERE x > 5000"), Ok(999));
    }
}
