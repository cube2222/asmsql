//! Functions and constants of texts that came later: what PostgreSQL, DuckDB and DataFusion all have. Each result is what PostgreSQL returns, unless a comment says why not.

use crate::common::*;
use runtime::{Error, MemoryColumn, MemoryTable, Type};

/// All values of a query, by row.
fn run(sql: &str) -> Result<Vec<Vec<String>>, Error> {
    let texts = [Some("aéb"), None, Some(""), Some("a%c"), Some("a\nb"), Some("(030) 12-34 567"), Some("the quick brown fox, which jumps over the lazy dog")];
    let mut engine = engine();
    engine.add("t", MemoryTable::new(vec![
        ("s".into(), MemoryColumn::text(&texts)),
        ("i".into(), MemoryColumn::nullable(Type::Int32, &[Some(1), Some(2), Some(3), None, Some(5), Some(8364), Some(128512)])),
        ("p".into(), MemoryColumn::text(&[Some("a_b"), Some("%"), Some("()?"), Some(r"a\%c"), Some("(a|b)%"), Some("[(0-9]+% %"), None])),
        ("d".into(), MemoryColumn::text(&[Some("éx"), Some("b"), Some("x"), Some("%"), Some("ab"), Some("() -"), Some("aeiou")])),
    ]));
    let result = engine.query(sql)?;
    Ok(result.rows.iter().map(|row| row.map(|value| value.map_or("NULL".into(), |value| value.to_string())).collect()).collect())
}

/// The values of a single column.
fn column(expr: &str) -> String {
    run(&format!("SELECT {expr} FROM t")).unwrap_or_else(|error| panic!("{expr}: {error}")).concat().join("|")
}

fn error(sql: &str) -> String {
    run(sql).map(|rows| panic!("{sql}: {rows:?}")).unwrap_err().to_string()
}

#[test]
fn constants() {
    for (sql, expected) in [
        (r"E'a\nb'", "a\nb"), (r"e'\t\\\'\q'", "\t\\'q"), (r"E'it''s'", "it's"), (r"E'\x41\101\u00e4\U0001F600'", "AAä😀"), (r"'a\nb'", r"a\nb"), ("$$it's$$", "it's"), ("$x$a $$ b$x$", "a $$ b"),
        (r"E'a\nb' LIKE E'%\nb'", "true"), (r"DATE E'2024-01-02'", "2024-01-02"), (r"split_part(E'a\tb', E'\t', 2)", "b"), (r"E'\\d' || 'x'", r"\dx"), (r"regexp_replace('a1', E'\\d', 'x')", "ax"),
        ("TEXT 'abc'", "abc"), ("INTEGER '5' + 1", "6"), ("BOOLEAN 'true'", "true"), ("DOUBLE PRECISION '1.5'", "1.5"), ("SMALLINT '7'", "7"), ("DECIMAL(5, 2) '1.5'", "1.50"),
    ] {
        assert_eq!(run(&format!("SELECT {sql}")).unwrap().concat(), [expected], "{sql}");
    }
    assert_eq!(run("SELECT 1 AS e, 2 AS \"E\"").unwrap().concat(), ["1", "2"]);
    error(r"SELECT E'a");
    error(r"SELECT E'\0'");
    error("SELECT $$a");
    error("SELECT INTEGER 'a'");
}

#[test]
fn single_characters() {
    assert_eq!(column("ascii(s)"), "97|NULL|0|97|97|40|116");
    assert_eq!(column("chr(i)"), "\u{1}|\u{2}|\u{3}|NULL|\u{5}|€|😀");
    assert_eq!(column("'<' || chr(i + 64) || i || '>'"), "<A1>|<B2>|<C3>|NULL|<E5>|<\u{20ec}8364>|<\u{1f640}128512>");
    assert_eq!(column("upper(chr(coalesce(i % 26, 0) + 97)) || lower(chr(i % 26 + 65))"), "Bb|Cc|Dd|NULL|Ff|Ss|Uu");
    // All that there are.
    let all = "FROM generate_series(1, 1114111) AS t(n) WHERE n < 55296 OR n > 57343";
    assert_eq!(run(&format!("SELECT count(*), sum((ascii(chr(n)) = n)::INTEGER), sum((length(chr(n)) = 1)::INTEGER) {all}")).unwrap().concat(), ["1112063"; 3]);
    assert_eq!(run(&format!("SELECT strlen(chr(n)) AS bytes, count(*), min(n), max(n) {all} GROUP BY bytes ORDER BY bytes")).unwrap().concat().join(" "), "1 127 1 127 2 1920 128 2047 3 61440 2048 65535 4 1048576 65536 1114111");
    for number in ["0", "-1", "55296", "57343", "1114112", "9223372036854775807"] {
        assert!(error(&format!("SELECT chr({number})")).contains("there's no character with this number"), "{number}");
        assert!(error(&format!("SELECT chr(n) FROM generate_series({number}, {number}) AS t(n)")).contains("there's no character with this number"), "{number}");
    }
    assert_eq!(run("SELECT CASE WHEN n > 0 THEN chr(n) ELSE '-' END FROM generate_series(-1, 1) AS t(n) ORDER BY n").unwrap().concat(), ["-", "-", "\u{1}"]);
}

#[test]
fn sizes() {
    assert_eq!(column("bit_length(s)"), "32|NULL|0|24|24|120|400");
    assert_eq!(column("octet_length(s)"), "4|NULL|0|3|3|15|50");
    assert_eq!(run("SELECT bit_length('é'), octet_length('é'), ascii('é'), ascii('')").unwrap().concat(), ["16", "2", "233", "0"]);
}

#[test]
fn digests() {
    // PostgreSQL returns bytes, which it prints as the same digits with a `\x` before them.
    assert_eq!(column("left(sha256(s), 12)"), "987a4acf961d|NULL|e3b0c44298fc|44c0a465bb51|7e18f737311b|701e36ec144c|4d42873b8481");
    assert_eq!(run("SELECT sha256('abc'), sha256(NULL)").unwrap().concat(), ["ba7816bf8f01cfea414140de5dae2223b00361a396177a9cb410ff61f20015ad", "NULL"]);
}

#[test]
fn other_characters() {
    for (expr, expected) in [
        ("translate(s, 'aé%', 'bx')", "bxb|NULL||bc|b\nb|(030) 12-34 567|the quick brown fox, which jumps over the lbzy dog"),
        ("translate(s, '()- ', '')", "aéb|NULL||a%c|a\nb|0301234567|thequickbrownfox,whichjumpsoverthelazydog"),
        ("translate(s, d, 'E€')", "aEb|NULL||aEc|E\n€|E030€1234567|th€ qck brwn fx, whch jmps v€r th€ lEzy dg"),
        ("translate(s, 'aa', 'xy')", "xéb|NULL||x%c|x\nb|(030) 12-34 567|the quick brown fox, which jumps over the lxzy dog"),
        ("translate(s, NULL, 'x')", "NULL|NULL|NULL|NULL|NULL|NULL|NULL"),
        ("translate(s, '', 'x') = s", "true|NULL|true|true|true|true|true"),
        ("overlay(s PLACING 'XY' FROM 2)", "aXY|NULL|XY|aXY|aXY|(XY0) 12-34 567|tXY quick brown fox, which jumps over the lazy dog"),
        ("overlay(s PLACING 'XY' FROM 2 FOR 1)", "aXYb|NULL|XY|aXYc|aXYb|(XY30) 12-34 567|tXYe quick brown fox, which jumps over the lazy dog"),
        ("overlay(s PLACING d FROM 1 FOR 0)", "éxaéb|NULL|x|%a%c|aba\nb|() -(030) 12-34 567|aeiouthe quick brown fox, which jumps over the lazy dog"),
        ("overlay(s, '', i, 2)", "b|NULL||NULL|a\nb|(030) 12-34 567|the quick brown fox, which jumps over the lazy dog"),
        ("overlay(s PLACING '-' FROM 3 FOR -1)", "aé-éb|NULL|-|a%-%c|a\n-\nb|(0-030) 12-34 567|th-he quick brown fox, which jumps over the lazy dog"),
        ("overlay(s PLACING '-' FROM 9223372036854775807 FOR 9223372036854775807)", "aéb-|NULL|-|a%c-|a\nb-|(030) 12-34 567-|the quick brown fox, which jumps over the lazy dog-"),
    ] {
        assert_eq!(column(expr), expected, "{expr}");
    }
    for start in ["0", "-1", "i - 9000"] {
        assert!(error(&format!("SELECT overlay(s PLACING 'x' FROM {start}) FROM t")).contains("the first character of `overlay` has the number 1"), "{start}");
    }
}

/// PostgreSQL's meaning, which DataFusion shares. In DuckDB, the pattern is a regular expression for all of the text, without `%` and `_`.
#[test]
fn similar_texts() {
    for (pattern, expected) in [
        ("'a%'", "true|NULL|false|true|true|false|false"), ("'a_b'", "true|NULL|false|false|true|false|false"), ("'(a|t)%[bg]'", "true|NULL|false|false|true|false|true"), ("'a'", "false|NULL|false|false|false|false|false"),
        ("'(a|)'", "false|NULL|true|false|false|false|false"), (r"'a\%[a-c]'", "false|NULL|false|true|false|false|false"), ("'a#%c' ESCAPE '#'", "false|NULL|false|true|false|false|false"),
        ("'[^a]+[0-9 -]{4,}'", "false|NULL|false|false|false|true|false"), ("'%,%|a.b'", "false|NULL|false|false|false|false|true"), ("p", "true|NULL|true|true|true|true|NULL"), ("NULL", "NULL|NULL|NULL|NULL|NULL|NULL|NULL"),
        (r"'a\_b|\%' ESCAPE ''", "false|NULL|false|false|false|false|false"), // In PostgreSQL, it's about all letters, so the first one matches as well.
        ("'[[:alpha:], ]+'", "false|NULL|false|false|false|false|true"),
    ] {
        assert_eq!(column(&format!("s SIMILAR TO {pattern}")), expected, "{pattern}");
        let opposite = expected.replace("true", "yes").replace("false", "true").replace("yes", "false");
        assert_eq!(column(&format!("s NOT SIMILAR TO {pattern}")), opposite, "{pattern}");
    }
    for pattern in ["'(a'", "'a)'", "'[a'", r"'a+\'", "'*a'", "'(?:a)'", "'a+' ESCAPE 'ab'"] {
        error(&format!("SELECT s SIMILAR TO {pattern} FROM t"));
    }
}
