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
    assert_eq!(column("left(sha512(s), 12)"), "9a2dfe68ba7c|NULL|cf83e1357eef|1a8dac6d4bfa|377f7c6560b2|8d608f200294|64953f9df850");
    assert_eq!(run("SELECT length(md5('a')), length(sha1('a')), length(sha224('a')), length(sha256('a')), length(sha384('a')), length(sha512('a'))").unwrap().concat(), ["32", "40", "56", "64", "96", "128"]);
    // In PostgreSQL, that's how to get the digits.
    assert_eq!(run("SELECT encode(sha256('abc'), 'hex') = sha256('abc'), encode(sha256('abc'), 'base64')").unwrap().concat(), ["true", "ungWv48Bz+pBQUDeXa4iI7ADYaOWF3qctBD/YfIAFa0="]);
}

#[test]
fn encodings() {
    assert_eq!(column("encode(s, 'base64')"), "YcOpYg==|NULL||YSVj|YQpi|KDAzMCkgMTItMzQgNTY3|dGhlIHF1aWNrIGJyb3duIGZveCwgd2hpY2gganVtcHMgb3ZlciB0aGUgbGF6eSBkb2c=");
    assert_eq!(column("encode(left(s, 5), 'hex')"), "61c3a962|NULL||612563|610a62|2830333029|7468652071");
    for encoding in ["base64", "hex"] {
        assert_eq!(column(&format!("decode(encode(s, '{encoding}'), '{encoding}') = s")), "true|NULL|true|true|true|true|true");
    }
    assert_eq!(run("SELECT decode('YWI=', 'base64'), decode('6A6b', 'hex'), from_base64(to_base64('ż')), unhex('41'), decode(NULL, 'hex'), length(encode(repeat('a', 1000), 'base64'))").unwrap().concat(), ["\\x6162", "\\x6a6b", "\\xc5bc", "\\x41", "NULL", "1336"]);
    // These are bytes, so another function makes a text of them.
    assert_eq!(run("SELECT decode(decode('YWI=', 'base64')), convert_from(decode('6A6b', 'hex'), 'UTF8'), decode(from_base64(to_base64('ż'))), decode(unhex('41'))").unwrap().concat(), ["ab", "jk", "ż", "A"]);
    for wrong in ["decode('YWI', 'base64')", "decode('YW$=', 'base64')", "decode(s, 'base64') FROM t"] {
        assert!(error(&format!("SELECT {wrong}")).contains("a text isn't valid base64"), "{wrong}");
    }
    for wrong in ["decode('abc', 'hex')", "decode('0g', 'hex')", "decode(s, 'hex') FROM t"] {
        assert!(error(&format!("SELECT {wrong}")).contains("a text doesn't only have pairs of hexadecimal digits"), "{wrong}");
    }
    assert!(error("SELECT encode('a', 'escape')").contains("There's `base64` and `hex`"));
}

#[test]
fn distances() {
    assert_eq!(column("levenshtein(s, d)"), "2|NULL|1|2|1|11|46");
    assert_eq!(column("levenshtein(s, 'the quick brown fox')"), "18|NULL|19|18|18|17|31");
    assert_eq!(run("SELECT levenshtein('kitten', 'sitting'), levenshtein('ó', 'o'), levenshtein('', 'abc'), levenshtein(NULL, 'a'), levenshtein(repeat('a', 100), repeat('a', 90) || 'b')").unwrap().concat(), ["3", "1", "3", "NULL", "10"]);
}

#[test]
fn starts() {
    assert_eq!(column("s ^@ 'a'"), "true|NULL|false|true|true|false|false");
    assert_eq!(column("s ^@ left(d, 1)"), "false|NULL|false|false|true|true|false");
    // As in PostgreSQL, it comes after `||` and before `=`.
    assert_eq!(run("SELECT 1 + 1 = 2 AND 'a' || 'b' ^@ 'ab', 'abc' ^@ '', 'abc' ^@ NULL").unwrap().concat(), ["true", "true", "NULL"]);
}

/// As for `regexp_replace`, an empty match right after another one doesn't count, as in DuckDB and DataFusion. In PostgreSQL, `regexp_count('aaa', 'a*')` is 2.
#[test]
fn all_matches() {
    assert_eq!(column("regexp_count(s, '[a-z]+')"), "2|NULL|0|2|2|0|10");
    assert_eq!(column("regexp_count(s, '')"), "4|NULL|1|4|4|16|51");
    assert_eq!(column("regexp_count(s, 'T|É', 1, 'i')"), "1|NULL|0|0|0|0|2");
    assert_eq!(run("SELECT regexp_count('aaa', 'a*'), regexp_count('', 'a*'), regexp_count(NULL, 'a')").unwrap().concat(), ["1", "1", "NULL"]);
    assert!(error("SELECT regexp_count('abc', 'b', 2)").contains("it only starts at the first character"));

    assert_eq!(column("regexp_split_to_array(s, '[^a-z0-9]+')"), "[a, b]|NULL|['']|[a, c]|[a, b]|['', 030, 12, 34, 567]|[the, quick, brown, fox, which, jumps, over, the, lazy, dog]");
    // Between all characters, but not at the start or the end.
    assert_eq!(run("SELECT regexp_split_to_array('aéb', ''), regexp_split_to_array('axxbc', 'x*'), regexp_split_to_array('xab', 'x*'), regexp_split_to_array('', ''), regexp_split_to_array('aXb', 'x', 'i')").unwrap().concat(), ["[a, é, b]", "[a, b, c]", "['', a, b]", "['']", "[a, b]"]);
    assert_eq!(column("array_length(string_split_regex(s, 'o'))"), "1|NULL|1|1|1|1|5");
    assert!(error("SELECT regexp_split_to_array(s, d) FROM t").contains("the pattern isn't a constant"));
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

/// Parts of a text that a pattern finds, where null means that there are none. What isn't in PostgreSQL is as in DuckDB.
#[test]
fn matches_of_patterns() {
    let null = "NULL|NULL|NULL|NULL|NULL|NULL|NULL";
    for (expr, expected) in [
        ("substring(s FROM '[aeiou]')", "a|NULL|NULL|a|a|NULL|e"),
        ("substring(s FROM '(.)[%n]')", "NULL|NULL|NULL|a|NULL|NULL|w"),
        ("substring(s, '(x)?[a-c]')", null),
        ("substring(s FROM 'x*')", "|NULL|||||"),
        ("substring(s FROM d)", "NULL|NULL|NULL|%|NULL|NULL|NULL"),
        ("regexp_substr(s, '([a-z])[%o]')", "NULL|NULL|NULL|a%|NULL|NULL|ro"),
        ("regexp_substr(s, '([A-Z])[%O]', 1, 1, 'i', 1)", "NULL|NULL|NULL|a|NULL|NULL|r"),
        ("regexp_match(s, '(\\d+)-?(\\d+)?')", "NULL|NULL|NULL|NULL|NULL|[030, NULL]|NULL"),
        ("regexp_match(s, 'b')", "[b]|NULL|NULL|NULL|[b]|NULL|[b]"),
        ("regexp_match(s, '')", "['']|NULL|['']|['']|['']|['']|['']"),
        ("(regexp_match(s, '(\\d+)-?(\\d+)?'))[1]", "NULL|NULL|NULL|NULL|NULL|030|NULL"),
        ("(regexp_match(s, '(\\d+)-?(\\d+)?'))[2]", null),
        ("(regexp_match(s, '(\\d+)-?(\\d+)?'))[3]", null),
        ("(regexp_match(s, '[A-Z]', 'i'))[1]", "a|NULL|NULL|a|a|NULL|t"),
        ("regexp_extract_all(s, '[a-z]')", "[a, b]|NULL|[]|[a, c]|[a, b]|[]|[t, h, e, q, u, i, c, k, b, r, o, w, n, f, o, x, w, h, i, c, h, j, u, m, p, s, o, v, e, r, t, h, e, l, a, z, y, d, o, g]"),
        ("regexp_extract_all(s, '(\\d)(\\d)?', 2)", "[]|NULL|[]|[]|[]|[3, NULL, 2, 4, 6, NULL]|[]"),
        ("regexp_extract(s, '(\\d+)\\) (\\d+)', ['area', 'rest'])", "{'area': '', 'rest': ''}|{'area': NULL, 'rest': NULL}|{'area': '', 'rest': ''}|{'area': '', 'rest': ''}|{'area': '', 'rest': ''}|{'area': 030, 'rest': 12}|{'area': '', 'rest': ''}"),
    ] {
        assert_eq!(column(expr), expected, "{expr}");
    }
    assert!(error("SELECT substring(s FROM '(') FROM t").contains("regular expression"));
    assert!(error("SELECT regexp_match(s, 'a', 'q') FROM t").contains("options"));
}

#[test]
fn numbers_in_formats() {
    let run = |sql: &str| run(sql).unwrap_or_else(|error| panic!("{sql}: {error}")).concat().join("|");
    assert_eq!(run("SELECT to_char(1234.5, 'FM999,990.00'), to_char(-7, '000'), to_char(0.256 * 100, 'FM990.0%'), to_char(1234567.891, 'FM$9,999,999.99'), to_char(NULL::INTEGER, '9')"), "1,234.50|-007|25.6%|$1,234,567.89|NULL");
    assert_eq!(run("SELECT to_char(x, 'FM9990.00') FROM (VALUES (1), (-999.995), (9999.995), (NULL)) t(x) ORDER BY x"), "-1000.00|1.00|####.##|NULL");
    for ty in ["SMALLINT", "INTEGER", "BIGINT", "UBIGINT", "DOUBLE", "REAL", "DECIMAL(9, 3)", "DECIMAL(38, 10)"] {
        assert_eq!(run(&format!("SELECT to_char(x::{ty}, 'FM999,999.0'), to_char(x::{ty}, 'S9') FROM (VALUES (1), (20), (30000)) t(x) ORDER BY x")), "1.0|+1|20.0|+#|30,000.0|+#", "{ty}");
    }
    assert_eq!(run("SELECT to_char(x, 'FM9999999999999999990'), to_char(x, '99') FROM (VALUES (9223372036854775807), (-9223372036854775807 - 1)) t(x) ORDER BY x"), "-9223372036854775808|-##|9223372036854775807| ##");
    assert_eq!(run("SELECT to_char(x, 'FM990.0') FROM (VALUES ('NaN'::DOUBLE), ('Infinity'), (1e300), (-1e300), (0.05)) t(x)"), "###.#|###.#|###.#|-###.#|0.1");
    assert_eq!(run("SELECT to_char(sum(x), 'FM999,999,999,999,999,999,990.00') FROM (VALUES (999999999999999999.99::DECIMAL(20, 2)), (0.01)) t(x)"), "1,000,000,000,000,000,000.00");
    for format in ["999PR", "L99", "9EEEE", "x", ".99"] {
        assert!(error(&format!("SELECT to_char(5, '{format}')")).contains("the format"), "{format}");
    }
    assert!(error("SELECT to_char(5, s) FROM t").contains("constant"));
}

#[test]
fn parts_and_periods() {
    let run = |sql: &str| run(sql).unwrap_or_else(|error| panic!("{sql}: {error}")).concat().join("|");
    assert_eq!(run("SELECT width_bucket(5.35, 0.024, 10.06, 5), width_bucket(0, 0, 10, 5), width_bucket(10, 0, 10, 5), width_bucket(-1, 0, 10, 5), width_bucket(3, 10, 0, 5), width_bucket(11, 10, 0, 5), width_bucket(0, 10, 0, 5)"), "3|1|6|0|4|0|6");
    // With floats, 0.29 * 100 is a bit less than 29.
    assert_eq!(run("SELECT width_bucket(x, 0, 1, 100), width_bucket(x::DOUBLE, 0, 1, 100), width_bucket(NULL, 0, 1, 100) FROM (VALUES (0.29)) t(x)"), "30|29|NULL");
    assert_eq!(run("SELECT width_bucket(x, low, high, 4) FROM (VALUES (1, 0, 8, 1), (7, 8, 0, 2), (8, 0, 8, 3), (3, NULL, 2, 4)) t(x, low, high, n) ORDER BY n"), "1|1|5|NULL");
    for sql in ["SELECT width_bucket(5, 3, 3, 2)", "SELECT width_bucket(5, 0, 3, 0)", "SELECT width_bucket(1, x, 2, 2) FROM (VALUES (1), (2)) t(x)"] {
        assert!(error(sql).contains("width_bucket"), "{sql}");
    }

    let period = |start: i64, end: &str| format!("(DATE '2024-01-01' + {start}, DATE '2024-01-01' + {end})");
    for (first, second, expected) in [
        ((0, "31"), (31, "60"), "false"), ((0, "32"), (31, "60"), "true"), ((31, "0"), (14, "14"), "true"), ((14, "14"), (14, "20"), "true"), ((20, "20"), (14, "20"), "false"),
        ((0, "INTERVAL '40 days'"), (31, "60"), "true"), ((0, "NULL"), (0, "60"), "NULL"), ((4, "NULL"), (0, "60"), "true"), ((4, "NULL"), (5, "60"), "NULL"),
    ] {
        let sql = format!("SELECT {} OVERLAPS {}", period(first.0, first.1), period(second.0, second.1));
        assert_eq!(run(&sql), expected, "{sql}");
    }
    assert_eq!(run("SELECT (TIME '10:00', TIME '11:00') OVERLAPS (TIME '10:30', INTERVAL '1 hour'), ('2024-01-01', '2024-02-01') OVERLAPS (TIMESTAMP '2024-01-15 10:00', '2024-03-01')"), "true|true");
    assert_eq!(run("SELECT count(*) FROM (VALUES (1, 3), (3, 5), (4, 9)) a(s, e), (VALUES (2, 4), (9, 12)) b(s, e) WHERE (DATE '2024-01-01' + a.s, DATE '2024-01-01' + a.e) OVERLAPS (DATE '2024-01-01' + b.s, DATE '2024-01-01' + b.e)"), "2");
    assert!(error("SELECT (1, 5) OVERLAPS (2, 3)").contains("dates and times"));
}
