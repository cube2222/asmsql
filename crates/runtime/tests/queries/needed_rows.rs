//! What the optimizer changes, compared with DuckDB, and with engines that go without some of it.

use crate::{common::*, subqueries::{compare_fixed, compare_fixed_without_each, compare_rewritten, compare_without_each}};

/// Each reader of a result needs other rows. These are all that's calculated.
#[test]
fn rows_that_several_readers_need() {
    let groups = "WITH t AS (SELECT k, m, sum(x) AS n, count(*) AS c FROM a GROUP BY k, m)";
    let windows = "WITH t AS (SELECT id, k, m, row_number() OVER (PARTITION BY k ORDER BY id) AS n, count(*) OVER (PARTITION BY k, m) AS c FROM a)";
    let sets = "WITH t AS (SELECT k, m, sum(x) AS n, count(*) AS c FROM a GROUP BY ROLLUP (k, m))";
    let sides = "WITH t AS (SELECT 'a' AS kind, k, m, sum(x) AS n, count(*) AS c FROM a GROUP BY k, m UNION ALL SELECT 'b', k, m, sum(y), count(x) FROM b GROUP BY k, m UNION ALL SELECT s, k, m, id, 5 FROM c)";
    let readers = [
        "SELECT p.k, p.n, q.n FROM t AS p JOIN t AS q ON p.k = q.k WHERE p.m = 1 AND q.m = 2",
        "SELECT p.k, p.n, q.n FROM t AS p JOIN t AS q ON p.k = q.k WHERE p.m = 1 AND p.n > 5 AND q.m = 2",
        "SELECT p.k, p.n, q.n FROM t AS p LEFT JOIN t AS q ON p.k = q.k AND q.m = 2 WHERE p.k > 3",
        "SELECT k, n FROM t WHERE k = 1 UNION ALL SELECT m, n FROM t WHERE k = 5 AND n < 100 UNION ALL SELECT k, c FROM t WHERE k > 6 AND m = 2",
        "SELECT k, n FROM t WHERE k = 1 UNION ALL SELECT k, n FROM t WHERE k = 1 AND n > 5",
        "SELECT k, n FROM t WHERE k = 1 UNION ALL SELECT k, count(*) FROM t GROUP BY k",
        "SELECT k, n FROM t WHERE k IS NULL OR n IS NULL UNION ALL SELECT k, n FROM t WHERE k BETWEEN 2 AND 4",
        "SELECT k, n FROM t WHERE k < 6 AND n > (SELECT avg(n) FROM t WHERE k < 4)",
        "SELECT k, n FROM t WHERE k < 6 AND n > (SELECT avg(n) FROM t WHERE k < 4) AND c >= (SELECT min(c) FROM t WHERE m = 2)",
        "SELECT p.k, (SELECT max(q.n) FROM t AS q WHERE q.k = p.k AND q.m = 1) FROM t AS p WHERE p.k > 2",
        "SELECT k, n FROM t WHERE false UNION ALL SELECT k, n FROM t WHERE k = 2",
    ];
    let of_kinds = [
        "SELECT p.k, p.n, q.n FROM t AS p JOIN t AS q ON p.k = q.k WHERE p.kind = 'a' AND q.kind = 'b'",
        "SELECT p.k, p.n, q.n FROM t AS p JOIN t AS q ON p.k = q.k WHERE p.kind = 'a' AND p.m = 1 AND q.kind = 'b' AND q.m = 2 AND q.n > 3",
        "SELECT * FROM t WHERE kind = 'b' AND k > 4",
        "SELECT kind, count(*) FROM t WHERE kind IN ('b', 'c', 'x') GROUP BY kind",
        "SELECT count(*), max(n) FROM t WHERE kind = 'nothing like that'",
    ];
    let mut queries: Vec<String> = [groups, windows, sets, sides].iter().flat_map(|with| readers.iter().map(move |reader| format!("{with} {reader}"))).collect();
    queries.extend(of_kinds.iter().map(|reader| format!("{sides} {reader}")));
    // Here, one side is only needed as far as the other one has the same rows, but somebody else needs all of it.
    let whole = "WITH t AS (SELECT k, count(*) AS n FROM a GROUP BY k)";
    let compared = [
        "SELECT k, m FROM b INTERSECT SELECT * FROM t UNION ALL SELECT * FROM t",
        "SELECT * FROM t INTERSECT SELECT k, m FROM b UNION ALL SELECT * FROM t",
        "SELECT * FROM t EXCEPT SELECT k, m FROM b UNION ALL SELECT * FROM t",
        "SELECT k, m FROM b EXCEPT SELECT * FROM t UNION ALL SELECT * FROM t",
        "SELECT u.k, (SELECT sum(n) FROM t) FROM (SELECT k, m FROM b INTERSECT SELECT * FROM t) AS u",
        "SELECT u.k, t.n FROM (SELECT k, m FROM b INTERSECT SELECT * FROM t) AS u RIGHT JOIN t ON t.k = u.k",
    ];
    queries.extend(compared.iter().map(|reader| format!("{whole} {reader}")));
    compare_fixed("readers", &queries.iter().map(|query| &query[..]).collect::<Vec<_>>());
}

/// `HAVING` and `QUALIFY` can say something about keys, also in a part of a condition.
#[test]
fn conditions_about_keys() {
    compare_fixed("keys", &[
        "SELECT k, sum(x) FROM a GROUP BY k HAVING k > 3",
        "SELECT k, sum(x) FROM a GROUP BY k HAVING k > 3 AND sum(x) > 10",
        "SELECT k, m, sum(x) FROM a GROUP BY k, m HAVING k = 1 AND sum(x) > 10 OR k = 2 AND count(*) > 1 OR k = m",
        "SELECT k, m, sum(x) FROM a GROUP BY k, m HAVING k = 1 OR sum(x) > 10",
        "SELECT k, sum(x) FROM a GROUP BY k HAVING k IS NULL",
        "SELECT k + m, sum(x) FROM a GROUP BY k + m HAVING k + m > 5",
        "SELECT s, count(*) FROM a GROUP BY s HAVING s LIKE '%o%' AND count(*) > 0",
        "SELECT k, m, count(*) FROM a GROUP BY ROLLUP (k, m) HAVING k = 2",
        "SELECT k, m, count(*) FROM a GROUP BY ROLLUP (k, m) HAVING m = 2 OR m IS NULL",
        "SELECT k, m, count(*) FROM a GROUP BY GROUPING SETS ((k, m), (k)) HAVING k > 4 AND (m > 1 OR count(*) > 2)",
        "SELECT count(*), max(x) FROM a HAVING count(*) > 5",
        "SELECT a.k, b.m, count(*) FROM a JOIN b ON a.k = b.k GROUP BY a.k, b.m HAVING a.k > 2 AND b.m = 1",
        "SELECT a.k, b.m, count(*) FROM a LEFT JOIN b ON a.k = b.k GROUP BY a.k, b.m HAVING b.m IS NULL",
        "SELECT a.k, b.m, count(*) FROM a LEFT JOIN b ON a.k = b.k GROUP BY a.k, b.m HAVING b.m = 2",
        "SELECT id, k, row_number() OVER (PARTITION BY k ORDER BY id) AS n FROM a QUALIFY k > 3 AND n = 1",
        "SELECT id, k, row_number() OVER (PARTITION BY k ORDER BY id) AS n FROM a QUALIFY k = 3 AND n = 1 OR k = 5",
        "SELECT id, k, row_number() OVER (PARTITION BY k ORDER BY id) AS n FROM a QUALIFY id > 3",
        "SELECT k, count(*) AS n FROM (SELECT k, m, count(*) AS c FROM a GROUP BY k, m) AS t GROUP BY k HAVING k < 5 AND count(*) > 1",
        // Some functions of text need a table, and there's none after window functions.
        "SELECT count(*) FROM (SELECT s AS n, row_number() OVER (PARTITION BY k % 3 ORDER BY sum(x) DESC, k, s) AS r FROM a GROUP BY k, s) AS t WHERE r <= 5 AND upper(n) LIKE 'O%'",
        "SELECT count(*) FROM (SELECT s AS n, row_number() OVER (PARTITION BY k % 3 ORDER BY id) AS r FROM a) AS t WHERE r <= 5 AND replace(n, 'o', 'x') || r LIKE 'x%'",
        "SELECT count(*) FROM (SELECT s AS n, row_number() OVER (PARTITION BY s ORDER BY id) AS r FROM a) AS t WHERE r <= 5 AND upper(n) LIKE 'O%'",
    ]);
    // Putting texts together can fail, so these can't be checked before. If the queries aren't merged, there's no table anymore after the window functions.
    compare_fixed_without_each("made-keys", &[
        "SELECT s, row_number() OVER (PARTITION BY concat(s, ' ', length(s)) ORDER BY id) FROM (SELECT id, s FROM a) AS t QUALIFY concat(s, ' ', length(s)) LIKE '%o%'",
        "SELECT s, row_number() OVER (PARTITION BY concat(s, ' ', length(s)) ORDER BY id) FROM (SELECT id, s FROM a) AS t QUALIFY concat(s, ' ', length(s)) IN ('one 3', 'x 1')",
    ]);
}

/// Whatever has to be the same in both tables is a key, however it's written. Otherwise, all pairs would have to be compared.
#[test]
fn keys_that_are_calculated() {
    let same = [
        "coalesce(a.s, '') = coalesce(b.s, '')",
        "coalesce(substring(a.s, 1, 3), '') = coalesce(substring(b.s, 1, 3), '')",
        "coalesce(upper(a.s), 'one') = coalesce(upper(b.s), 'one')",
        "coalesce(a.s, 'one') = b.s",
        "coalesce(a.s, 'one') = coalesce(b.s, 'two')",
        "CASE WHEN a.k > 3 THEN a.s ELSE 'x' END = CASE WHEN b.k > 3 THEN b.s ELSE 'x' END",
        "CASE WHEN a.k > 3 THEN 'x' ELSE a.s END = CASE WHEN b.k > 3 THEN b.s WHEN b.m > 2 THEN 'x' ELSE 'one' END",
        "coalesce(a.k, -1) = coalesce(b.k, -1)",
    ];
    let around = ["SELECT a.id, b.id FROM a JOIN b ON SAME", "SELECT a.id, b.id FROM a LEFT JOIN b ON SAME AND a.x < b.x", "SELECT a.id FROM a WHERE NOT EXISTS (SELECT * FROM b WHERE SAME)"];
    let queries: Vec<String> = same.iter().flat_map(|same| around.iter().map(move |around| around.replace("SAME", same))).collect();
    compare_fixed("calculated", &queries.iter().map(|query| &query[..]).collect::<Vec<_>>());
}

/// Rows can be grouped before they are looked up in the first of several tables, where only the last one has what's needed.
#[test]
fn groups_by_tables_far_away() {
    let from = ["FROM a JOIN b ON a.k = b.k JOIN c ON b.m = c.k JOIN d ON c.m = d.id", "FROM a JOIN b ON a.id = b.id JOIN c ON b.id = c.id JOIN d ON c.k = d.id", "FROM a LEFT JOIN b ON a.k = b.id LEFT JOIN c ON b.m = c.id LEFT JOIN d ON c.k = d.id"];
    let select = ["SELECT d.s, d.day, sum(a.x), count(*)", "SELECT d.id, d.s, max(a.y), count(a.m)", "SELECT d.m, b.m, sum(a.money), min(a.day), avg(a.x)", "SELECT c.s, sum(a.x) + count(*), sum(b.x)"];
    let queries: Vec<String> = from.iter().flat_map(|from| select.iter().map(move |select| (from, select))).map(|(from, select)| {
        let keys = select.trim_start_matches("SELECT ").split(", ").filter(|output| !output.contains('(')).collect::<Vec<_>>().join(", ");
        format!("{select} {from} GROUP BY {keys}")
    }).collect();
    compare_fixed("far-away", &queries.iter().map(|query| &query[..]).collect::<Vec<_>>());
}

/// Some of these divide by zero for a row that another condition removes, or that has no match. That's no reason to fail, wherever conditions are checked.
#[test]
fn conditions_that_can_fail_wait_for_the_others() {
    let with = "WITH v (k, x) AS (VALUES (0, 1), (1, 2), (1, 3), (2, 4), (2, 5), (3, 6))";
    let queries = [
        "SELECT * FROM (SELECT k, count(*) AS n FROM v GROUP BY k) AS t WHERE n > 1 AND 10 // k > 3",
        "SELECT k, count(*) FROM v GROUP BY k HAVING count(*) > 1 AND 10 // k > 3",
        "SELECT k, x, count(*) FROM v GROUP BY ROLLUP (k, x) HAVING count(*) > 1 AND 10 // k > 3",
        "SELECT * FROM (SELECT k, x, count(*) OVER (PARTITION BY k) AS n FROM v) AS t WHERE n > 1 AND 10 // k > 3",
        "SELECT k, x FROM v QUALIFY count(*) OVER (PARTITION BY k) > 1 AND 10 // k > 3",
        "SELECT * FROM (SELECT k, x FROM v UNION ALL SELECT k, count(*) FROM v GROUP BY k) AS t WHERE x > 1 AND 10 // k > 3",
        ", g AS (SELECT k, count(*) AS n FROM v GROUP BY k) SELECT * FROM g WHERE n > 1 AND 10 // k > 3 UNION ALL SELECT * FROM g WHERE n > 1 AND k < 3",
        ", g AS (SELECT k, count(*) AS n FROM v GROUP BY k) SELECT p.k, q.n FROM g AS p JOIN g AS q ON p.k = q.k AND q.n > 1 WHERE 10 // p.k > 3 AND p.n < 5",
        ", g AS (SELECT p.k, q.x FROM v AS p JOIN v AS q ON p.k = q.k) SELECT g.x, w.x FROM g JOIN v AS w ON w.x = g.k + 1 WHERE 10 // (g.k - 3) < 0 AND g.x < 6",
        "SELECT * FROM (SELECT DISTINCT k FROM v) AS t WHERE k IN (SELECT k FROM v WHERE x > 1) AND 10 // k > 3",
        // The first joins run on their own.
        "SELECT p.x, t.n FROM v AS p JOIN v AS q ON p.k = q.k JOIN (SELECT k, count(*) AS n FROM v GROUP BY k HAVING count(*) > 1) AS t ON t.k = p.k WHERE 10 // p.k > 3",
        "SELECT p.x, r.x FROM v AS p JOIN v AS q ON p.k = q.k JOIN v AS r ON r.x < p.x WHERE p.x || '-' || q.x LIKE '%-%' AND 10 // p.k > 3",
    ];
    // DuckDB fails for some of them.
    let without_errors = |sql: &str| ["k", "p.k", "(g.k - 3)"].iter().fold(sql.to_string(), |sql, by| sql.replace(&format!("10 // {by} "), &format!("TRY(10 // {by}) ")));
    let queries = queries.map(|query| format!("{with}{}{query}", if query.starts_with(',') { "" } else { " " })).map(|query| (without_errors(&query), query));
    compare_rewritten("fallible", &queries.iter().map(|(other, query)| (&query[..], &other[..])).collect::<Vec<_>>());
}

/// Subqueries from `WITH` that join tables are joined with others directly, or run once.
#[test]
fn joins_within_subqueries() {
    let with = [
        "WITH t AS (SELECT a.id, a.k, b.m, b.x + 1 AS x, 7 AS seven, coalesce(b.s, 'none') AS s FROM a JOIN b ON a.k = b.k WHERE b.x > 3)",
        "WITH t AS (SELECT a.id, a.k, b.m, b.x + 1 AS x, 7 AS seven, coalesce(b.s, 'none') AS s FROM a LEFT JOIN b ON a.k = b.k AND b.x > 3)",
        "WITH t AS (SELECT a.id, a.k, b.m, b.x + 1 AS x, 7 AS seven, coalesce(b.s, 'none') AS s FROM a FULL JOIN b ON a.k = b.k AND b.x > 3)",
        "WITH t AS (SELECT a.id, a.k, a.m, a.x, 7 AS seven, s FROM a WHERE EXISTS (SELECT * FROM b WHERE b.k = a.k) AND a.x < (SELECT max(x) FROM d WHERE d.k = a.k))",
        "WITH u AS (SELECT a.id, a.k, b.m FROM a, b WHERE a.k = b.k), t AS (SELECT u.id, u.k, u.m, c.x, 7 AS seven, c.s FROM u JOIN c ON c.m = u.m)",
    ];
    let around = [
        "SELECT t.id, t.x, t.s, c.id FROM t JOIN c ON t.m = c.m",
        "SELECT c.id, t.id, t.x, t.seven, t.s FROM c LEFT JOIN t ON t.m = c.m AND t.k = c.k",
        "SELECT c.id, t.id, t.x, t.seven, t.s FROM c LEFT JOIN t ON t.m = c.m WHERE t.seven IS NULL OR t.s = 'none'",
        "SELECT c.id, t.id, t.x, t.seven, t.s FROM t LEFT JOIN c ON t.m = c.m",
        "SELECT c.id, t.id, t.x, t.seven, t.s FROM c FULL JOIN t ON t.m = c.m AND t.k = c.k",
        "SELECT c.id FROM c WHERE EXISTS (SELECT * FROM t WHERE t.k = c.k AND t.x > c.x)",
        "SELECT c.id FROM c WHERE c.k NOT IN (SELECT k FROM t WHERE k IS NOT NULL)",
        "SELECT c.id, c.k IN (SELECT m FROM t) FROM c",
        "SELECT c.id, (SELECT count(*) FROM t WHERE t.k = c.k) FROM c",
        // Used twice: once, or for each.
        "SELECT p.id, count(*), max(q.x) FROM t AS p JOIN t AS q ON p.id = q.id AND p.m = q.m GROUP BY p.id",
        "SELECT c.id, count(*), sum(p.id), max(p.s), sum(q.seven) FROM t AS p JOIN c ON c.k = p.k JOIN t AS q ON q.k = c.k WHERE c.x > 20 GROUP BY c.id",
        "SELECT c.id, count(*), sum(p.id), max(p.s), sum(q.seven) FROM c LEFT JOIN t AS p ON c.k = p.k LEFT JOIN t AS q ON q.k = c.k WHERE c.x > 20 GROUP BY c.id",
        "SELECT k, x FROM t WHERE k = 2 UNION ALL SELECT k, x FROM t WHERE m = 1",
        "SELECT k, x FROM t WHERE x > (SELECT avg(x) FROM t WHERE k > 2) AND k > 1",
    ];
    let queries: Vec<String> = with.iter().flat_map(|with| around.iter().map(move |around| format!("{with} {around}"))).collect();
    compare_fixed("joined", &queries.iter().map(|query| &query[..]).collect::<Vec<_>>());
}

/// Joins with a table that has no rows, within others that still have some.
#[test]
fn joins_with_nothing() {
    let nothing = ["(SELECT * FROM b WHERE false)", "(SELECT * FROM b WHERE x < -1000000)"];
    let joins = [
        "SELECT c.k, c.m FROM c WHERE EXISTS (SELECT * FROM NOTHING AS n WHERE n.k = c.k)",
        "SELECT c.k, c.m FROM c WHERE NOT EXISTS (SELECT * FROM NOTHING AS n WHERE n.k = c.k)",
        "SELECT c.k, n.m FROM c JOIN NOTHING AS n ON n.k = c.k",
        "SELECT c.k, n.m FROM c LEFT JOIN NOTHING AS n ON n.k = c.k",
        "SELECT c.k, c.m FROM NOTHING AS n LEFT JOIN c ON n.k = c.k",
        "SELECT c.k, coalesce(n.m, c.m) AS m FROM c FULL JOIN NOTHING AS n ON n.k = c.k",
        "SELECT c.k, coalesce(n.m, c.m) AS m FROM NOTHING AS n FULL JOIN c ON n.k = c.k",
        "SELECT c.k, d.m FROM c LEFT JOIN d ON d.k = c.k AND d.x < -1000000",
        "SELECT c.k, d.m FROM c FULL JOIN d ON d.k = c.k AND d.x < -1000000",
    ];
    let around = [
        "SELECT a.id, t.k, t.m FROM a LEFT JOIN (JOINED) AS t ON t.k = a.k",
        "SELECT a.id, t.k, t.m FROM (JOINED) AS t LEFT JOIN a ON t.k = a.k",
        "SELECT a.id, t.k, t.m FROM a FULL JOIN (JOINED) AS t ON t.k = a.k",
        "SELECT a.id FROM a WHERE NOT EXISTS (SELECT * FROM (JOINED) AS t WHERE t.k = a.k)",
        "SELECT a.id, (SELECT count(t.m) FROM (JOINED) AS t WHERE t.k = a.k) FROM a",
    ];
    let queries = joins.iter().flat_map(|join| around.iter().map(move |around| around.replace("JOINED", join)));
    let queries: Vec<String> = queries.enumerate().map(|(i, query)| query.replace("NOTHING", nothing[i % 2])).collect();
    compare_fixed("nothing", &queries.iter().map(|query| &query[..]).collect::<Vec<_>>());
}

/// Where it makes no difference how often a row comes, joins only look for a match, or aren't needed at all.
#[test]
fn duplicates_that_do_not_matter() {
    let from = [
        "FROM a JOIN b ON a.k = b.k",
        "FROM a JOIN b ON a.k = b.k AND a.x < b.x",
        "FROM a JOIN b ON a.k = b.k AND b.x > 5 JOIN c ON c.m = b.m",
        "FROM a JOIN b ON a.k = b.k JOIN c ON c.k = b.k AND c.m = a.m",
        "FROM a JOIN b ON a.k = b.k JOIN c ON c.m = a.m AND c.x > b.x",
        "FROM a JOIN b ON a.s = b.s JOIN c ON b.s = c.s JOIN d ON d.id = a.id",
        "FROM a, b",
        "FROM a, b WHERE a.x > b.x",
        "FROM a LEFT JOIN b ON a.k = b.k",
        "FROM a LEFT JOIN b ON a.k = b.k AND b.x > a.x LEFT JOIN c ON c.k = b.m",
        "FROM a LEFT JOIN b ON a.k = b.k WHERE b.x IS NULL OR b.x > 3",
        "FROM b JOIN c ON b.k = c.k RIGHT JOIN a ON a.k = c.k",
        "FROM b FULL JOIN a ON a.k = b.k",
        "FROM a JOIN (SELECT k, m FROM b UNION ALL SELECT m, k FROM c) AS u ON u.k = a.k",
        "FROM a JOIN b ON a.k = b.k WHERE EXISTS (SELECT * FROM c JOIN d ON c.k = d.k AND c.x <> d.x WHERE c.m = b.m)",
        "FROM a WHERE a.k IN (SELECT b.k FROM b JOIN c ON b.m = c.m)",
        "FROM a WHERE a.k NOT IN (SELECT b.k FROM b JOIN c ON b.m = c.m WHERE b.k IS NOT NULL)",
    ];
    let select = [
        "SELECT DISTINCT a.k, a.s",
        "SELECT min(a.x), max(a.s), count(DISTINCT a.m)",
        "SELECT a.k, max(a.x), sum(DISTINCT a.m)",
        // Here, it does matter.
        "SELECT a.k, max(a.x), count(*)",
        "SELECT a.k, a.x",
    ];
    let query = |select: &str, from: &str| format!("{select} {from}{}", if select.starts_with("SELECT a.k, max") { " GROUP BY a.k" } else { "" });
    let mut queries: Vec<String> = from.iter().flat_map(|from| select.iter().map(move |select| query(select, from))).collect();
    let others = [
        // Nothing is needed of the left side, but its rows are there without a match as well.
        "SELECT DISTINCT b.m FROM a LEFT JOIN b ON a.k = b.k",
        "SELECT max(b.x), count(DISTINCT b.m), min(b.s) FROM a LEFT JOIN b ON a.k = b.k AND b.x > a.x",
        "SELECT DISTINCT c.x FROM a JOIN b ON a.k = b.k LEFT JOIN c ON c.m = a.m",
        "SELECT DISTINCT c.x FROM a JOIN b ON a.k = b.k LEFT JOIN c ON c.m = b.m AND c.k = a.k",
        "SELECT DISTINCT a.m FROM b FULL JOIN a ON a.k = b.k",
        // Without a key, not even that is needed of it.
        "SELECT DISTINCT b.m FROM a LEFT JOIN b ON true",
        "SELECT max(b.x), min(b.s) FROM a LEFT JOIN b ON b.x > 1000000",
        "SELECT max(c.x) FROM a JOIN b ON a.k = b.k LEFT JOIN c ON c.x > 5",
        "SELECT count(DISTINCT a.m) FROM b RIGHT JOIN a ON true",
        "SELECT max(b.x), max(b.s) FROM a LEFT JOIN b ON b.x > 5 WHERE EXISTS (SELECT * FROM c WHERE c.x > 5)",
        "SELECT DISTINCT b.m FROM a LEFT JOIN b ON true WHERE a.k NOT IN (SELECT k FROM c WHERE k IS NOT NULL)",
        "SELECT DISTINCT b.m, EXISTS (SELECT * FROM c WHERE c.k = a.k) FROM a LEFT JOIN b ON true",
        "SELECT k, (SELECT max(n) FROM (SELECT max(b.x) + max(a.x) AS n FROM b) AS t) FROM a GROUP BY k",
        "SELECT a.id FROM a LEFT JOIN (SELECT k, sum(x) AS n FROM b GROUP BY k) AS t ON t.k = a.k",
        "SELECT a.id FROM a LEFT JOIN (SELECT k, m, sum(x) AS n FROM b GROUP BY k, m) AS t ON t.k = a.k",
        "SELECT a.id FROM a LEFT JOIN (SELECT k, m, sum(x) AS n FROM b GROUP BY k, m) AS t ON t.k = a.k AND t.m = a.m AND t.n > 5",
        "SELECT a.id FROM a LEFT JOIN (SELECT DISTINCT k + 1 AS k FROM b) AS t ON t.k = a.k",
        "SELECT a.id FROM a LEFT JOIN (SELECT k, row_number() OVER (ORDER BY k) AS n FROM b GROUP BY k) AS t ON t.k = a.k",
        "SELECT count(*) FROM (SELECT a.id, (SELECT max(x) FROM b WHERE b.k = a.k) AS most, a.k IN (SELECT k FROM c) AS is_in FROM a) AS t",
        "SELECT DISTINCT k, n FROM (SELECT k, count(*) AS n FROM a GROUP BY k) AS t",
        "SELECT DISTINCT n FROM (SELECT k, count(*) AS n FROM a GROUP BY k) AS t",
        "SELECT DISTINCT k, m FROM (SELECT DISTINCT k, m, s FROM a) AS t",
        "SELECT DISTINCT k, m, s FROM (SELECT DISTINCT k, m, s FROM a) AS t WHERE k > 2",
        "SELECT k, m FROM a UNION (SELECT DISTINCT k, m FROM b)",
        "SELECT k FROM (SELECT DISTINCT k FROM a) AS t UNION ALL SELECT k FROM (SELECT DISTINCT k FROM b) AS u",
        "WITH t AS (SELECT a.k, b.m FROM a JOIN b ON a.k = b.k) SELECT DISTINCT k FROM t UNION ALL SELECT max(m) FROM t",
        "WITH t AS (SELECT a.k, b.m FROM a JOIN b ON a.k = b.k) SELECT DISTINCT k FROM t UNION ALL SELECT count(m) FROM t",
        "SELECT a.k FROM a JOIN b ON a.k = b.k INTERSECT SELECT c.k FROM c JOIN b ON b.k = c.k",
        "SELECT a.k FROM a JOIN b ON a.k = b.k EXCEPT ALL SELECT c.k FROM c JOIN b ON b.k = c.k",
        "SELECT DISTINCT 7 FROM a JOIN b ON a.k = b.k",
        "SELECT max(t.x) FROM (SELECT a.x FROM a JOIN b ON a.k = b.k ORDER BY a.x, a.id LIMIT 3) AS t",
    ];
    queries.extend(others.map(String::from));
    compare_fixed("duplicates", &queries.iter().map(|query| &query[..]).collect::<Vec<_>>());
}

// ---- Random queries ----

/// All results have these columns: three numbers, a text, and a constant that says where they are from.
const COLUMNS: [&str; 5] = ["k", "m", "n", "s", "kind"];

/// Something about a result, whose columns start with `of`.
fn condition(of: &str, random: &mut Random, depth: usize) -> String {
    if depth > 0 && random.below(3) == 0 {
        let word = random.pick(&["AND", "OR", "OR"]);
        return format!("({} {word} {})", condition(of, random, depth - 1), condition(of, random, depth - 1));
    }
    let number = random.below(9);
    match random.below(12) {
        // It can fail, as far as anybody knows, so it has to wait for others.
        10 => format!("{of}k * {of}m {} {number}", random.pick(&["=", "<>", "<"])),
        11 => format!("{of}n * {of}k <> {number}"),
        0 | 1 => format!("{of}k = {number}"),
        2 => format!("{of}k BETWEEN {} AND {number}", number / 2),
        3 => format!("{of}m {} {}", random.pick(&["<", ">=", "<>", "="]), number / 2),
        4 | 5 => format!("{of}n {} {}", random.pick(&["<", ">"]), number * 2),
        6 => format!("{of}s {}", random.pick(&["= 'x'", "LIKE 'a longer%'", "IS NULL", "<> 'one'"])),
        7 | 8 => format!("{of}kind {}", random.pick(&["= 'a'", "<> 'a'", "IN ('a', 'c')", "= 'b'"])),
        _ => format!("{of}{} IS {}NULL", random.pick(&["k", "m", "n"]), random.pick(&["", "NOT "])),
    }
}

fn filter(of: &str, random: &mut Random) -> String {
    if random.below(4) == 0 { "true".into() } else { condition(of, random, 2) }
}

/// The body of a subquery in `WITH`, which can read the ones before it.
fn result(before: usize, random: &mut Random, tables: &[&str]) -> String {
    let [t, u] = [random.pick(tables), random.pick(tables)].map(|table| table.to_string());
    let kind = random.pick(&["a", "b", "c"]).to_string();
    let number = random.below(5);
    match random.below(if before > 0 { 14 } else { 10 }) {
        0 | 1 => format!("SELECT k, m, {} AS n, max(s) AS s, '{kind}' AS kind FROM {t} GROUP BY k, m", random.pick(&["sum(x)", "count(*)", "min(y)", "count(DISTINCT x)"])),
        2 => format!("SELECT k, max(m) AS m, sum(x) AS n, s, '{kind}' AS kind FROM {t} GROUP BY k, s HAVING k > {number} OR count(*) > 2"),
        3 => format!("SELECT k, m, row_number() OVER (PARTITION BY k ORDER BY id) AS n, s, '{kind}' AS kind FROM {t}"),
        4 => format!("SELECT k, m, sum(x) AS n, max(s) AS s, '{kind}' AS kind FROM {t} GROUP BY ROLLUP (k, m)"),
        5 | 6 => {
            let join = random.pick(&["JOIN", "JOIN", "LEFT JOIN", "FULL JOIN"]);
            format!("SELECT p.k, q.m, p.x AS n, coalesce(q.s, 'none') AS s, '{kind}' AS kind FROM {t} AS p {join} {u} AS q ON p.k = q.k AND p.m = q.m WHERE p.x > {number}")
        }
        7 => format!("SELECT k, m, x AS n, s, 'a' AS kind FROM {t} UNION ALL SELECT m, k, count(*), max(s), 'b' FROM {u} GROUP BY k, m UNION ALL SELECT k, k, x, s, 'c' FROM {u} WHERE x > {number}"),
        8 => format!("SELECT DISTINCT k, m, m + 1 AS n, s, '{kind}' AS kind FROM {t}"),
        9 => format!("SELECT k, m, x AS n, s, '{kind}' AS kind FROM {t} ORDER BY id LIMIT {}", random.pick(&[0, 1, 1, 10, 30])),
        rest => {
            let other = format!("t{}", random.below(before));
            match rest {
                10 => format!("SELECT k, m, n + 1 AS n, s, kind FROM {other} WHERE {}", filter("", random)),
                13 => format!("SELECT DISTINCT k, m, n, s, kind FROM {other} WHERE {}", filter("", random)),
                11 => format!("SELECT k, max(m) AS m, count(n) AS n, min(s) AS s, kind FROM {other} GROUP BY k, kind"),
                _ => format!("SELECT k, m, n, s, kind FROM {other} {} SELECT k, m, x, s, '{kind}' FROM {t}", random.pick(&["UNION", "EXCEPT", "INTERSECT", "UNION ALL"])),
            }
        }
    }
}

/// Several results, and a query that reads them in several places. Each of these needs other columns and other rows.
fn readers(random: &mut Random, tables: &[&str]) -> String {
    let count = 1 + random.below(3);
    let with: Vec<String> = (0..count).map(|number| format!("t{number} (k, m, n, s, kind) AS ({})", result(number, random, tables))).collect();
    let read = |random: &mut Random| format!("t{}", random.below(count));
    let one = |random: &mut Random, of: &str| format!("{of}{}", random.pick(&COLUMNS[..3]));
    let main = match random.below(6) {
        0 => (0..2 + random.below(3)).map(|_| format!("SELECT {}, {} FROM {} WHERE {}", one(random, ""), one(random, ""), read(random), filter("", random))).collect::<Vec<_>>().join(" UNION ALL "),
        1 | 2 => {
            let join = random.pick(&["JOIN", "JOIN", "LEFT JOIN", "FULL JOIN"]);
            let list = random.pick(&["p.k, count(*), sum(q.n)", "p.k, max(q.s), min(p.n)", "p.k, count(q.m), max(p.kind)", "p.k, count(DISTINCT q.kind), max(q.m)"]);
            format!("SELECT {list} FROM {} AS p {join} {} AS q ON p.k = q.k AND p.m = q.m AND {} WHERE {} AND {} GROUP BY p.k", read(random), read(random), condition("q.", random, 0), filter("p.", random), filter("q.", random))
        }
        3 => format!("SELECT DISTINCT {}, p.kind FROM {} AS p JOIN {} AS q ON p.k = q.k JOIN {} AS r ON r.k = {}.k WHERE {} AND {}", one(random, "p."), read(random), read(random), random.pick(tables), random.pick(&["p", "q"]), filter("q.", random), filter("p.", random)),
        4 => format!("SELECT k, n FROM {} WHERE {} AND n >= (SELECT {}(n) FROM {} WHERE {})", read(random), filter("", random), random.pick(&["min", "max", "avg"]), read(random), filter("", random)),
        _ => format!("SELECT p.k, p.n, (SELECT count(*) FROM {} AS q WHERE q.k = p.k AND {}) FROM {} AS p WHERE {} AND {} (SELECT * FROM {} AS r WHERE r.m = p.m AND {})", read(random), filter("q.", random), read(random), filter("p.", random), random.pick(&["EXISTS", "NOT EXISTS"]), read(random), filter("r.", random)),
    };
    format!("WITH {} {main}", with.join(", "))
}

#[test]
fn random_readers() {
    compare_without_each("readers", readers);
}

/// Functions of text over the rows of a table, of groups, of window functions and of other results, wherever a query can have an expression. Some of them make
/// new texts or have kernels of their own, which isn't possible everywhere.
fn functions_of_results(random: &mut Random, tables: &[&str]) -> String {
    let table = *random.pick(tables);
    let function = |of: &str, random: &mut Random| match random.below(16) {
        0 | 1 => format!("upper({of})"),
        2 => format!("lower({of})"),
        3 => format!("replace({of}, 'o', '00')"),
        4 => format!("regexp_replace({of}, '[aeiou]+', '_', 'g')"),
        5 => format!("regexp_extract({of}, '[a-z]+ ([a-z]+)', 1)"),
        6 => format!("({of} || '-' || {of})"),
        7 => format!("substring({of}, 2, 4)"),
        8 => format!("reverse({of})"),
        9 => format!("lpad({of}, 5, '*')"),
        10 => format!("('[1, \"' || {of} || '\"]')::JSON->>1"),
        11 => format!("trim({of}, 'ox')"),
        12 => format!("upper(substring({of}, 1, 3))"),
        13 => format!("concat({of}, ' ', length({of}))"),
        14 => format!("CASE WHEN {of} > 'o' THEN upper({of}) ELSE 'less' END"),
        _ => of.to_string(),
    };
    let condition = |texts: &[&str], number: &str, random: &mut Random| {
        let text = function(random.pick(texts), random);
        match random.below(9) {
            0 | 1 => format!("{number} <= 3"),
            2 => format!("{text} LIKE '%O%'"),
            3 => format!("{text} <> 'x'"),
            4 => format!("length({text}) > 3"),
            5 => format!("{text} IN ('ONE', 'one', 'x', '', '00ne')"),
            6 => format!("({number} > 5 OR {text} > 'b')"),
            7 => format!("{text} = {}", function(random.pick(texts), random)),
            _ => format!("{text} IS NOT NULL"),
        }
    };
    let conditions = |word: &str, texts: &[&str], number: &str, random: &mut Random| {
        let all: Vec<String> = (0..random.below(4)).map(|_| condition(texts, number, random)).collect();
        if all.is_empty() { String::new() } else { format!(" {word} {}", all.join(" AND ")) }
    };
    let of = function("s", random);
    let partition = random.pick(&["", "PARTITION BY k ", "PARTITION BY s ", "PARTITION BY k % 3 "]);
    let filter = conditions("WHERE", &["s"], "x", random);
    let inner = match random.below(8) {
        0 | 1 => format!("SELECT k, s AS t, sum(x) AS n, max({of}) AS u FROM {table}{filter} GROUP BY k, s{}", conditions("HAVING", &["s", "max(s)"], "count(*)", random)),
        2 => format!("SELECT k, {of} AS t, x AS n, s AS u FROM {table}{filter}"),
        3 => format!("SELECT k, s AS t, row_number() OVER ({partition}ORDER BY id) AS n, max({of}) OVER (PARTITION BY k) AS u FROM {table}{filter}"),
        4 | 5 => format!("SELECT k, s AS t, rank() OVER ({partition}ORDER BY count(*) DESC, s) AS n, max({of}) AS u FROM {table}{filter} GROUP BY k, s{}", conditions("QUALIFY", &["s", "max(s)"], "count(*)", random)),
        6 => format!("SELECT DISTINCT k, s AS t, m AS n, {of} AS u FROM {table} UNION ALL SELECT m, {of}, x, 'both' FROM {}", random.pick(tables)),
        _ => format!("SELECT k, s AS t, id AS n, {of} AS u FROM {table} ORDER BY id LIMIT 30"),
    };
    let (first, second) = (function("t", random), function("u", random));
    let filter = conditions("WHERE", &["t", "u"], "n", random);
    match random.below(9) {
        0 => format!("SELECT count(*), max({first}), count(DISTINCT {second}) FROM ({inner}) AS q{filter}"),
        1 => format!("SELECT {first}, count(*), min({second}) FROM ({inner}) AS q{filter} GROUP BY 1{}", conditions("HAVING", &["max(u)"], "count(*)", random)),
        2 => format!("SELECT k, {first}, {second} FROM ({inner}) AS q{filter}"),
        3 => format!("SELECT k, n, t, u FROM ({inner}) AS q{filter} ORDER BY {first} DESC, {second}, k, n, t, u LIMIT 10"),
        4 => {
            let qualify = conditions("QUALIFY", &["t", "u"], "row_number() OVER (PARTITION BY k ORDER BY n, t, u)", random);
            // If only some of several equal rows stay, nobody knows which ones, but all of them have the same rank.
            let number = if qualify.contains("row_number") { "rank" } else { "row_number" };
            format!("SELECT t, u, {number}() OVER (PARTITION BY {first} ORDER BY k, n, t, u) FROM ({inner}) AS q{filter}{qualify}")
        }
        5 => format!("SELECT k, max({first}) FROM ({inner}) AS q{filter} GROUP BY k{}", conditions("HAVING", &["max(t)", "min(u)"], "count(*)", random)),
        6 => format!("WITH q AS ({inner}) SELECT p.k, count(*), max({}) FROM q AS p JOIN q ON {} = {} AND p.k = q.k WHERE p.n < 9 GROUP BY p.k", function("q.u", random), function("p.t", random), function("q.t", random)),
        7 => format!("WITH q AS ({inner}) SELECT {first}, n FROM q{filter} UNION ALL SELECT {second}, k FROM q WHERE n <= 2"),
        _ => format!("SELECT {first} AS a, {second} AS b FROM ({inner}) AS q{filter} GROUP BY a, b"),
    }
}

#[test]
fn random_functions_of_results() {
    compare_without_each("functions", functions_of_results);
}
