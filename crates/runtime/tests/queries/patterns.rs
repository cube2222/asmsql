//! `LIKE ANY`, `LIKE ALL` and `GLOB`, and some other syntax that few have: `WITH TIES`, `POSITIONAL JOIN`, `try` and `HUGEINT`. Compared with DuckDB, or with a longer query for the same.

use crate::{common::*, conveniences::check_errors_of, memory::table, subqueries::{compare_fixed, compare_rewritten}};
use runtime::{Engine, Options, Type};

fn text_column(name: &str, texts: &[Option<String>]) -> TestColumn {
    let values = texts.iter().enumerate().map(|(number, text)| text.as_ref().map(|_| number as i64)).collect();
    TestColumn { name: name.into(), ty: Type::Text, values, texts: texts.iter().map(|text| text.clone().unwrap_or_default()).collect(), nullable: true }
}

/// The others have none of these, or not with a list in brackets.
#[test]
fn any_and_all() {
    let ors = |patterns: &[&str], op: &str, joined: &str| patterns.iter().map(|pattern| format!("s {op} {pattern}")).collect::<Vec<_>>().join(joined);
    let mut queries = vec![];
    for patterns in [&["'o%'", "'%e'"][..], &["'x'", "''", "'t_o'"], &["'%'"], &["'O%'", "'%W%'", "NULL"]] {
        for op in ["LIKE", "NOT LIKE", "ILIKE", "NOT ILIKE"] {
            for (quantifier, joined) in [("ANY", " OR "), ("SOME", " OR "), ("ALL", " AND ")] {
                let expected = format!("SELECT id, {} FROM a", ors(patterns, op, joined));
                let of = patterns.join(", ");
                queries.extend([format!("({of})"), format!("(ARRAY[{of}])"), format!("([{of}]::VARCHAR[])")].map(|of| (format!("SELECT id, s {op} {quantifier} {of} FROM a"), expected.clone())));
                // From a table. There, nobody knows how many there are.
                let of_list = if patterns.contains(&"NULL") { continue } else { format!("SELECT a.id, a.s {op} {quantifier} (t.l) FROM a, (SELECT [{of}] AS l) AS t") };
                queries.push((of_list, expected.clone()));
            }
        }
    }
    let of_rows = [
        ("SELECT id, s LIKE ANY (l), s LIKE ALL (l), s NOT LIKE ANY (l), s NOT LIKE ALL (l) FROM (SELECT id, s, [left(s, 1) || '%', '%' || right(s, 1), CASE WHEN k > 2 THEN 'x%' END] AS l FROM a)",
            "SELECT id, s LIKE left(s, 1) || '%' OR s LIKE '%' || right(s, 1) OR s LIKE CASE WHEN k > 2 THEN 'x%' END, s LIKE left(s, 1) || '%' AND s LIKE '%' || right(s, 1) AND s LIKE CASE WHEN k > 2 THEN 'x%' END, \
             s NOT LIKE left(s, 1) || '%' OR s NOT LIKE '%' || right(s, 1) OR s NOT LIKE CASE WHEN k > 2 THEN 'x%' END, s NOT LIKE left(s, 1) || '%' AND s NOT LIKE '%' || right(s, 1) AND s NOT LIKE CASE WHEN k > 2 THEN 'x%' END FROM a"),
        ("SELECT count(*) FROM a WHERE s LIKE ANY ('o!%%', 't%', 'x') ESCAPE '!'", "SELECT count(*) FROM a WHERE s LIKE 't%' OR s = 'x'"),
        ("SELECT a.id, b.id FROM a JOIN b ON a.s LIKE ANY (b.s, 'x' || b.s)", "SELECT a.id, b.id FROM a JOIN b ON a.s LIKE b.s OR a.s LIKE 'x' || b.s"),
        ("SELECT id FROM a WHERE NOT s LIKE ANY ('o%', 't%') AND k > 1", "SELECT id FROM a WHERE NOT (s LIKE 'o%' OR s LIKE 't%') AND k > 1"),
        ("SELECT id, s LIKE ANY ([]::VARCHAR[]), s LIKE ALL ([]::VARCHAR[]), s LIKE ANY (NULL::VARCHAR[]) FROM a", "SELECT id, false, true, NULL FROM a"),
    ];
    queries.extend(of_rows.map(|(query, other)| (query.to_string(), other.to_string())));
    compare_rewritten("like-any", &queries.iter().map(|(query, other)| (&query[..], &other[..])).collect::<Vec<_>>());
}

/// Patterns that anybody could write, and ones that nobody would.
#[test]
fn random_globs() {
    let mut compared = 0;
    for seed in random::seeds("GLOB_SEED", "GLOB_SETS", 5) {
        let mut random = Random(seed);
        let mut text = |parts: &[&str], most: usize| -> String { (0..random.below(most)).map(|_| *random.pick(parts)).collect() };
        let texts: Vec<Option<String>> = (0..300).map(|number| (number % 20 > 0).then(|| text(&["a", "b", "c", "abc", "é", "€", "-", "]", "[", "*", "%", "_", ".", "\n", "^", "!", "\\"], 7))).collect();
        let patterns: Vec<String> = (0..150).map(|_| text(&["a", "b", "c", "abc", "*", "*", "*", "?", "?", "[abc]", "[a-c]*", "[!a]", "[!a-b]", "[]a]", "[a-]", "[^a]", "[*]", "[é€]", "\\*", "\\[", "\\?", "\\a", "%", "_", ".", "é", "€", "-", "]", "^", "$", "(", "+"], 6)).collect();
        let columns = [text_column("s", &texts)];
        let directory = Directory::new(&format!("globs-{seed}"));
        let queries: Vec<String> = patterns.iter().map(|pattern| format!("SELECT s, s GLOB '{pattern}' FROM t")).collect();
        let expected = expected(&create_table(&columns, &directory.0), &queries);
        let mut engine = Engine::new(Options { threads: 2, ..options() });
        engine.add("t", table(&columns));
        for (query, expected) in queries.iter().zip(&expected) {
            check(&format!("seed {seed}: {query}"), engine.query(query), expected);
            compared += 1;
        }
    }
    println!("compared {compared} patterns");
}

#[test]
fn globs_within_others() {
    compare_fixed("globs", &[
        "SELECT id, s GLOB '*o*' AND k > 1, s NOT GLOB 't*', NOT s GLOB '[!o]*', upper(s) GLOB 'T?O' = true FROM a",
        "SELECT k, count(*) FROM a WHERE s GLOB '[ot]*' GROUP BY k",
        "SELECT a.id, b.id FROM a JOIN b ON a.k = b.k AND a.s || b.s GLOB '*o*'",
        "SELECT id FROM a WHERE s || 'x' GLOB '*x' OR s GLOB NULL",
    ]);
}

#[test]
fn ties() {
    compare_rewritten("ties", &[
        ("SELECT id FROM a ORDER BY k FETCH FIRST 3 ROWS WITH TIES", "SELECT id FROM a QUALIFY rank() OVER (ORDER BY k) <= 3 ORDER BY k"),
        ("SELECT id, k AS x FROM a ORDER BY x DESC NULLS FIRST, m FETCH FIRST 5 ROWS WITH TIES", "SELECT id, k FROM a QUALIFY rank() OVER (ORDER BY k DESC NULLS FIRST, m) <= 5"),
        ("SELECT s, count(*) AS n FROM a GROUP BY s ORDER BY 2 DESC FETCH NEXT ROW WITH TIES", "SELECT s, count(*) FROM a GROUP BY s QUALIFY rank() OVER (ORDER BY count(*) DESC) <= 1"),
        ("SELECT k FROM a UNION ALL SELECT k FROM b ORDER BY k DESC FETCH FIRST 2 ROWS WITH TIES", "SELECT k FROM (SELECT k FROM a UNION ALL SELECT k FROM b) QUALIFY rank() OVER (ORDER BY k DESC) <= 2"),
        ("SELECT k FROM a UNION SELECT m FROM b ORDER BY 1 FETCH FIRST 2 ROWS WITH TIES", "SELECT k FROM a UNION SELECT m FROM b ORDER BY 1 LIMIT 2"),
        ("SELECT DISTINCT k, m FROM a ORDER BY k FETCH FIRST 2 ROWS WITH TIES", "SELECT k, m FROM (SELECT DISTINCT k, m FROM a) QUALIFY rank() OVER (ORDER BY k) <= 2"),
        ("SELECT id FROM a QUALIFY row_number() OVER (PARTITION BY k ORDER BY id) = 1 ORDER BY m FETCH FIRST 2 ROWS WITH TIES", "SELECT id FROM (SELECT min(id) AS id, arg_min(coalesce(m, 1000), id) AS m FROM a GROUP BY k) QUALIFY rank() OVER (ORDER BY m) <= 2"),
        ("SELECT TOP 3 WITH TIES id FROM a ORDER BY k", "SELECT id FROM a QUALIFY rank() OVER (ORDER BY k) <= 3"),
        ("SELECT (SELECT count(*) FROM (SELECT 1 FROM b WHERE b.k = a.k ORDER BY b.m FETCH FIRST 1 ROW WITH TIES)) FROM a", "SELECT (SELECT count(*) FROM b WHERE b.k = a.k AND coalesce(b.m, 1000) = (SELECT min(coalesce(c.m, 1000)) FROM b AS c WHERE c.k = a.k)) FROM a"),
        ("SELECT count(*), max(k) FROM (SELECT k FROM a ORDER BY k OFFSET 2 ROWS FETCH FIRST 3 ROWS WITH TIES)", "SELECT greatest(count(*) - 2, 0), CASE WHEN count(*) > 2 THEN max(k) END FROM (SELECT k FROM a QUALIFY rank() OVER (ORDER BY k) <= 5)"),
    ]);
}

#[test]
fn positional_joins() {
    let [a, b, c] = ["a", "b", "c"].map(|table| format!("(SELECT * FROM {table} WHERE id % 3 > 0 ORDER BY id) AS {table}"));
    compare_fixed("positional", &[
        &format!("SELECT * FROM {a} POSITIONAL JOIN {b}"),
        &format!("SELECT a.id, b.s, c.x FROM {a} POSITIONAL JOIN {b} POSITIONAL JOIN {c}"),
        &format!("SELECT a.*, b.id FROM {a} POSITIONAL JOIN {b} WHERE a.k = b.k"),
        &format!("SELECT a.k, count(*), sum(b.x), count(b.id) FROM {a} POSITIONAL JOIN {b} GROUP BY a.k"),
        &format!("SELECT count(*), count(a.id), count(b.id), count(c.id) FROM (SELECT id FROM a WHERE k = 1) AS a POSITIONAL JOIN {b} POSITIONAL JOIN (SELECT id FROM c WHERE k > 1000) AS c"),
        &format!("SELECT x, y FROM (SELECT x FROM a ORDER BY id) POSITIONAL JOIN (SELECT y FROM b ORDER BY id)"),
        "SELECT id, (SELECT sum(p.x * q.y) FROM (VALUES (1), (2)) AS p (x) POSITIONAL JOIN (VALUES (3), (4), (5)) AS q (y)) FROM a",
    ]);
}

#[test]
fn tries_and_large_numbers() {
    compare_fixed("tries", &[
        "SELECT id, try(s::INTEGER), try(s::DATE), try((s || k)::INTEGER + 1), try(id::VARCHAR::INTEGER) FROM a",
        "SELECT id, try(strptime(s, '%Y')), try(x::VARCHAR::SMALLINT > 5), try(x + 1), coalesce(try(s::DOUBLE), -1) FROM a",
        "SELECT id, try(2147483640 + id), try(-2147483640 - id), try(100000 * id), try(9223372036854775800 + id::BIGINT), try(-9223372036854775800 - id::BIGINT), try(id::BIGINT - (-9223372036854775800)) FROM a",
        "SELECT id, try(2147483640 + id > 5), try(2147483640 + s::INTEGER), try(1000 * (100000 * id) + 1) FROM a",
        "SELECT x::HUGEINT, x::HUGEINT // 7, x::HUGEINT % 7, -x::HUGEINT + 1.5, x::INT128 / 2 FROM a",
        "SELECT k, sum(x::HUGEINT * 10000000000000), max(x::HUGEINT) FROM a GROUP BY k",
        "SELECT '12345678901234567890123456789'::HUGEINT // 1000 + id FROM a",
    ]);
}

#[test]
fn what_does_not_work() {
    let mut engine = Engine::new(Options { threads: 2, ..Default::default() });
    engine.add("t", table(&[TestColumn::new("x", Type::Int64, vec![Some(1)], false), text_column("s", &[Some("a".into())])]));
    check_errors_of(&engine, &[
        ("SELECT s LIKE ANY (SELECT 'a%') FROM t", "`EXISTS (SELECT 1 FROM ... WHERE text LIKE pattern)` works"),
        ("SELECT s GLOB s FROM t", "its pattern isn't a constant"),
        ("SELECT s GLOB '[a' FROM t", "has no `]`"),
        ("SELECT x FROM t FETCH FIRST 2 ROWS WITH TIES", "without an `ORDER BY`"),
        ("SELECT x FROM t ORDER BY x FETCH FIRST 2 PERCENT ROWS ONLY", "only a number of rows"),
        ("SELECT * FROM t ORDER BY 1 FETCH FIRST 2 ROWS WITH TIES", "it isn't clear which column that is"),
        ("SELECT * FROM t JOIN t AS u USING (x) POSITIONAL JOIN t AS v", "next to other joins"),
        ("SELECT try(9223372036854775807 * x) FROM t", "only possible for casts"),
        ("SELECT try(coalesce(s::INTEGER, 0)) FROM t", "only possible for casts"),
        ("SELECT '170141183460469231731687303715884105727'::HUGEINT", "cannot convert"),
        ("SELECT 5::UHUGEINT", "the type UHUGEINT"),
    ]);
}
