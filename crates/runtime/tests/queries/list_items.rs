//! Single values of lists in Parquet files, such as `a[2]`, `m['a']` and `items[1].price`, and lambdas that read several lists next to each other.

use crate::common::*;
use std::path::Path;

/// `a`, `b`, `t` and `u` have different lengths, `u` has too many different texts for a dictionary, `long` goes over several pages, and `p` is a place, also one that doesn't exist.
const TABLE: &str = "SELECT i AS id,
    CASE WHEN i % 13 > 0 THEN list_transform(range(i % 6), lambda x: CASE WHEN (i + x) % 5 > 0 THEN i * 7 % 50 + x END)::INTEGER[] END AS a,
    CASE WHEN i % 17 > 0 THEN list_transform(range(i % 4), lambda x: CASE WHEN (i + x) % 7 > 0 THEN i * 100 + x END) END AS b,
    CASE WHEN i % 11 > 0 THEN list_transform(range((i + 2) % 5), lambda x: CASE WHEN (i + x) % 4 > 0 THEN 'text ' || (i + x) % 9 END) END AS t,
    list_transform(range(i % 3 + 1), lambda x: 'only once, ' || i || ' and ' || x) AS u,
    list_transform(range(i % 3), lambda x: CASE WHEN (i + x) % 6 = 0 THEN 'nan'::DOUBLE WHEN (i + x) % 5 > 0 THEN i / 4 END) AS d,
    list_transform(range(i % 2 + 1), lambda x: (i + x) % 3 = 0) AS f,
    CASE WHEN i % 200 = 7 THEN list_transform(range(3000 + i), lambda x: CASE WHEN x % 1000 <> 5 THEN x * 3 END) WHEN i % 5 > 0 THEN [i, NULL] END AS long,
    CASE WHEN i % 300 = 9 THEN list_transform(range(5000 + i), lambda x: 'long ' || x) WHEN i % 7 > 0 THEN ['short'] END AS words,
    CASE WHEN i % 9 > 0 THEN list_transform(range(i % 5), lambda x: CASE WHEN (i + x) % 8 > 0 THEN {'price': i % 40 + x / 4, 'name': CASE WHEN x < 3 THEN 'name ' || (i + x) % 10 END, 'count': x, 'tags': ['t' || x, NULL]} END) END AS items,
    CASE WHEN i % 10 > 0 THEN i % 9 - 4 END AS p
    FROM range(2500) r(i)";

const QUERIES: &[&str] = &[
    // One value, several ones, and what else is asked about the same list.
    "SELECT id, a[1] FROM t",
    "SELECT id, a[2], a[-1], a[-2], a[0], a[100], a[-100] FROM t",
    "SELECT id, a[1], len(a), list_contains(a, 7), a[3], list_position(a, 8) FROM t",
    "SELECT id, t[1], t[-1], t[2], t[0] FROM t",
    "SELECT id, t[1], u[1], u[2], u[-1], u[-3] FROM t",
    "SELECT id, t[1] || '!', upper(u[-1]), t[2] = 'text 3', length(u[2]) FROM t",
    "SELECT id, d[1], d[-1], f[1], f[2], f[-1] FROM t",
    "SELECT id, a[1], a FROM t",
    "SELECT id, t[-1], t FROM t",
    "SELECT id, a[1] IS NULL, t[2] IS NOT NULL, len(t) FROM t",
    // Lists over several pages.
    "SELECT id, long[1], long[-1], long[2500], long[-2500], long[6], len(long) FROM t",
    "SELECT id, words[1], words[-1], words[4000], words[-4000], len(words) FROM t",
    "SELECT id, long[p * 700], words[p * 1000], words[p] FROM t",
    "SELECT sum(long[3000]), max(words[-7]), count(long[p]), count(words[6000]) FROM t",
    // The place is a column, or calculated.
    "SELECT id, p, a[p], t[p], u[p], d[p], f[p] FROM t",
    "SELECT id, a[p], a[p + 1], a[id % 3], b[a[1]], t[len(a)] FROM t",
    "SELECT id, a[list_position(t, 'text 3')], b[list_position(a, 9)], t[list_position(t, 'text 4')] FROM t",
    "SELECT id, a[CASE WHEN p > 0 THEN p END], a[coalesce(p, 1)] FROM t",
    // With filters before and after them.
    "SELECT id, a[2], u[1] FROM t WHERE id % 7 = 3",
    "SELECT id, t[p], u[p] FROM t WHERE id % 7 = 3 AND p > 0",
    "SELECT id FROM t WHERE a[1] > 40",
    "SELECT id, u[-1], a[p] FROM t WHERE a[1] > 30 AND t[1] = 'text 5'",
    "SELECT id, u[1] FROM t WHERE a[p] = 12 OR t[p] LIKE '%7'",
    "SELECT id, long[2], words[1] FROM t WHERE id > 2400",
    "SELECT id, words[p] FROM t WHERE id = 9 OR id = 309",
    // Everything else that a value is good for.
    "SELECT a[1], count(*), min(u[1]), max(t[-1]) FROM t GROUP BY 1",
    "SELECT t[p], count(*), sum(a[p]) FROM t GROUP BY 1",
    "SELECT id, t[1], u[2] FROM t ORDER BY t[1], id LIMIT 30",
    "SELECT count(*), sum(x.id) FROM t x JOIN t y ON x.a[1] = y.id",
    "SELECT count(DISTINCT u[1]), count(DISTINCT a[-1]), max(d[1]), count(d[-1]) FROM t",
    "SELECT id, a[1] + b[2], coalesce(a[3], b[1], -1), CASE WHEN len(a) > 2 THEN a[3] ELSE b[1] END FROM t",
    // Lists of structs.
    "SELECT id, items[1].price, items[-1].name, items[2].count, items[p].price, items[p].name FROM t",
    "SELECT id, items[1] FROM t",
    "SELECT id, items[-2] FROM t WHERE items[1].price > 20",
    "SELECT id, items[2].tags, items[2].tags[1], len(items) FROM t",
    "SELECT items[1].name, sum(items[1].price), count(items[1]) FROM t GROUP BY 1",
    // Lambdas over several lists, or fields, of which some are shorter.
    "SELECT id, list_transform(a, lambda x, i: x + b[i]) FROM t",
    "SELECT id, list_transform(b, lambda x, i: x + a[i]), list_transform(a, lambda x, i: t[i] || x) FROM t",
    "SELECT id, list_transform(a, lambda x, i: b[i + 1]), list_transform(a, lambda x, i: b[-i]), list_transform(a, lambda x, i: b[p]) FROM t",
    "SELECT id, list_filter(a, lambda x, i: t[i] = 'text 3' OR b[i] > 5000) FROM t",
    "SELECT id, list_filter(t, lambda x, i: a[i] > 10 AND len(u[i]) > 3) FROM t WHERE id % 3 = 1",
    "SELECT id, list_transform(items, lambda x: x.price * x.count) FROM t",
    "SELECT id, list_transform(items, lambda x: x.name || ' costs ' || x.price) FROM t",
    "SELECT id, list_filter(items, lambda x: x.price > 10 AND x.count < 2) FROM t",
    "SELECT id, list_transform(list_filter(items, lambda x: x.name = 'name 3' OR x.count = 1), lambda x: x.price) FROM t",
    "SELECT sum(list_sum(list_transform(items, lambda x: x.price * x.count + length(x.name)))) FROM t",
    "SELECT id, len(list_filter(long, lambda x, i: x > 8000 AND words[i] IS NULL)) FROM t",
    "SELECT id, list_transform(long[:3], lambda x, i: words[i]) FROM t",
];

fn compare(engine: &runtime::Engine, sql: &str, expected: &[Row]) -> Result<(), String> {
    let compare = || if sql.contains("ORDER BY") { check(sql, engine.query(sql), expected) } else { check_any_order(sql, &engine.query(sql).unwrap_or_else(|error| panic!("{sql}: {error}")), expected) };
    let result = std::panic::catch_unwind(std::panic::AssertUnwindSafe(compare));
    result.map_err(|error| error.downcast_ref::<String>().cloned().unwrap_or_default().chars().take(700).collect())
}

/// In files of DuckDB and in our own, which have other pages.
#[test]
fn from_files() {
    let directory = Directory::new("list-items");
    let [path, copied] = ["t.parquet", "copied.parquet"].map(|name| directory.0.join(name));
    let setup = format!("COPY ({TABLE}) TO '{}' (FORMAT parquet, ROW_GROUP_SIZE 1100);\nCREATE VIEW t AS SELECT * FROM read_parquet('{0}');\n", path.display());
    let queries: Vec<String> = QUERIES.iter().map(|sql| sql.to_string()).collect();
    let expected = results(&setup, &queries);
    let with = |path: &Path| {
        let mut engine = engine();
        engine.add("t", engine.open(&[path]).unwrap());
        engine
    };
    let first = with(&path);
    first.query(&format!("COPY t TO '{}'", copied.display())).unwrap();
    let engines = [first, with(&copied)];
    let mut wrong = vec![];
    for (sql, expected) in queries.iter().zip(&expected) {
        let expected = expected.as_ref().unwrap_or_else(|error| panic!("{sql}: {error}"));
        wrong.extend(engines.iter().filter_map(|engine| compare(engine, sql, expected).err()));
    }
    assert!(wrong.is_empty(), "{} are wrong:\n{}", wrong.len(), wrong.join("\n"));
}
