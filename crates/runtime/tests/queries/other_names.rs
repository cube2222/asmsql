//! Functions as they're called in other databases, such as `nvl` and `dateadd`. Each result is what these databases say in their documentation.

use crate::{common::*, conveniences::{check_errors_of, rows}};
use runtime::{Engine, MemoryColumn, MemoryTable, Options, Type, Zone};

fn tables() -> Engine {
    let mut engine = make_engine(Options { time_zone: Zone::utc(), ..options() });
    engine.add("t", MemoryTable::new(vec![
        ("n".into(), MemoryColumn::nullable(Type::Int32, &[Some(1), None, Some(0), Some(3)])),
        ("s".into(), MemoryColumn::text(&[Some("a,b"), Some(""), None, Some("banana")])),
        ("d".into(), MemoryColumn::nullable(Type::Date, &[Some(19_753), Some(19_782), None, Some(19_737)])),
        ("month".into(), MemoryColumn::int64(&[1, 2, 3, 4])),
    ]));
    engine
}

/// Each of these is about a column, and has its four values.
#[test]
fn of_columns() {
    let engine = tables();
    for (expr, expected) in [
        ("d", "2024-01-31|2024-02-29|NULL|2024-01-15"),
        ("nvl(n, -1)", "1|-1|0|3"), ("isnull(n, -1)", "1|-1|0|3"), ("isnull(n)", "false|true|false|false"), ("isnotnull(n)", "true|false|true|true"), ("NVL2(n, 'x', 'y')", "x|y|x|x"),
        ("zeroifnull(n)", "1|0|0|3"), ("nullifzero(n)", "1|NULL|NULL|3"), ("iif(n > 0, 'some', 'none')", "some|none|none|some"),
        ("decode(n, 1, 'one', NULL, 'nothing', 'other')", "one|nothing|other|other"), ("decode(n, 1, 'one', 3, 'three')", "one|NULL|NULL|three"), ("decode(n, month - 1, 'x', 'y')", "y|y|y|x"),
        ("charindex('an', s)", "0|0|NULL|2"), ("locate('b', s)", "3|0|NULL|1"), ("replicate(s, 2)", "a,ba,b||NULL|bananabanana"), ("mid(s, 2)", ",b||NULL|anana"), ("mid(s, 2, 1)", ",||NULL|a"),
        ("startswith(s, 'a')", "true|false|NULL|false"), ("endswith(s, 'a')", "false|false|NULL|true"), ("split(s, ',')", "[a, b]|['']|NULL|[banana]"), ("string_split(s, ',')[1]", "a||NULL|banana"),
        ("to_varchar(n)", "1|NULL|0|3"), ("to_char(d, 'MM/YY')", "01/24|02/24|NULL|01/24"), ("to_char(n)", "1|NULL|0|3"), ("regexp_contains(s, 'n.n')", "false|false|NULL|true"),
        ("truncate(n / 7, 2)", "0.14|NULL|0.0|0.42"), ("square(n)", "1.0|NULL|0.0|9.0"), ("safe_divide(6, n)", "6.0|NULL|NULL|2.0"), ("try_divide(n, n)", "1.0|NULL|NULL|1.0"), ("div0(6, n)", "6.0|NULL|0.0|2.0"),
        ("dateadd(month, 1, d)", "2024-02-29|2024-03-29|NULL|2024-02-15"), ("DATEADD('day', n, d)", "2024-02-01|NULL|NULL|2024-01-18"), ("dateadd(hh, -1, d)", "2024-01-30 23:00:00|2024-02-28 23:00:00|NULL|2024-01-14 23:00:00"),
        ("date_add('week', 2, d)", "2024-02-14|2024-03-14|NULL|2024-01-29"), ("date_add(d, 1)", "2024-02-01|2024-03-01|NULL|2024-01-16"), ("date_sub(d, 1)", "2024-01-30|2024-02-28|NULL|2024-01-14"),
        ("date_sub(d, INTERVAL 1 MONTH)", "2023-12-31|2024-01-29|NULL|2023-12-15"), ("add_months(d, 1)", "2024-02-29|2024-03-31|NULL|2024-02-15"), ("add_months(d, n)", "2024-02-29|NULL|NULL|2024-04-15"),
        ("eomonth(d)", "2024-01-31|2024-02-29|NULL|2024-01-31"), ("eomonth(d, -1)", "2023-12-31|2024-01-31|NULL|2023-12-31"),
        ("datediff(day, d, DATE '2024-03-01')", "30|1|NULL|46"), ("datediff(DATE '2024-03-01', d)", "30|1|NULL|46"), ("datediff(mm, '2023-12-31', d)", "1|2|NULL|1"), ("date_diff(year, d, DATE '2030-01-01')", "6|6|NULL|6"),
        ("datepart(quarter, d)", "1|1|NULL|1"), ("date_part(month, d)", "1|2|NULL|1"), ("date_trunc(month, d)::DATE", "2024-01-01|2024-02-01|NULL|2024-01-01"),
        ("format_date('%d.%m.', d)", "31.01.|29.02.|NULL|15.01."), ("date_format(d, '%c/%e/%y %H:%i %M %%')", "1/31/24 00:00 January %|2/29/24 00:00 February %|NULL|1/15/24 00:00 January %"),
        ("unix_timestamp(d)", "1706659200|1709164800|NULL|1705276800"), ("from_unixtime(n)", "1970-01-01 00:00:01|NULL|1970-01-01 00:00:00|1970-01-01 00:00:03"),
        ("to_json_string([n])", "[1]|[null]|[0]|[3]"), ("parse_json('[' || month || ']')[0]", "1|2|3|4"), ("json_extract_scalar('{\"a\": ' || month || '}', '$.a')", "1|2|3|4"),
    ] {
        let sql = format!("SELECT {expr} FROM t ORDER BY month");
        let (names, rows) = rows(&engine, &sql).unwrap_or_else(|error| panic!("{sql}: {error}"));
        assert_eq!(rows.join("|"), expected, "{expr}");
        assert!(names.eq_ignore_ascii_case(expr), "{names} instead of {expr}");
    }
}

#[test]
fn of_groups() {
    let engine = tables();
    for (sql, expected) in [
        ("listagg(s, '; ') WITHIN GROUP (ORDER BY month DESC)", "banana; ; a,b"), ("listagg(s)", "a,bbanana"), ("string_agg(s, '-') WITHIN GROUP (ORDER BY month)", "a,b--banana"), ("group_concat(n)", "1,0,3"),
        ("group_concat(DISTINCT n % 2, '+' ORDER BY n % 2)", "0+1"), ("logical_or(n > 2)", "true"), ("booland_agg(n > 2)", "false"), ("stdevp(n) FILTER (WHERE n > 0)", "1.0"), ("var(n) FILTER (WHERE n > 0)", "2.0"),
        ("percentile(n, 0.5)", "1.0"), ("percentile_approx(n, 0.5)", "1"),
    ] {
        assert_eq!(rows(&engine, &format!("SELECT {sql} FROM t")).unwrap_or_else(|error| panic!("{sql}: {error}")).1, [expected], "{sql}");
    }
    let run = |sql: &str| rows(&engine, sql).unwrap_or_else(|error| panic!("{sql}: {error}")).1.join("|");
    assert_eq!(run("SELECT month, listagg(n, '') OVER (ORDER BY month) FROM t ORDER BY month"), "1 1|2 1|3 10|4 103");
    assert_eq!(run("SELECT nvl(n, 0) AS x, count(*) FROM t GROUP BY nvl(n, 0) HAVING nvl(n, 0) < 3 ORDER BY nvl(n, 0)"), "0 2|1 1");
    assert_eq!(run("SELECT month FROM t WHERE nvl(n, 5) > (SELECT max(isnull(n, 0)) FROM t)"), "2");
    // Copies of an argument are the same call.
    assert_eq!(run("SELECT count(*) FROM (SELECT decode(floor(random() * 3), 0, 'a', 1, 'b', 2, 'c', 'none') AS x, newid() AS a, newid() AS b, rand() AS c FROM generate_series(1, 5000)) WHERE x = 'none' OR a = b OR c >= 1"), "0");
    assert_eq!(run("SELECT len(space(3)), char(65), getdate() = localtimestamp, curdate() = current_date, date_from_parts(2024, 2, 3), parse_date('%d.%m.%Y', '05.01.2024'), to_date('2024-01-05')"), "3 A true true 2024-02-03 2024-01-05 2024-01-05");
    // `20240131` is a date.
    assert_eq!(run("SELECT month FROM t WHERE d = '20240131' OR d > '20240220' ORDER BY 1"), "1|2");
    assert_eq!(run("SELECT '20240131'::DATE, ' 20240131 10:20'::TIMESTAMP, '20240131T10:20:30Z'::TIMESTAMP, TRY_CAST('20240231' AS DATE), TRY_CAST('202401311' AS DATE), TRY_CAST(s || '20240101' AS DATE) FROM t WHERE s = ''"), "2024-01-31 2024-01-31 10:20:00 2024-01-31 10:20:30 NULL NULL 2024-01-01");
    check_errors_of(&engine, &[
        ("SELECT date_format(d, 'yyyy-MM') FROM t", "date_format"), ("SELECT date_format(d, '%u') FROM t", "date_format"), ("SELECT nvl(n) FROM t", "nvl"), ("SELECT decode(n, 1) FROM t", "decode"),
        ("SELECT dateadd(n + 1, 1, d) FROM t", "dateadd"), ("SELECT nvl(n, 1) OVER () FROM t", "OVER"),
    ]);
}

/// Ways to say how many rows there should be.
#[test]
fn limits() {
    let engine = tables();
    for (sql, expected) in [
        ("SELECT TOP 2 month FROM t ORDER BY month DESC", "4|3"), ("SELECT TOP (1 + 1) month FROM t ORDER BY month", "1|2"), ("SELECT TOP 1 WITH TIES month FROM t ORDER BY n", "3"), ("SELECT DISTINCT TOP 1 n > 0 AS x FROM t WHERE n > 0", "true"), ("SELECT month FROM t ORDER BY month LIMIT 1, 2", "2|3"),
        ("SELECT * FROM (SELECT TOP 1 month FROM t ORDER BY month DESC) AS a UNION ALL SELECT TOP 1 0 FROM t ORDER BY 1", "0|4"), ("SELECT count(*) FROM t WHERE month IN (SELECT TOP 3 month FROM t ORDER BY month)", "3"),
    ] {
        assert_eq!(rows(&engine, sql).unwrap_or_else(|error| panic!("{sql}: {error}")).1.join("|"), expected, "{sql}");
    }
    assert_eq!(rows(&engine, "SELECT top, DISTINCT_top.top + 1 FROM (SELECT DISTINCT top FROM (SELECT 1 AS top) AS a) AS DISTINCT_top").unwrap().1, ["1 2"]);
    assert_eq!(rows(&engine, "SELECT 1 AS top, top.month, TOP.n AS m FROM t TOP JOIN (SELECT 1 AS top) AS x ON top.n = x.top").unwrap().1, ["1 1 1"]);
    for (limit, expected) in [("2.5", "3"), ("'2'", "2"), ("(SELECT count(*) FROM t) / 2", "2"), ("CASE WHEN (SELECT max(n) FROM t) > 2 THEN 1 ELSE 3 END", "1"), ("NULL", "4"), ("9.0 / 4 OFFSET (SELECT 7) / 2.0", "0")] {
        assert_eq!(rows(&engine, &format!("SELECT count(*) FROM (SELECT * FROM t LIMIT {limit}) AS x")).unwrap_or_else(|error| panic!("{limit}: {error}")).1, [expected], "{limit}");
    }
    // However the letters of its name are written.
    assert_eq!(rows(&engine, "SELECT count(*), max(T.month) FROM T JOIN t AS U ON T.month = u.month").unwrap().1, ["4 4"]);
    check_errors_of(&engine, &[("SELECT * FROM t LIMIT -1", "a number of rows"), ("SELECT * FROM t LIMIT 'x'", "a number of rows"), ("SELECT TOP 50 PERCENT month FROM t", "a clause")]);
}
