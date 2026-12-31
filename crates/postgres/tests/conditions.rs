//! Conditions that the server gets, compared with what they mean for us. It may return more rows than needed, but never fewer.

mod common;

use common::{Postgres, ask, open, settings};
use extension::{Comparison, Condition, Hints, KeyCondition, NullCondition, TextCondition, TextEnd, TextKeyCondition, TextRange, Zone, float_order};
use postgres::{
    Server,
    catalog::{Name, Order, Relation},
    conditions::Filter,
    read::{PartReader, Value},
    scan::{Plan, Scan, Snapshot},
    types::{Reading, readable},
};
use std::{collections::BTreeMap, sync::{Arc, LazyLock}};

static SERVER: LazyLock<Option<Postgres>> = LazyLock::new(|| Postgres::start("ssl = off", |_| {}));

struct Random(u64);

impl Random {
    fn below(&mut self, count: usize) -> usize {
        (random::next(&mut self.0) % count as u64) as usize
    }

    fn one_of<T: Clone>(&mut self, values: &[T]) -> T {
        values[self.below(values.len())].clone()
    }
}

/// A value as conditions see it. Floats are their order.
#[derive(Clone, Debug, PartialEq, Eq, PartialOrd, Ord)]
enum Known {
    Number(i64),
    Bytes(Vec<u8>),
}

fn name(table: &str) -> Name {
    Name { schema: None, table: table.into() }
}

async fn database(server: &Postgres, name: &str, options: &str, sql: &[String]) -> String {
    ask(&mut open(&server.url("trusted")).await, &format!("CREATE DATABASE {name} {options}")).await.unwrap();
    let url = server.url("trusted").replace("/postgres", &format!("/{name}"));
    let mut connection = open(&url).await;
    for sql in sql {
        ask(&mut connection, sql).await.unwrap_or_else(|error| panic!("{sql}: {error}"));
    }
    url
}

fn filter(relation: &Relation, columns: &[(usize, Reading)], hints: &Hints, is_utf8: bool) -> Filter {
    Filter::new(hints, is_utf8, |number| (&relation.columns[columns[number].0], &columns[number].1))
}

/// The second column of all rows that match, by the number in the first one.
async fn read(snapshot: &Arc<Snapshot>, relation: &Relation, filter: Filter, enough: Option<usize>) -> postgres::Result<BTreeMap<i64, Option<Known>>> {
    let columns = readable(&relation.columns, Zone::utc());
    let ty = columns[1].1.ty;
    let plan = Arc::new(Plan::new(relation, &columns, filter, enough));
    let (mut scan, mut reader) = (Scan::new(snapshot.clone(), plan.clone()), PartReader::new(plan));
    let mut rows = BTreeMap::new();
    while let Some(part) = scan.next().await? {
        reader.start(part);
        while reader.next()? > 0 {
            for row in 0..reader.count() {
                let Some(Value::Number(id)) = reader.value(0, row) else { panic!("each row has a number") };
                let known = reader.value(1, row).map(|value| match value {
                    Value::Number(number) if ty.is_float() => Known::Number(float_order(number, ty.stored())),
                    Value::Number(number) => Known::Number(number),
                    Value::Bytes(bytes) => Known::Bytes(bytes.to_vec()),
                });
                rows.insert(id, known);
            }
        }
    }
    Ok(rows)
}

/// Whether a row matches, going by our own rules.
fn matches(hints: &Hints, value: &Option<Known>) -> bool {
    if hints.null_conditions.iter().any(|condition| condition.is_null != value.is_none()) {
        return false;
    }
    match value {
        None if hints.conditions.is_empty() && hints.key_conditions.is_empty() && hints.text_conditions.is_empty() && hints.text_key_conditions.is_empty() => true,
        None => false,
        Some(Known::Number(number)) => hints.conditions.iter().all(|condition| condition.op.holds(*number, condition.constant)) && hints.key_conditions.iter().all(|condition| condition.numbers.contains(number)),
        Some(Known::Bytes(bytes)) => {
            hints.text_conditions.iter().all(|condition| condition.range.contains(bytes) != condition.negated) && hints.text_key_conditions.iter().all(|condition| condition.texts.iter().any(|text| **text == **bytes))
        }
    }
}

/// Mostly values that are there, or close to them.
fn hints(random: &mut Random, known: &[Known]) -> Hints {
    let mut hints = Hints::default();
    if random.below(8) == 0 {
        hints.null_conditions.push(NullCondition { column: 1, is_null: random.below(2) == 0 });
        if random.below(3) > 0 {
            return hints;
        }
    }
    match &known[0] {
        Known::Number(_) => {
            let number = |random: &mut Random| {
                let Known::Number(number) = random.one_of(known) else { unreachable!("all of them are numbers") };
                random.one_of(&[number, number, number, number.saturating_add(1), number.saturating_sub(1), i64::MIN, i64::MAX, 0, i32::MAX as i64 + 1, i32::MIN as i64 - 1, i32::MAX as i64 - 1, 1_000_000])
            };
            for _ in 0..random.below(3) {
                hints.conditions.push(Condition { column: 1, op: random.one_of(&[Comparison::Eq, Comparison::Ne, Comparison::Lt, Comparison::Le, Comparison::Gt, Comparison::Ge]), constant: number(random) });
            }
            if hints.conditions.is_empty() || random.below(4) == 0 {
                let mut numbers: Vec<i64> = (0..random.below(5)).map(|_| number(random)).collect();
                numbers.sort();
                numbers.dedup();
                hints.key_conditions.push(KeyCondition { column: 1, numbers: numbers.into() });
            }
        }
        Known::Bytes(_) => {
            let text = |random: &mut Random| -> Arc<[u8]> {
                let Known::Bytes(mut bytes) = random.one_of(known) else { unreachable!("all of them are texts") };
                match random.below(8) {
                    0 => bytes.truncate(random.below(bytes.len() + 1)),
                    1 => bytes.push(random.one_of(b"a \0\xff")),
                    // As for the end of all texts that start with something.
                    2 => _ = bytes.last_mut().map(|last| *last = last.wrapping_add(1)),
                    3 => bytes.make_ascii_uppercase(),
                    _ => {}
                }
                bytes.into()
            };
            for _ in 0..random.below(3) {
                let end = |random: &mut Random| (random.below(4) > 0).then(|| TextEnd { text: text(random), included: random.below(2) > 0 });
                let range = match random.below(3) {
                    0 => TextRange { from: end(random), to: end(random) },
                    1 => TextRange::only(&text(random)),
                    _ => TextRange::starting_with(&text(random)),
                };
                hints.text_conditions.push(TextCondition { column: 1, range, negated: random.below(3) == 0 });
            }
            if hints.text_conditions.is_empty() || random.below(4) == 0 {
                let mut texts: Vec<Arc<[u8]>> = (0..random.below(5)).map(|_| text(random)).collect();
                texts.sort();
                texts.dedup();
                hints.text_key_conditions.push(TextKeyCondition { column: 1, texts: texts.into() });
            }
        }
    }
    hints
}

/// Compares them for a table with an `id` and another column. Returns how many rows came, how many of them were needed, and which part of the filters was exact.
async fn compare(url: &str, table: &str, random: &mut Random, count: usize) -> (usize, usize, f64) {
    let server = Arc::new(Server::new(settings(url)).unwrap());
    let (snapshot, relations) = Snapshot::open(server, &[name(table)], 1).await.unwrap_or_else(|error| panic!("{table}: {error}"));
    let relation = &relations[0];
    let columns = readable(&relation.columns, Zone::utc());
    let all = read(&snapshot, relation, Filter::default(), None).await.unwrap_or_else(|error| panic!("{table}: {error}"));
    let mut known: Vec<Known> = all.values().flatten().cloned().collect();
    known.sort();
    known.dedup();
    let (mut came, mut needed_in_all, mut exact, mut filters) = (0, 0, 0, 0);
    // Each text comes before the same one with a space, also for a `char(n)`.
    let with_space = known.iter().filter_map(|known| match known {
        Known::Bytes(bytes) => {
            let end = TextEnd { text: [bytes, &b" "[..]].concat().into(), included: false };
            Some(Hints { text_conditions: vec![TextCondition { column: 1, range: TextRange { from: None, to: Some(end) }, negated: false }], ..Hints::default() })
        }
        Known::Number(_) => None,
    });
    let random = std::iter::repeat_with(|| hints(random, &known)).take(count);
    for hints in with_space.chain(random) {
        let filter = filter(relation, &columns, &hints, snapshot.is_utf8());
        let found = read(&snapshot, relation, filter.clone(), None).await.unwrap_or_else(|error| panic!("{table}, {hints:?}, {filter:?}: {error}"));
        let needed: Vec<_> = all.iter().filter(|(_, value)| matches(&hints, value)).collect();
        for (id, value) in &needed {
            assert!(found.get(id) == Some(value), "{table}: {value:?} is missing with {hints:?}, which is {filter:?}");
        }
        if filter.is_exact() {
            assert_eq!(found.len(), needed.len(), "{table}: too many rows with {hints:?}, which is {filter:?}: {found:?}");
        }
        (came, needed_in_all, exact, filters) = (came + found.len(), needed_in_all + needed.len(), exact + filter.is_exact() as usize, filters + 1);
    }
    (came, needed_in_all, exact as f64 / filters as f64)
}

#[tokio::test(flavor = "multi_thread")]
async fn all_types() {
    let Some(server) = &*SERVER else { return };
    let texts = "'', 'a', 'A', 'b', 'B', 'ab', 'aB', 'Ab', 'abc', 'zebra', 'Zebra', 'żółć', 'ÿ', 'é', 'e', 'E', '\u{ffff}', '\u{10000}', 'a b', 'a-b', 'ab ', '1', '10', '2'";
    // Each with how often exactly the rows come that are needed, at least.
    let types: Vec<(&str, String, f64)> = vec![
        ("boolean", "true, false".into(), 1.0),
        ("smallint", "0, 1, -1, 5, -32768, 32767".into(), 1.0),
        ("integer", "0, 1, -1, 5, -2147483648, 2147483647, 1000000".into(), 1.0),
        ("bigint", "0, 1, -1, 5, -9223372036854775808, 9223372036854775807, 2147483648".into(), 1.0),
        ("oid", "0, 1, 4294967295, 2147483648".into(), 1.0),
        ("real", "0, '-0', 1.5, -1.5, 1e-40, 'NaN', 'infinity', '-infinity', 3e38".into(), 1.0),
        ("double precision", "0, '-0', 1.5, -1.5, 1e-320, 'NaN', 'infinity', '-infinity', 1e300".into(), 1.0),
        ("numeric(9, 2)", "0, 0.01, -0.01, 1.5, 9999999.99, -9999999.99, 1000000".into(), 1.0),
        ("numeric(18, 4)", "0, 0.0001, -0.01, 1.5, 99999999999999.9999, 1000000".into(), 1.0),
        ("numeric(5, -2)", "0, 100, -1200, 9999900".into(), 1.0),
        ("numeric(30, 3)", "0, 0.001, -0.01, 1.5, 9223372036854775.807, -9223372036854775.807".into(), 0.8),
        ("numeric", "0, 0.001, -0.01, 1.5, 1000000".into(), 0.8),
        ("date", "'1970-01-01', '2024-02-29', '4714-11-24 BC', '5874897-12-31', 'infinity', '-infinity', '2000-01-01'".into(), 1.0),
        ("time", "'00:00', '00:00:00.000001', '12:00', '24:00'".into(), 1.0),
        ("timestamp", "'1970-01-01', '2024-02-29 12:00', '4714-11-24 BC', '294246-12-31', 'infinity', '-infinity', '2000-01-01'".into(), 1.0),
        ("timestamptz", "'1970-01-01', '2024-02-29 12:00', '4714-11-24 00:00Z BC', '294246-12-31', 'infinity', '-infinity', '2000-01-01'".into(), 1.0),
        ("text", texts.into(), 1.0),
        ("varchar(20)", texts.into(), 1.0),
        ("text COLLATE \"C\"", texts.into(), 1.0),
        ("text COLLATE \"en-US-x-icu\"", texts.into(), 1.0),
        // Here, `a` and `A` are the same for the server.
        ("text COLLATE any_case", texts.into(), 0.3),
        ("char(6)", texts.into(), 0.6),
        ("name", texts.into(), 1.0),
        ("bytea", "'\\x', '\\x00', '\\x0001', '\\xff', '\\xff00', '\\x61', '\\x6162'".into(), 1.0),
        ("uuid", "'00000000-0000-0000-0000-000000000000', 'a0eebc99-9c0b-4ef8-bb6d-6bb9bd380a11', 'a0eebc99-9c0b-4ef8-bb6d-6bb9bd380a12', 'ffffffff-ffff-ffff-ffff-ffffffffffff', '0fffffff-ffff-ffff-ffff-ffffffffffff'".into(), 0.3),
        ("color", "'red', 'green', 'Blue'".into(), 1.0),
        ("jsonb", "'{\"b\": 1}', '1', '\"a\"', 'null'".into(), 1.0),
        ("inet", "'192.168.0.1/24', '::1', '10.0.0.1'".into(), 1.0),
        // Nothing is passed on for these.
        ("interval", "'1 day', '24 hours', '1 month', '0'".into(), 0.0),
    ];
    let mut sql = vec![
        "CREATE COLLATION any_case (provider = icu, locale = 'und-u-ks-level2', deterministic = false)".to_string(),
        "CREATE TYPE color AS ENUM ('red', 'green', 'Blue')".to_string(),
    ];
    for (number, (ty, values, _)) in types.iter().enumerate() {
        sql.push(format!("CREATE TABLE t{number} (id integer NOT NULL, x {ty})"));
        // Each value twice, with a null after it.
        let plain = ty.split(" COLLATE").next().unwrap();
        sql.push(format!("INSERT INTO t{number} SELECT row_number() OVER (), CASE WHEN n < 3 THEN x END FROM (SELECT x, n FROM unnest(ARRAY[{values}]::{plain}[]) AS u(x), generate_series(1, 3) AS n) AS s"));
        sql.push(format!("ANALYZE t{number}"));
    }
    let url = database(server, "conditions", "", &sql).await;
    let mut random = Random(1);
    for (number, (ty, _, least)) in types.iter().enumerate() {
        let (came, needed, exact) = compare(&url, &format!("t{number}"), &mut random, 150).await;
        println!("{ty}: {came} rows came, and {needed} of them were needed. {:.0}% of the filters were exact", 100.0 * exact);
        assert!(came < 4 * needed || *ty == "interval", "{ty}: {came}, {needed}");
        // Of an interval, the server only gets whether it's null.
        assert!(exact >= *least && (*ty != "interval" || exact < 0.3), "{ty}: {exact} of the filters were exact");
        assert!(needed > 0, "{ty}");
    }
}

/// A server that doesn't have all characters, and sorts texts by its own bytes.
#[tokio::test(flavor = "multi_thread")]
async fn another_encoding() {
    let Some(server) = &*SERVER else { return };
    let url = database(server, "latin", "ENCODING 'LATIN1' LC_COLLATE 'C' LC_CTYPE 'C' TEMPLATE template0", &[
        "CREATE TABLE t (id integer NOT NULL, x text)".into(),
        "INSERT INTO t SELECT row_number() OVER (), x FROM unnest(ARRAY['a', 'b', 'é', 'ÿ', '', 'zebra', 'A', NULL]) AS u(x)".into(),
        "ANALYZE t".into(),
    ]).await;
    // Characters that it doesn't have would be an error.
    let mut random = Random(2);
    compare(&url, "t", &mut random, 300).await;
    let server = Arc::new(Server::new(settings(&url)).unwrap());
    let (snapshot, relations) = Snapshot::open(server, &[name("t")], 1).await.unwrap();
    let columns = readable(&relations[0].columns, Zone::utc());
    assert!(!snapshot.is_utf8());
    for text in ["żółć", "é", "a"] {
        let hints = Hints { text_key_conditions: vec![TextKeyCondition { column: 1, texts: vec![text.as_bytes().into()].into() }], ..Hints::default() };
        let filter = filter(&relations[0], &columns, &hints, false);
        assert_eq!(filter.is_empty(), !text.is_ascii());
        assert_eq!(read(&snapshot, &relations[0], filter, None).await.unwrap().len(), if text == "a" { 1 } else { 8 });
    }
}

/// What the server makes of it: whether it can use an index, and how few rows have to come.
#[tokio::test(flavor = "multi_thread")]
async fn indexes_and_limits() {
    let Some(server) = &*SERVER else { return };
    let url = database(server, "indexes", "", &[
        "CREATE TABLE t (id integer PRIMARY KEY, day date, name text COLLATE \"en-US-x-icu\", code text COLLATE \"C\", key uuid, price numeric(10, 2), filler text)".into(),
        "INSERT INTO t SELECT n, '2024-01-01'::date + n / 1000, 'name ' || n, 'code ' || n, md5(n::text)::uuid, n / 100.0, repeat('x', 200) FROM generate_series(1, 200000) AS s(n)".into(),
        "CREATE INDEX ON t (day)".into(),
        "CREATE INDEX ON t (name)".into(),
        "CREATE INDEX ON t (code)".into(),
        "CREATE INDEX ON t (key)".into(),
        "CREATE INDEX ON t (price)".into(),
        "VACUUM ANALYZE t".into(),
    ]).await;
    let server = Arc::new(Server::new(settings(&url)).unwrap());
    let (snapshot, relations) = Snapshot::open(server, &[name("t")], 1).await.unwrap();
    let relation = &relations[0];
    let columns = readable(&relation.columns, Zone::utc());
    assert_eq!((relation.columns[2].order, relation.columns[3].order), (Order::Other, Order::Bytes));
    let numbers = |column, numbers: Vec<i64>| Hints { key_conditions: vec![KeyCondition { column, numbers: numbers.into() }], ..Hints::default() };
    let range = |column, from: i64, to: i64| Hints { conditions: vec![Condition { column, op: Comparison::Ge, constant: from }, Condition { column, op: Comparison::Le, constant: to }], ..Hints::default() };
    let texts = |column, texts: Vec<&str>| Hints { text_key_conditions: vec![TextKeyCondition { column, texts: texts.into_iter().map(|text| text.as_bytes().into()).collect() }], ..Hints::default() };
    let start = |column, text: &str| Hints { text_conditions: vec![TextCondition { column, range: TextRange::starting_with(text.as_bytes()), negated: false }], ..Hints::default() };
    const DAY: i64 = 19_723;
    let cases = [
        (numbers(0, vec![5]), true, 1),
        (numbers(0, vec![5, 77, 1000, 300_000]), true, 3),
        (range(1, DAY + 10, DAY + 10), true, 1000),
        (texts(2, vec!["name 5", "name 7"]), true, 2),
        // Its index has another order.
        (start(2, "name 1999"), false, 111),
        (start(3, "code 1999"), true, 111),
        (texts(4, vec!["e4da3b7f-bbce-2345-d777-2b0674a318d5"]), true, 1),
        (range(5, 100_000, 100_005), true, 6),
        (range(0, 1000, 150_000), false, 149_001),
    ];
    let filters: Vec<Filter> = cases.iter().map(|(hints, ..)| filter(relation, &columns, hints, true)).collect();
    let mut plans: Vec<Plan> = filters.iter().map(|filter| Plan::new(relation, &columns, filter.clone(), None)).collect();
    let expected = snapshot.explain(&plans.iter().collect::<Vec<_>>()).await.unwrap();
    for (((hints, is_for_index, rows), expected), plan) in cases.iter().zip(expected).zip(&mut plans) {
        assert_eq!(expected.is_for_index(relation), *is_for_index, "{hints:?}, {expected:?}");
        // It's only an estimate, from a random sample.
        assert!(expected.rows >= 1.0 && (expected.rows < 20_000.0) == (*rows < 10_000), "{hints:?}, {expected:?}");
        for _ in 0..2 {
            let (mut scan, mut reader) = (Scan::new(snapshot.clone(), Arc::new(plan.clone())), PartReader::new(Arc::new(plan.clone())));
            let mut count = 0;
            while let Some(part) = scan.next().await.unwrap() {
                reader.start(part);
                while reader.next().unwrap() > 0 {
                    count += reader.count();
                }
            }
            assert_eq!(count, *rows, "{hints:?}");
            // The same as a single query.
            plan.use_index();
        }
    }
    // Any ten rows are enough, but only if there's no filter.
    let plan = Arc::new(Plan::new(relation, &columns, Filter::default(), Some(10)));
    let part = Scan::new(snapshot.clone(), plan).next().await.unwrap().unwrap();
    assert_eq!(part.rows.len(), 10);
    let filter = filter(relation, &columns, &range(0, 100, 150_000), true);
    let plan = Arc::new(Plan::new(relation, &columns, filter, Some(10)));
    let mut scan = Scan::new(snapshot, plan);
    assert!(scan.next().await.unwrap().unwrap().rows.len() > 10);
    // Nothing has to be asked if nothing matches.
    let never = Filter::new(&range(0, 5_000_000_000, i64::MAX), true, |number| (&relation.columns[number], &columns[number].1));
    assert!(never.is_never);
    let nothing = Hints { conditions: vec![Condition { column: 2, op: Comparison::Lt, constant: i64::MIN }], ..Hints::default() };
    for hints in [nothing, numbers(0, vec![]), texts(4, vec!["not a uuid"]), texts(2, vec!["a\0"])] {
        assert!(Filter::new(&hints, true, |number| (&relation.columns[number], &columns[number].1)).is_never, "{hints:?}");
    }
}
