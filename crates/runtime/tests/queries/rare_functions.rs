//! Functions and operators that few queries need, mostly compared with DuckDB: `format` and `printf`, `a && b` for lists, `strip_accents`, `isnan` and so on.

use crate::common::make_engine;
use crate::{conveniences::{check_errors_of, rows}, subqueries::compare_fixed};
use runtime::Options;

fn run(sql: &str) -> String {
    let engine = make_engine(Options { threads: 2, ..Default::default() });
    rows(&engine, sql).unwrap_or_else(|error| panic!("{sql}: {error}")).1.join("|")
}

/// A half is rounded away from 0, as everywhere else in ours. In C and DuckDB, it's rounded to the closest even digit here.
#[test]
fn formats() {
    compare_fixed("formats", &[
        "SELECT id, format('{} {}', id, s), format('{1}: {0:,}', x * 100000, s), format('{:>5}|{:<5}|{:5}|', s, s, s), format('{:05d}|{:6d}|{:<6d}|{:+d}', x - 10, x, x, x - 10), format('{:x} {:X} {{}}', id, id) FROM a",
        "SELECT id, format('{} {} {}', y::DOUBLE, day, x > 5), format('{:.3}', s), format('{:.2f}|{:9.1f}|{:,.1f}', x + 0.26::DOUBLE, x + 0.26::DOUBLE, x * 12345.26::DOUBLE), format('a'), format('{}', x, 1), format('{:s}', s) FROM a",
        "SELECT id, printf('%d: %s', id, s), printf('%05d|%-5d|%5d|%+d|%,d', x - 10, x, x, x, x * 100000), printf('%5s|%-5s|%.2s%%', s, s, s), printf('%x %X', id, id), printf('%2$s %1$s', s, day) FROM a",
        "SELECT printf('%f|%.1f|%8.3f', x + 0.25::DOUBLE, x + 0.126::DOUBLE, -x - 0.5::DOUBLE), printf('%i', id) FROM a",
        "SELECT k, max(format('{:>4}', id)), format('{} rows', count(*)) FROM a GROUP BY k",
    ]);
    // In PostgreSQL, where null is an empty text.
    assert_eq!(run("SELECT format('%s of %s', 1, NULL), format('%2$s %1$s', 5, 'a'), format('100%%'), format('%10s|%-5s|', 'a', 'b'), format('%s', 1.5)"), "1 of  a 5 100%          a|b    | 1.5");
    check_errors_of(&make_engine(Options { threads: 1, ..Default::default() }), &[
        ("SELECT format('{} {}', 1)", "there's no value number 2"),
        ("SELECT format('{:e}', 1.5)", "it can only have `{}`"),
        ("SELECT format('}')", "a `}` without a `{`"),
        ("SELECT format(s, 1) FROM (SELECT 'a' AS s)", "isn't a constant"),
        ("SELECT printf('%d', 1.5)", "isn't a whole number"),
        ("SELECT format('%I', 'a')", "it can only have `%s`"),
        ("SELECT printf('%0$d', 1)", "numbered from 1 on"),
    ]);
}

#[test]
fn operators_for_lists() {
    compare_fixed("list-operators", &[
        "SELECT id, [x, k] && [5, 6, 7], [x, k, m] @> [coalesce(k, 0)], [5] <@ [x, k], [s] && ['one', 'x'], NULL && [x], [x] && []::INTEGER[], [x] @> []::INTEGER[] FROM a",
        "SELECT id FROM a WHERE [x, k] && [k, 5] AND NOT [coalesce(x, 0)] <@ [1, 2, 3] OR [s] @> ['two']",
        "SELECT a.id, b.id FROM a JOIN b ON [a.x, a.k] && [b.x, b.k]",
        "SELECT id, [[x], [k]] && [[5], [6]], [{'a': x}] @> [{'a': 5}] FROM a WHERE x IS NOT NULL AND k IS NOT NULL",
        "SELECT id, list_where([id, x, k], [true, x > 5, k > 2]) FROM a WHERE x IS NOT NULL AND k IS NOT NULL",
    ]);
    // As in PostgreSQL and DataFusion. In DuckDB, that's true.
    assert_eq!(run("SELECT [1, NULL] @> [NULL], [1, NULL] @> [1, NULL], [1, NULL] @> [1], NULL @> [NULL::INTEGER]"), "false false true NULL");
    // Only DataFusion has these.
    assert_eq!(run("SELECT list_sort(array_union([1, NULL, 1], [2, NULL])), array_except([1, NULL, 1, 3], [2, 3]), array_except([1, NULL, 1, 3], [2, NULL]), array_except([1], [1]), array_union(['a'], ['b', 'a'])"), "[1, 2, NULL] [1, NULL] [1, 3] [] [a, b]");
    assert_eq!(run("SELECT array_union(l, [5]), array_except(l, [2]), array_except([2], l) FROM (VALUES ([1, 2]), ([2, NULL]), (NULL), ([])) AS t (l)"), "[1, 2, 5] [1] []|[2, 5, NULL] [NULL] []|NULL NULL NULL|[5] [] [2]");
    check_errors_of(&make_engine(Options { threads: 1, ..Default::default() }), &[("SELECT 'a' && 'b'", "it's about VARCHAR and not a list"), ("SELECT 5 @> 6", "INTEGER and not JSON")]);
}

#[test]
fn other_functions() {
    compare_fixed("rare-functions", &[
        "SELECT id, strip_accents(s || 'é Åß' || chr(769) || upper(s)), strip_accents(s), sha1(s), hex(s), hex(x), hex(-id) FROM a",
        "SELECT strip_accents('Čeština naïve ÅØßæ ﬁ ñ ệ 한 é が ἄ й ǖ'), strip_accents('Ünïcödé is a läng text with máný accents ąęćżź'), strip_accents(''), strip_accents(NULL), strip_accents('مُحَمَّد हिन्दी')",
        "SELECT id, isnan(y), isinf(y / (x - x)), isfinite(y), isnan('nan'::DOUBLE + x), isfinite('nan'::DOUBLE), isnan(x) FROM a WHERE y <> 0 AND x IS NOT NULL",
    ]);
    // As in PostgreSQL.
    assert_eq!(run("SELECT make_interval(1, 2, 3, 4, 5, 6, 7.5), make_interval(days => 10, hours => 5), make_interval(secs => 1.5), make_interval()"), "1 year 2 months 25 days 05:06:07.5 10 days 05:00:00 00:00:01.5 00:00:00");
    assert_eq!(run("SELECT DATE '2024-01-31' + make_interval(months => n), DATE '2024-01-31' + make_interval(0, 0, n) FROM (VALUES (1), (13)) AS t (n)"), "2024-02-29 00:00:00 2024-02-07 00:00:00|2025-02-28 00:00:00 2024-05-01 00:00:00");
    check_errors_of(&make_engine(Options { threads: 1, ..Default::default() }), &[("SELECT make_interval(1, 2, 3, 4, 5, 6, 7, 8)", "too many arguments"), ("SELECT make_interval(foo => 5)", "its arguments are called years, months")]);
}
