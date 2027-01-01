//! Groups that the server makes for each range of pages, put together again, and compared with the ones that we make of all rows.

use crate::common::{Postgres, ask, open, settings};
use extension::{Comparison, Condition, Hints, Key, Partial, Zone};
use postgres::{
    Server,
    catalog::{Name, Relation},
    conditions::Filter,
    groups::Grouped,
    read::{PartReader, Value},
    scan::{CONNECTIONS, Plan, Scan, Snapshot},
    types::{Reading, readable},
};
use std::{collections::BTreeMap, sync::{Arc, LazyLock}};

static SERVER: LazyLock<Option<Postgres>> = LazyLock::new(|| Postgres::start("ssl = off", |_| {}));

struct Random(u64);

impl Random {
    fn below(&mut self, count: usize) -> usize {
        (random::next(&mut self.0) % count as u64) as usize
    }
}

#[derive(Clone, Debug, PartialEq, Eq, PartialOrd, Ord)]
enum Known {
    Null,
    Number(i128),
    Bytes(Vec<u8>),
}

/// The result of an aggregate.
#[derive(Clone, Debug, PartialEq)]
enum Total {
    Count(i64),
    Sum(Option<i128>),
    Best(Option<Known>),
}

/// All rows, where decimals with many digits are read as large ones.
async fn rows(snapshot: &Arc<Snapshot>, mut plan: Plan) -> Vec<Vec<Known>> {
    (0..plan.columns.len()).filter(|column| plan.columns[*column].reading.ty.can_be_large()).collect::<Vec<_>>().into_iter().for_each(|column| plan.make_large(column));
    let plan = Arc::new(plan);
    let (mut scan, mut reader) = (Scan::new(snapshot.clone(), plan.clone()), PartReader::new(plan.clone()));
    let mut rows = vec![];
    while let Some(part) = scan.next().await.unwrap_or_else(|error| panic!("{plan:?}: {error}")) {
        reader.start(part);
        while reader.next().unwrap() > 0 {
            let value = |column: usize, row: usize| match reader.value(column, row) {
                None => Known::Null,
                Some(Value::Number(number)) => Known::Number(number as i128),
                Some(Value::Bytes(bytes)) if plan.columns[column].reading.ty.is_large() => Known::Number(large(bytes)),
                Some(Value::Bytes(bytes)) => Known::Bytes(bytes.to_vec()),
            };
            rows.extend((0..reader.count()).map(|row| (0..plan.columns.len()).map(|column| value(column, row)).collect::<Vec<_>>()));
        }
    }
    rows
}

/// As `Type::LargeDecimal` says.
fn large(bytes: &[u8]) -> i128 {
    let number = bytes.iter().skip((bytes.len() > 12) as usize).fold(0, |number, byte| number << 8 | *byte as u128);
    if bytes.len() > 12 { (number ^ 1 << 127) as i128 } else { number as i128 - (1 << 95) }
}

fn sum(values: impl Iterator<Item = Known>) -> Option<i128> {
    values.filter_map(|value| if let Known::Number(number) = value { Some(number) } else { None }).reduce(|a, b| a + b)
}

fn best(values: impl Iterator<Item = Known>, is_min: bool) -> Option<Known> {
    let values = values.filter(|value| *value != Known::Null);
    if is_min { values.min() } else { values.max() }
}

/// The groups of rows, where an aggregate gets the rows of its group.
fn grouped(rows: &[Vec<Known>], keys: &[usize], totals: impl Fn(&[&Vec<Known>]) -> Vec<Total>) -> BTreeMap<Vec<Known>, Vec<Total>> {
    let mut groups: BTreeMap<Vec<Known>, Vec<&Vec<Known>>> = BTreeMap::new();
    if keys.is_empty() {
        groups.insert(vec![], vec![]);
    }
    for row in rows {
        groups.entry(keys.iter().map(|key| row[*key].clone()).collect()).or_default().push(row);
    }
    groups.into_iter().map(|(key, rows)| (key, totals(&rows))).collect()
}

/// Aggregates of rows, with the columns that they are about.
fn totals(rows: &[&Vec<Known>], wanted: &[Partial]) -> Vec<Total> {
    let of = |column: usize| rows.iter().map(move |row| row[column].clone());
    wanted.iter().map(|wanted| match *wanted {
        Partial::Rows => Total::Count(rows.len() as i64),
        Partial::Count(column) => Total::Count(of(column).filter(|value| *value != Known::Null).count() as i64),
        Partial::Sum(column) => Total::Sum(sum(of(column))),
        Partial::Min(column) => Total::Best(best(of(column), true)),
        Partial::Max(column) => Total::Best(best(of(column), false)),
    }).collect()
}

/// Out of what the server has made of each range. The partial results come after the keys.
fn merged(rows: &[Vec<Known>], keys: usize, wanted: &[Partial]) -> BTreeMap<Vec<Known>, Vec<Total>> {
    grouped(rows, &(0..keys).collect::<Vec<_>>(), |rows| {
        let of = |column: usize| rows.iter().map(move |row| row[column].clone());
        wanted.iter().zip(keys..).map(|(wanted, column)| match wanted {
            Partial::Rows | Partial::Count(_) => Total::Count(sum(of(column)).unwrap_or(0) as i64),
            Partial::Sum(_) => Total::Sum(sum(of(column))),
            Partial::Min(_) => Total::Best(best(of(column), true)),
            Partial::Max(_) => Total::Best(best(of(column), false)),
        }).collect()
    })
}

/// All columns of the groups.
fn plan(relation: &Relation, columns: &[(usize, Reading)], keys: &[usize], wanted: &[Partial], filter: Filter) -> Option<Plan> {
    let groups = Grouped::new(relation, columns, &keys.iter().copied().map(Key::from).collect::<Vec<_>>(), wanted)?;
    let mut plan = groups.plan(relation, &(0..keys.len() + wanted.len()).collect::<Vec<_>>(), filter);
    // Otherwise, some pages come as rows to see what's faster.
    plan.least_for_trial = u64::MAX;
    Some(plan)
}

async fn database(server: &Postgres, name: &str, sql: &[&str]) -> String {
    ask(&mut open(&server.url("trusted")).await, &format!("CREATE DATABASE {name}")).await.unwrap();
    let url = server.url("trusted").replace("/postgres", &format!("/{name}"));
    let mut connection = open(&url).await;
    for sql in sql {
        ask(&mut connection, sql).await.unwrap_or_else(|error| panic!("{sql}: {error}"));
    }
    url
}

async fn snapshot(url: &str, table: &str) -> (Arc<Snapshot>, Relation, Vec<(usize, Reading)>) {
    let server = Arc::new(Server::new(settings(url)).unwrap());
    let (snapshot, mut relations) = Snapshot::open(server, &[Name { schema: None, table: table.into() }], CONNECTIONS).await.unwrap();
    let relation = relations.remove(0);
    let columns = readable(&relation.columns, Zone::utc());
    (snapshot, relation, columns)
}

#[tokio::test(flavor = "multi_thread")]
async fn random_groups() {
    let Some(server) = &*SERVER else { return };
    let url = database(server, "groups", &[
        "CREATE COLLATION any_case (provider = icu, locale = 'und-u-ks-level2', deterministic = false)",
        "CREATE TYPE color AS ENUM ('red', 'green', 'Blue')",
        "CREATE TABLE t (id integer NOT NULL, small smallint, big bigint, yes boolean, day date, at timestamptz(3), hour time, price numeric(10, 2), huge numeric(30, 3), word text COLLATE \"en-US-x-icu\", same text COLLATE any_case,
            short varchar(5), fixed char(4), color color, key uuid, bytes bytea, body jsonb, plain json, age interval, ratio float8, open numeric, list integer[])",
        "INSERT INTO t SELECT n, n % 5 - 2, CASE WHEN n % 7 > 0 THEN (n % 3 - 1) * 9000000000000000000 END, CASE n % 3 WHEN 0 THEN true WHEN 1 THEN false END, '2024-01-01'::date + n % 4, '2024-01-01'::timestamptz + n % 3 * interval '1 second',
            '10:00'::time + n % 2 * interval '1 second', CASE WHEN n % 11 > 0 THEN n % 1000 / 4.0 END, n * 123456789012345.678, (ARRAY['a', 'B', 'c', 'A', 'b', NULL])[1 + n % 6], (ARRAY['x', 'X', 'y'])[1 + n % 3],
            (ARRAY['ab', 'AB', ''])[1 + n % 3], (ARRAY['ab', 'cd  '])[1 + n % 2], (ARRAY['red', 'green', 'Blue']::color[])[1 + n % 3], md5((n % 4)::text)::uuid, decode((ARRAY['', '00', 'ff'])[1 + n % 3], 'hex'),
            jsonb_build_object('n', n % 2), json_build_object('n', n % 3), n % 3 * interval '1 day', n / 3.0, n, ARRAY[n]
            FROM generate_series(1, 60000) AS s(n)",
        "ANALYZE t",
        "CREATE TABLE empty (LIKE t)",
    ]).await;
    for table in ["t", "empty"] {
        let (snapshot, relation, columns) = snapshot(&url, table).await;
        assert!(table == "empty" || relation.pages.unwrap().all > 1000);
        let all = rows(&snapshot, Plan::new(&relation, &columns, Filter::default(), None)).await;
        let mut random = Random(1);
        let (mut possible, mut fewest) = (0, all.len());
        while possible < if table == "t" { 15 } else { 5 } {
            let column = |random: &mut Random| random.below(columns.len());
            // Never by the first one, which is different for each row.
            let keys: Vec<usize> = (0..random.below(3)).map(|_| 1 + random.below(columns.len() - 1)).collect();
            let wanted: Vec<Partial> = (0..1 + random.below(4)).map(|_| match random.below(5) {
                0 => Partial::Rows,
                1 => Partial::Count(column(&mut random)),
                2 => Partial::Sum(column(&mut random)),
                3 => Partial::Min(column(&mut random)),
                _ => Partial::Max(column(&mut random)),
            }).collect();
            let hints = Hints { conditions: if random.below(3) == 0 { vec![Condition { column: 0, op: Comparison::Le, constant: 40_000 }] } else { vec![] }, ..Hints::default() };
            let filter = Filter::new(&hints, true, |number| (&relation.columns[columns[number].0], &columns[number].1));
            let Some(mut plan) = plan(&relation, &columns, &keys, &wanted, filter) else { continue };
            let tries_both = possible % 2 == 0;
            if tries_both {
                plan.least_for_trial = 0;
            }
            possible += 1;
            let needed: Vec<Vec<Known>> = all.iter().filter(|row| hints.conditions.is_empty() || matches!(row[0], Known::Number(..=40_000))).cloned().collect();
            let expected = grouped(&needed, &keys, |rows| totals(rows, &wanted));
            let as_rows = possible % 3 == 0;
            if as_rows {
                plan.without_groups();
            }
            let names: Vec<String> = plan.columns.iter().map(|column| column.name.clone()).collect();
            let found = rows(&snapshot, plan).await;
            if !as_rows && !tries_both {
                fewest = fewest.min(found.len());
                assert!(found.len() <= 50 * expected.len(), "{keys:?}, {wanted:?}: {} rows for {} groups", found.len(), expected.len());
            }
            assert_eq!(merged(&found, keys.len(), &wanted), expected, "{keys:?}, {wanted:?} with {names:?}");
        }
        assert!(fewest < 100, "{fewest}");
    }
}

/// What the server would do differently isn't asked for.
#[tokio::test]
async fn left_out() {
    let Some(server) = &*SERVER else { return };
    let url = database(server, "left_out", &["CREATE TABLE t (a float8, b numeric, c integer[], d text, e bytea, f uuid, g json, h interval)"]).await;
    let (_, relation, columns) = snapshot(&url, "t").await;
    let is_possible = |keys: &[usize], wanted: &[Partial]| Grouped::new(&relation, &columns, &keys.iter().copied().map(Key::from).collect::<Vec<_>>(), wanted).is_some();
    assert_eq!((0..8).map(|key| is_possible(&[key], &[])).collect::<Vec<_>>(), [false, false, false, true, true, true, true, true]);
    assert!((0..8).all(|column| is_possible(&[], &[Partial::Rows, Partial::Count(column)]) && !is_possible(&[], &[Partial::Sum(column)])));
    assert_eq!((0..8).map(|column| is_possible(&[], &[Partial::Max(column)])).collect::<Vec<_>>(), [false, false, false, true, false, false, true, false]);
}

/// If there are many groups, the rows come instead, and nobody has to say so.
#[tokio::test(flavor = "multi_thread")]
async fn too_many_groups() {
    let Some(server) = Postgres::start("ssl = off\nlog_statement = 'all'", |_| {}) else { return };
    let url = database(&server, "many", &[
        "CREATE TABLE t AS SELECT n AS id, n % 10 AS few, n AS unexpected, repeat('x', 20) AS filler, n % 1000 AS more, n * 7919::int8 % 100000 AS spread, n / 20 AS in_order FROM generate_series(1, 2000000) AS s(n)",
        // This is what the statistics say after that.
        "ALTER TABLE t ALTER COLUMN unexpected SET (n_distinct = 10)",
        "ANALYZE t",
    ]).await;
    let mut before = [0, 0];
    for (keys, groups) in [(vec![1], 10), (vec![4], 1000), (vec![0], 2_000_000), (vec![2], 2_000_000), (vec![5], 100_000), (vec![6], 100_001)] {
        let (snapshot, relation, columns) = snapshot(&url, "t").await;
        let found = rows(&snapshot, plan(&relation, &columns, &keys, &[Partial::Rows], Filter::default()).unwrap()).await;
        let totals = merged(&found, keys.len(), &[Partial::Rows]);
        assert_eq!(totals.values().map(|totals| if let Total::Count(count) = totals[0] { count } else { panic!() }).sum::<i64>(), 2_000_000);
        assert_eq!(totals.len(), groups);
        // How many ranges had groups, and how many came as rows.
        let log = server.log();
        let ranges = |has_groups: bool| log.lines().filter(|line| line.contains("WHERE ctid") && line.contains("GROUP BY") == has_groups).count();
        let now = [ranges(true), ranges(false)];
        let [with_groups, as_rows] = [now[0] - before[0], now[1] - before[1]];
        before = now;
        match keys[0] {
            1 | 4 => assert!(with_groups > 3 && as_rows == 0, "{with_groups}, {as_rows}"),
            // Both have one for 20 rows. But if they are everywhere, each range has nearly all of them.
            6 => assert!(with_groups > 3 && as_rows == 0, "{with_groups}, {as_rows}"),
            // The statistics know it.
            0 | 5 => assert!(with_groups == 0 && as_rows > 3, "{with_groups}, {as_rows}"),
            // The first ranges show it.
            _ => assert!(with_groups > 0 && as_rows > 0, "{with_groups}, {as_rows}"),
        }
    }
    // Nobody could add up the numbers of so many.
    let (snapshot, relation, columns) = snapshot(&url, "t").await;
    let limited = |key: usize| {
        let mut plan = plan(&relation, &columns, &[key], &[Partial::Rows], Filter::default()).unwrap();
        plan.most_groups = 50_000;
        plan
    };
    assert!(rows(&snapshot, limited(4)).await.len() < 50_000);
    let mut scan = Scan::new(snapshot, Arc::new(limited(0)));
    let error = loop {
        match scan.next().await {
            Ok(part) => assert!(part.is_some(), "there are more"),
            Err(error) => break error,
        }
    };
    assert_eq!(error.to_string(), "it has more than 50000 groups, which is too many");
}
