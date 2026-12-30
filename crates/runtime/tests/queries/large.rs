//! Expressions that are very long or very deep, as other programs write them. None of them may end the process, whatever the stack of the thread is like. These tests run
//! on threads with 2 MB.

use crate::common::*;
use compiler::Error;
use runtime::{Cancel, Engine, MemoryColumn, MemoryTable, QueryResult, Value};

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
    engine.query(sql).map(|result| number_of(&result)).map_err(|error| error.to_string())
}

fn number_of(result: &QueryResult) -> i64 {
    let Some(Some(Value::Integer(number))) = result.rows.iter().next().and_then(|mut row| row.next()) else { panic!("the result isn't a single number") };
    number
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

/// The same in views, and in statements about others.
#[test]
fn deep_expressions_in_scripts() {
    let engine = with_table();
    let sum = |count: usize| chain(count, " + ", |_| "x".into());
    let scripts: [(&str, &dyn Fn(usize) -> String); 6] = [
        ("a view", &|count| format!("CREATE VIEW v AS SELECT {} AS s FROM t WHERE x < 5; SELECT sum(s) FROM v", sum(count))),
        ("views of others", &|count| format!("CREATE VIEW v AS SELECT x, {} AS s FROM t; CREATE VIEW w AS SELECT s + {} - s AS s FROM v WHERE x < 5; SELECT sum(s) FROM w", sum(count), sum(count - 2))),
        ("an unused view", &|count| format!("CREATE VIEW v AS SELECT {} AS s FROM t; SELECT 5", sum(count))),
        ("EXPLAIN", &|count| format!("EXPLAIN SELECT {} FROM t WHERE {} < 5", sum(count), sum(count))),
        ("EXPLAIN ANALYZE", &|count| format!("EXPLAIN ANALYZE SELECT {} FROM t WHERE {} < 5", sum(count), sum(count))),
        ("DESCRIBE", &|count| format!("DESCRIBE SELECT {} AS s FROM t", sum(count))),
    ];
    for (name, script) in scripts {
        let result = engine.query(&script(900)).unwrap_or_else(|error| panic!("{name}: {error}"));
        assert!(!result.rows.is_empty(), "{name}");
        for count in [1100, 10_000, 100_000] {
            assert!(is_too_deep(&engine, &script(count)), "{count} levels in {name}");
        }
    }
    assert_eq!(number(&engine, &scripts[0].1(900)), Ok(9000));
    assert_eq!(number(&engine, &scripts[1].1(900)), Ok(8980));
    let long = chain(10_000, " OR ", |i| format!("x = {}", 2 * i));
    assert_eq!(number(&engine, &format!("CREATE VIEW v AS SELECT * FROM t WHERE {long}; CREATE VIEW w AS SELECT * FROM v WHERE {long}; SELECT count(*) FROM w WHERE {long}")), Ok(3000));
    // With `filename`, a part of the statement is planned with a single file before the others are opened.
    let directory = Directory::new("deep-file-names");
    for i in 0..3 {
        std::fs::write(directory.0.join(format!("part_{i}.csv")), format!("x\n{i}\n")).unwrap();
    }
    let files = format!("'{}/part_*.csv'", directory.0.display());
    let filters: [(&str, &dyn Fn(usize) -> String); 3] = [
        ("text", &|count| format!("length(filename || {}) > 0 AND filename LIKE '%_1.csv'", chain(count, " || ", |i| format!("'{i}'")))),
        ("functions", &|count| format!("{}filename{} LIKE '%_1.csv'", "lower(".repeat(count), ")".repeat(count))),
        ("NOT", &|count| format!("{}filename LIKE '%_1.csv'{}", "NOT (".repeat(count), ")".repeat(count))),
    ];
    for (name, filter) in filters {
        let query = |count: usize| format!("SELECT sum(x) FROM {files} WHERE {}", filter(count));
        assert_eq!(number(&engine, &query(900)), Ok(1), "{name}");
        assert!([1100, 10_000, 100_000].into_iter().all(|count| is_too_deep(&engine, &query(count))), "{name}");
    }
    assert_eq!(number(&engine, &format!("SELECT sum(x) FROM {files} WHERE {} OR filename LIKE '%_2.csv'", chain(300, " OR ", |i| format!("filename LIKE '%x{i}'")))), Ok(2));
}

/// Many statements at once, and views that use each other.
#[test]
fn long_scripts() {
    let engine = with_table();
    let mut results = vec![];
    engine.run_all(&chain(1000, "; ", |i| format!("SELECT {i} AS a")), &Cancel::new(), |result| results.push(number_of(&result))).unwrap();
    assert_eq!(results, (0..1000).collect::<Vec<i64>>());
    // Each one uses the one before, or all of them the same one.
    let chained = |count: usize| format!("CREATE VIEW v0 AS SELECT x FROM t WHERE x = 7; {}", chain(count, "", |i| format!("CREATE VIEW v{} AS SELECT x + 1 AS x FROM v{i}; ", i + 1)));
    assert_eq!(number(&engine, &format!("{} SELECT x FROM v500", chained(500))), Ok(507));
    assert_eq!(number(&engine, &format!("CREATE VIEW v AS SELECT x FROM t WHERE x = 7; {} SELECT x FROM v499", chain(500, "", |i| format!("CREATE VIEW v{i} AS SELECT x + {i} AS x FROM v; ")))), Ok(506));
    // Nothing goes through a chain with functions that call themselves before the number of levels is known.
    assert_eq!(number(&engine, &format!("{} SELECT 5", chained(1000))), Ok(5));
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
        columns(5000),
        columns(7500),
    ] {
        let error = engine.query(&sql).err().map(|error| error.to_string());
        assert_eq!(error.as_deref(), Some("not supported: so many columns, conditions or calculations at once. The code for them would get too large"), "{sql:.200}");
        // The engine still works.
        assert_eq!(number(&engine, "SELECT count(*) FROM t WHERE x > 5000"), Ok(999));
    }
}

/// Every 31 of them need another word for that in a group.
#[test]
fn many_keys_that_can_be_null() {
    let directory = Directory::new("many-keys");
    let file = directory.0.join("t.parquet");
    let column = |number: usize| {
        let value = if number % 5 == 3 { format!("'text ' || (i + {number}) % 3") } else { format!("(i + {number}) % 3") };
        format!("CASE WHEN (i + {number}) % {} > 0 THEN {value} END AS c{number}", 2 + number % 4)
    };
    let columns: Vec<String> = (0..130).map(column).collect();
    duckdb(&format!("COPY (SELECT i AS id, CASE WHEN i % 7 > 0 THEN i // 3 END AS n, {} FROM range(5000) r(i)) TO '{}' (FORMAT parquet, ROW_GROUP_SIZE 1000);\n", columns.join(", "), file.display()));
    let mut queries = vec!["SELECT DISTINCT * FROM t".to_string(), "SELECT DISTINCT * EXCLUDE (id, n) FROM t".into()];
    for count in [30, 31, 32, 61, 62, 63, 130] {
        let keys = (0..count).map(|number| format!("c{number}")).collect::<Vec<_>>().join(", ");
        queries.push(format!("SELECT {keys}, count(*), min(id) FROM t GROUP BY {keys}"));
        queries.push(format!("SELECT c{}, count(*), max(n) FROM (SELECT DISTINCT n, {keys} FROM t) AS q GROUP BY ALL", count - 1));
        queries.push(format!("SELECT count(*), sum(n) FROM (SELECT n, {keys} FROM t INTERSECT SELECT n, {keys} FROM t WHERE id % 2 = 0) AS q"));
    }
    let mut engine = engine();
    engine.add("t", engine.open(&[&file]).unwrap());
    let setup = format!("CREATE VIEW t AS SELECT * FROM '{}';\n", file.display());
    for (query, expected) in queries.iter().zip(expected(&setup, &queries)) {
        check(query, engine.query(query), &expected);
    }
}

/// A cell of a table with very many columns, and what its column is about.
fn cell(is_mixed: bool, column: usize, row: usize) -> String {
    let number = row * (column + 3) % 97;
    match if is_mixed { column % 7 } else { 0 } {
        // Every tenth one is missing.
        _ if (row + column) % 10 == 9 => String::new(),
        0 => format!("text {number} of {column}"),
        1 => number.to_string(),
        2 => format!("{number}.{:02}", number % 100),
        3 => format!("2024-{:02}-{:02}", 1 + number % 12, 1 + number % 28),
        4 => format!("2024-01-{:02} {:02}:10:00", 1 + number % 28, number % 24),
        5 => (number % 2 == 0).to_string(),
        _ => format!("{number}5000000000.5"),
    }
}

/// Whether two cells are the same, apart from the last digits of floats.
fn is_nearly(a: &str, b: &str) -> bool {
    a == b || matches!([a, b].map(str::parse::<f64>), [Ok(a), Ok(b)] if (a - b).abs() <= 1e-9 * a.abs())
}

/// Files with very many columns are common. Every step has to work for them, and not only reading them.
#[test]
fn thousands_of_columns() {
    let directory = Directory::new("many-columns");
    let engine = engine();
    for (columns, is_mixed, rows) in [(33, false, 300), (200, true, 100), (150, false, 5000), (300, true, 100), (2000, false, 40), (2000, true, 40)] {
        let file = directory.0.join(format!("{columns}-{is_mixed}.csv"));
        let line = |cells: &dyn Fn(usize) -> String| (0..columns).map(cells).collect::<Vec<_>>().join(",") + "\n";
        std::fs::write(&file, (0..rows).fold(line(&|column| format!("c{column}")), |all, row| all + &line(&|column| cell(is_mixed, column, row)))).unwrap();
        let table = format!("'{}'", file.display());
        let query = |sql: &str| {
            let result = engine.query(sql).unwrap_or_else(|error| panic!("{error}: {columns} columns, mixed: {is_mixed}, {sql:.200}"));
            result.rows.iter().map(|row| row.map(|value| value.map_or("NULL".into(), |value| value.to_string())).collect()).collect::<Vec<Vec<String>>>()
        };
        // A row for each column.
        let summary = query(&format!("SUMMARIZE {table}"));
        assert_eq!(summary.len(), columns);
        for column in [0, 1, 6, columns / 2, columns - 1] {
            // The last digits of averages can be others.
            let alone = query(&format!("SUMMARIZE SELECT c{column} FROM {table}")).swap_remove(0);
            assert!(summary[column].iter().zip(&alone).all(|(a, b)| is_nearly(a, b)), "column {column} of {columns}: {:?} and {alone:?}", summary[column]);
        }
        // A row for each value.
        let cells: Vec<(usize, usize, String)> = (0..rows).flat_map(|row| (0..columns).map(move |column| (row, column, cell(is_mixed, column, row)))).collect();
        let there: Vec<&(usize, usize, String)> = cells.iter().filter(|(_, _, value)| !value.is_empty()).collect();
        let as_texts = |suffix: &str| (0..columns).map(|column| format!("c{column}::VARCHAR{suffix}")).collect::<Vec<_>>().join(", ");
        let values = as_texts("");
        let of_columns = format!("(SELECT {} FROM read_csv({table}, all_varchar = true))", (0..columns).map(|column| format!("c{column}")).collect::<Vec<_>>().join(", "));
        let unpivoted = query(&format!("SELECT count(*), sum(length(value)), count(DISTINCT name) FROM (UNPIVOT {of_columns} ON COLUMNS(*) INTO NAME name VALUE value)"));
        let expected = [there.len(), there.iter().map(|(_, _, value)| value.len()).sum(), there.iter().map(|(_, column, _)| column).collect::<std::collections::BTreeSet<_>>().len()];
        assert_eq!(unpivoted, [expected.map(|number| number.to_string())]);
        let last = query(&format!("SELECT name, value FROM (UNPIVOT {of_columns} ON COLUMNS(*) INTO NAME name VALUE value) WHERE value = '{}'", there.last().unwrap().2));
        assert!(last.contains(&vec![format!("c{}", there.last().unwrap().1), there.last().unwrap().2.clone()]), "{last:?}");
        let listed = query(&format!("SELECT count(*), count(value), sum(length(value)) FROM (SELECT unnest([{values}]) AS value FROM {of_columns})"));
        assert_eq!(listed, [[cells.len(), there.len(), expected[1]].map(|number| number.to_string())]);
        let calculated = query(&format!("SELECT count(value), sum(length(value)) FROM (SELECT unnest([{}]) AS value FROM {of_columns})", as_texts(" || '100'")));
        assert_eq!(calculated, [[there.len(), expected[1] + 3 * there.len()].map(|number| number.to_string())]);
        if columns != 200 {
            continue;
        }
        // All rows are different, and each of these needs every column.
        let out = |ending: &str| directory.0.join(format!("out.{ending}")).display().to_string();
        for sql in [
            format!("SELECT count(*) FROM (SELECT DISTINCT * FROM {table})"),
            format!("SELECT sum(n) FROM (SELECT *, count(*) AS n FROM {table} GROUP BY ALL)"),
            format!("SELECT count(*) FROM (SELECT * FROM {table} UNION SELECT * FROM {table})"),
            format!("SELECT count(*) FROM (SELECT * FROM {table} EXCEPT SELECT * FROM {table} WHERE false)"),
            format!("SELECT count(*) FROM {table} a JOIN {table} b USING (c0, c1, c2) WHERE a.c199 IS NOT DISTINCT FROM b.c199"),
            format!("SELECT count(DISTINCT to_json(t)) FROM {table} t"),
            format!("SELECT count(*) FROM (SELECT *, row_number() OVER (PARTITION BY c0 ORDER BY c1, c2) FROM {table} ORDER BY ALL)"),
            format!("COPY {table} TO '{0}'; SELECT count(*) FROM (SELECT DISTINCT * FROM '{0}')", out("parquet")),
            format!("COPY (SELECT * FROM {table} ORDER BY c0) TO '{0}'; SELECT count(*) FROM (SELECT * FROM '{0}' UNION SELECT * FROM {table})", out("csv")),
            format!("COPY {table} TO '{0}'; SELECT count(c0) FROM (SELECT DISTINCT * FROM '{0}')", out("json")),
        ] {
            let without_nulls = |columns: usize| (0..rows).filter(|row| (0..columns).all(|column| !cell(is_mixed, column, *row).is_empty())).count();
            let expected = if sql.contains("count(c0)") { without_nulls(1) } else if sql.contains("USING") { without_nulls(3) } else { rows };
            // `COPY` returns how many rows it wrote.
            let results: Vec<_> = sql.split("; ").map(query).collect();
            assert_eq!(results.last().unwrap(), &[[expected.to_string()]], "{sql:.200}");
            assert!(results.len() == 1 || results[0] == [[rows.to_string()]], "{sql:.200}");
        }
    }
}
