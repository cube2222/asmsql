//! What we find out about tables, and reading them, with a real server.

use crate::common::{Postgres, Proxy, ask, open, settings, small_pool, until, value};
use extension::{ReadBatch, SmallInt, Type, Zone};
use postgres::{
    Connection, Error, Result, Server,
    catalog::{Name, Relation, RelationKind},
    conditions::Filter,
    read::{PartReader, Value},
    scan::{CONNECTIONS, Plan, Scan, Snapshot},
    types::{readable, schema},
};
use std::{collections::BTreeSet, sync::{Arc, LazyLock, atomic::Ordering::SeqCst}, time::Duration};
use tokio::time::timeout;

static SERVER: LazyLock<Option<Postgres>> = LazyLock::new(|| Postgres::start("ssl = off", |_| {}));

fn name(text: &str) -> Name {
    match text.split_once('.') {
        Some((schema, table)) => Name { schema: Some(schema.into()), table: table.into() },
        None => Name { schema: None, table: text.into() },
    }
}

fn zone() -> Zone {
    Zone::named("Europe/Warsaw").unwrap()
}

/// A database of its own for each test.
async fn database(server: &Postgres, name: &str, sql: &[&str]) -> (String, Connection) {
    ask(&mut open(&server.url("trusted")).await, &format!("CREATE DATABASE {name}")).await.unwrap();
    let url = server.url("trusted").replace("/postgres", &format!("/{name}"));
    let mut connection = open(&url).await;
    for sql in sql {
        ask(&mut connection, sql).await.unwrap_or_else(|error| panic!("{sql}: {error}"));
    }
    (url, connection)
}

async fn relations(url: &str, names: &[&str]) -> Result<Vec<Relation>> {
    open(url).await.relations(&names.iter().copied().map(name).collect::<Vec<_>>()).await
}

async fn snapshot(url: &str, table: &str) -> (Arc<Snapshot>, Relation) {
    let server = Arc::new(Server::new(settings(url)).unwrap());
    let (snapshot, mut relations) = Snapshot::open(server, &[name(table)], CONNECTIONS).await.unwrap_or_else(|error| panic!("{table}: {error}"));
    (snapshot, relations.remove(0))
}

/// All columns that can be read.
fn everything(relation: &Relation) -> Arc<Plan> {
    Arc::new(Plan::new(relation, &readable(&relation.columns, zone()), Filter::default(), None))
}

/// All rows as they are stored, with their places. A list or a text is shown as it is.
async fn rows(snapshot: &Arc<Snapshot>, plan: &Arc<Plan>) -> Result<Vec<(i64, Vec<Option<String>>)>> {
    let mut scan = Scan::new(snapshot.clone(), plan.clone());
    let mut reader = PartReader::new(plan.clone());
    let mut all = vec![];
    while let Some(part) = scan.next().await? {
        reader.start(part);
        while reader.next()? > 0 {
            for column in 0..plan.columns.len() {
                // The engine would read from there otherwise.
                assert_eq!(reader.column(column).valid.is_null(), !plan.shape.fields[plan.columns[column].place].nullable);
            }
            let mut places = vec![];
            reader.places(None, &mut places);
            for (row, place) in places.into_iter().enumerate() {
                let show = |value: Value| match value {
                    Value::Number(number) => number.to_string(),
                    Value::Bytes(bytes) => str::from_utf8(bytes).map_or_else(|_| format!("{bytes:?}"), String::from),
                };
                all.push((place, (0..plan.columns.len()).map(|column| reader.value(column, row).map(show)).collect()));
            }
        }
    }
    all.sort();
    Ok(all)
}

#[tokio::test]
async fn catalog() {
    let Some(server) = &*SERVER else { return };
    let (url, _) = database(server, "catalog", &[
        "CREATE SCHEMA shop",
        "CREATE DOMAIN price AS numeric(8, 3)",
        "CREATE DOMAIN positive AS price CHECK (VALUE > 0)",
        "CREATE TYPE color AS ENUM ('red', 'green')",
        "CREATE TABLE shop.orders (id bigint PRIMARY KEY, gone text, customer integer NOT NULL, amount numeric(12, 2), \"Weird \"\"Name\" positive, color color, tags text[], total numeric, moment timestamptz DEFAULT now())",
        "ALTER TABLE shop.orders DROP COLUMN gone",
        "INSERT INTO shop.orders SELECT n, n % 7, CASE WHEN n % 4 > 0 THEN n END, 1.5, 'red', '{a}', n / 8.0 FROM generate_series(1, 10000) AS s(n)",
        "CREATE UNIQUE INDEX by_customer ON shop.orders (customer, id) INCLUDE (amount)",
        "CREATE INDEX by_tag ON shop.orders (lower(tags[1]), customer DESC) WHERE customer > 3",
        "CREATE UNIQUE INDEX partly ON shop.orders (id) WHERE id > 5",
        "ANALYZE shop.orders",
        "CREATE TABLE \"Orders\" (x integer)",
        "CREATE TABLE never_analyzed (x integer)",
        "CREATE VIEW recent AS SELECT id, amount FROM shop.orders WHERE id > 100",
        "CREATE MATERIALIZED VIEW stored AS SELECT * FROM recent",
        "CREATE TABLE parts (day date NOT NULL, x integer) PARTITION BY RANGE (day)",
        "CREATE TABLE parts_1 PARTITION OF parts FOR VALUES FROM ('2024-01-01') TO ('2024-02-01')",
        "CREATE TABLE parts_2 PARTITION OF parts FOR VALUES FROM ('2024-02-01') TO ('2025-01-01') PARTITION BY LIST (x)",
        "CREATE TABLE parts_2_1 PARTITION OF parts_2 DEFAULT",
        "INSERT INTO parts SELECT '2024-01-01'::date + n % 60, n FROM generate_series(1, 20000) AS s(n)",
        "ANALYZE parts",
        "CREATE TABLE nobody (x integer) PARTITION BY LIST (x)",
        "CREATE TABLE old (x integer NOT NULL)",
        "CREATE TABLE new () INHERITS (old)",
        "CREATE TABLE unchecked (x integer)",
        "ALTER TABLE unchecked ADD CONSTRAINT checked_later NOT NULL x NOT VALID",
        "CREATE SEQUENCE numbers",
        "CREATE SCHEMA secret",
        "CREATE TABLE secret.x (x integer)",
        "CREATE TABLE half (yes integer, no integer)",
        "GRANT SELECT (yes) ON half TO scram",
        "GRANT SELECT ON secret.x TO scram",
    ]).await;
    let all = relations(&url, &["shop.orders", "\"no", "recent", "SHOP.Orders"]).await;
    assert!(matches!(&all, Err(Error::Table(text)) if text.starts_with("there's no table `\"no` in PostgreSQL, at least not in the schemas")), "{all:?}");
    let all = relations(&url, &["shop.orders", "Orders", "recent", "stored", "parts", "never_analyzed", "shop.ORDERS", "nobody", "old", "unchecked"]).await.unwrap();
    let [orders, capital, recent, stored, parts, never, again, nobody, old, unchecked] = &all[..] else { panic!() };
    assert_eq!((orders, &capital.columns[0].name[..], &capital.schema[..]), (again, "x", "public"));

    let columns: Vec<_> = orders.columns.iter().map(|column| (&column.name[..], column.ty.number, column.ty.modifier, &column.ty.name[..], column.is_never_null)).collect();
    assert_eq!(columns, [
        ("id", 20, -1, "bigint", true),
        ("customer", 23, -1, "integer", true),
        ("amount", 1700, 786438, "numeric(12,2)", false),
        // A domain is whatever is below it.
        ("Weird \"Name", 1700, 524295, "numeric(8,3)", false),
        ("color", orders.columns[4].ty.number, -1, "color", false),
        ("tags", 1009, -1, "text[]", false),
        ("total", 1700, -1, "numeric", false),
        ("moment", 1184, -1, "timestamp with time zone", false),
    ]);
    assert!(orders.columns[4].ty.is_enum && orders.columns[5].ty.values.as_ref().unwrap().number == 25);
    assert_eq!(orders.columns[6].ty.seen_scale, Some(3));
    let amount = orders.columns[2].estimates.as_ref().unwrap();
    assert!((amount.nulls - 0.25).abs() < 0.02 && amount.order == Some(1.0) && amount.ends == Some(["1.00".into(), "9999.00".into()]), "{amount:?}");
    let customer = orders.columns[1].estimates.as_ref().unwrap();
    assert!(customer.different == 7.0 && customer.common.len() == 7 && customer.common.contains(&"3".into()), "{customer:?}");
    assert_eq!(orders.columns[0].estimates.as_ref().unwrap().different, -1.0);
    let indexes: Vec<_> = orders.indexes.iter().map(|index| (&index.columns[..], index.is_unique, index.is_primary, index.is_partial)).collect();
    assert_eq!(indexes, [(&[Some(0)][..], true, true, false), (&[Some(1), Some(0)], true, false, false), (&[None, Some(1)], false, false, true), (&[Some(0)], false, false, true)]);
    let pages = orders.pages.unwrap();
    assert!(orders.kind == RelationKind::Table && pages.most == pages.all && (50..300).contains(&pages.all) && pages.rows == 291 && orders.estimated_rows == Some(10_000.0), "{pages:?}");

    assert_eq!((recent.kind, recent.pages, recent.columns[0].is_never_null), (RelationKind::View, None, false));
    assert!(stored.kind == RelationKind::MaterializedView && stored.pages.is_some());
    let pages = parts.pages.unwrap();
    assert!(parts.kind == RelationKind::Partitioned && pages.most < pages.all && parts.estimated_rows == Some(20_000.0) && parts.columns[0].is_never_null && parts.columns[0].estimates.is_some(), "{parts:?}");
    assert_eq!((never.estimated_rows, never.columns[0].estimates.as_ref(), never.pages.unwrap().all), (None, None, 0));
    assert_eq!(nobody.pages.unwrap().all, 0);
    // Others that inherit from it don't have to follow, and nobody has looked at the existing rows of the other one.
    assert!(!old.columns[0].is_never_null && !unchecked.columns[0].is_never_null);

    for (table, expected) in [("nothing", "there's no table `nothing`"), ("shop.nothing", "there's no table `shop.nothing` in PostgreSQL"), ("numbers", "there's no table `numbers`")] {
        let error = relations(&url, &["recent", table]).await.unwrap_err();
        assert!(matches!(&error, Error::Table(text) if text.contains(expected)), "{error}");
    }
    let other = url.replace("trusted@", &format!("scram:{}@", crate::common::ENCODED));
    for table in ["shop.orders", "secret.x", "never_analyzed"] {
        let error = relations(&other, &[table]).await.unwrap_err().to_string();
        assert!(error.contains("we may not read `") && error.contains("GRANT SELECT"), "{error}");
    }
    // It's only an error if somebody needs that column.
    let half = relations(&other, &["half"]).await.unwrap().remove(0);
    let schema = schema(&half.columns, 100, zone());
    assert_eq!((&schema.names[..], &schema.unsupported[0].name[..]), (&["yes".to_string()][..], "no"));
    assert!(schema.unsupported[0].reason.starts_with("may not be read"));
    let (half, plan) = (snapshot(&other, "half").await.0, everything(&half));
    assert_eq!(rows(&half, &plan).await.unwrap(), []);
}

/// Each type with some values, and what we make of them. The last one says in SQL what's stored for it.
#[tokio::test]
async fn types() {
    let Some(server) = &*SERVER else { return };
    let decimal = |digits, scale| Type::Decimal { digits, scale };
    let micros = "(extract(epoch FROM x) * 1000000)::bigint::text";
    let bits = |bytes: usize| format!("('x' || encode(float{bytes}send(x), 'hex'))::bit({0})::{1}::text", 8 * bytes, if bytes == 4 { "int" } else { "bigint" });
    let (bits4, bits8) = (bits(4), bits(8));
    let cases: Vec<(&str, Type, &str, &str)> = vec![
        ("boolean", Type::Boolean, "true, false", "x::int::text"),
        ("smallint", Type::Small(SmallInt::Int16), "0, -32768, 32767", "x::text"),
        ("integer", Type::Int32, "0, -2147483648, 2147483647", "x::text"),
        ("bigint", Type::Int64, "0, -9223372036854775808, 9223372036854775807", "x::text"),
        ("oid", Type::Int64, "0, 4294967295", "x::text"),
        ("real", Type::Float32, "0, '-0', 1.5, 'NaN', '-infinity'", &bits4),
        ("double precision", Type::Float64, "0, '-0', 1e300, 'NaN', 'infinity'", &bits8),
        ("numeric(15, 2)", decimal(15, 2), "0, 1.5, -1234.56, 9999999999999.99, -0.01, 10000, 1200000", "(x * 100)::numeric(15, 0)::text"),
        ("numeric(18, 0)", decimal(18, 0), "0, 1, -999999999999999999, 100000000", "x::text"),
        ("numeric(4, 4)", decimal(4, 4), "0, 0.0001, -0.9999", "(x * 10000)::numeric(4, 0)::text"),
        ("numeric(3, 5)", decimal(5, 5), "0, 0.00999, -0.00001", "(x * 100000)::numeric(5, 0)::text"),
        ("numeric(5, -2)", decimal(7, 0), "0, 100, 9999900, -1200", "x::text"),
        ("numeric(30, 5)", decimal(30, 5), "0, 12345678901.12345, -9999999999999", "(x * 100000)::numeric(30, 0)::text"),
        // As many digits as the statistics have seen.
        ("numeric", decimal(38, 3), "0, 1.5, 0.125", "(x * 1000)::numeric(30, 0)::text"),
        ("text", Type::Text, "'', 'short', 'exactly 12 b', 'some longer text', 'żółć'", "x"),
        ("varchar(5)", Type::Text, "'', 'abc'", "x"),
        ("char(14)", Type::Text, "'', 'abc', 'some longer', ' x '", "x::text"),
        ("name", Type::Text, "'abc'", "x::text"),
        ("bytea", Type::Blob, "'\\x', '\\x00ff', '\\x000102030405060708090a0b0c0d0eff'", "'[' || array_to_string(ARRAY(SELECT get_byte(x, n) FROM generate_series(0, length(x) - 1) AS s(n)), ', ') || ']'"),
        ("date", Type::Date, "'1970-01-01', '2024-02-29', '0001-01-01', '4713-01-01 BC', '5874897-12-31', 'infinity', '-infinity'", "CASE x WHEN 'infinity' THEN '2147483647' WHEN '-infinity' THEN '-2147483647' ELSE (x - '1970-01-01')::text END"),
        ("time", Type::Time, "'00:00', '12:34:56.789012', '24:00'", "(extract(epoch FROM x) * 1000000)::bigint::text"),
        ("timestamp", Type::Timestamp, "'1970-01-01', '2024-02-29 12:34:56.789012', '1500-01-01', '294246-01-01'", micros),
        ("timestamptz(3)", Type::TimestampTz(zone()), "'1970-01-01 00:00Z', '2024-02-29 12:34:56.789+05'", micros),
        ("uuid", Type::Uuid, "'ffffffff-ffff-ffff-ffff-ffffffffffff', 'a0eebc99-9c0b-4ef8-bb6d-6bb9bd380a11'", "'[' || array_to_string(ARRAY(SELECT get_byte(uuid_send(x), n) FROM generate_series(0, 15) AS s(n)), ', ') || ']'"),
        ("json", Type::Json, "'{\"b\": 1,   \"a\": [1, 2]}', '1'", "x::text"),
        ("jsonb", Type::Json, "'{\"b\": 1,   \"a\": [1, 2]}', 'null'", "x::text"),
        ("color", Type::Text, "'red', 'green'", "x::text"),
        ("inet", Type::Text, "'192.168.0.1/24', '::1'", "x::text"),
        ("money", Type::Text, "12.34", "x::text"),
        ("timetz", Type::Text, "'12:00+02'", "x::text"),
        ("tstzrange", Type::Text, "'[2024-01-01 00:00Z, 2024-02-01 00:00Z)'", "x::text"),
        ("bit(5)", Type::Text, "'10101'", "x::text"),
        ("point", Type::Text, "'(1,2)'", "x::text"),
        ("pair", Type::Text, "'(1,a)'", "x::text"),
        ("xml", Type::Text, "'<a>b</a>'", "x::text"),
        ("tsvector", Type::Text, "'a fat cat'", "x::text"),
    ];
    let (url, mut connection) = database(server, "types", &["CREATE TYPE color AS ENUM ('red', 'green')", "CREATE TYPE pair AS (a integer, b text)"]).await;
    let names: Vec<String> = (0..cases.len()).map(|number| format!("t{number}")).collect();
    for ((ty, _, values, _), table) in cases.iter().zip(&names) {
        // The first one never has nulls.
        ask(&mut connection, &format!("CREATE TABLE {table} (x {ty} NOT NULL, y {ty})")).await.unwrap();
        let values = format!("SELECT a[n], CASE WHEN n % 2 = 1 THEN a[n] END FROM (SELECT ARRAY[{values}]::{ty}[] AS a) AS s, generate_series(1, cardinality(a)) AS n");
        ask(&mut connection, &format!("INSERT INTO {table} {values}")).await.unwrap_or_else(|error| panic!("{ty}: {error}"));
        ask(&mut connection, &format!("ANALYZE {table}")).await.unwrap();
    }
    let server = Arc::new(Server::new(settings(&url)).unwrap());
    let (snapshot, relations) = Snapshot::open(server, &names.iter().map(|table| name(table)).collect::<Vec<_>>(), 1).await.unwrap();
    for (((ty, expected, _, stored), table), relation) in cases.iter().zip(&names).zip(&relations) {
        let plan = everything(relation);
        assert_eq!(plan.columns[0].reading.ty, *expected, "{ty}");
        assert_eq!(schema(&relation.columns, 10, zone()).facts.columns[1].bounds.nullable, true);
        let found: Vec<_> = rows(&snapshot, &plan).await.unwrap_or_else(|error| panic!("{ty}: {error}")).into_iter().map(|(_, values)| values).collect();
        let values = ask(&mut connection, &format!("SELECT {stored}, CASE WHEN y IS NOT NULL THEN {stored} END FROM {table} ORDER BY ctid")).await.unwrap();
        // Bytes that happen to be text are shown as that.
        let values: Vec<Vec<_>> = values.into_iter().map(|row| row.into_iter().map(|value| value.map(|value| if value == "[]" { String::new() } else { value })).collect()).collect();
        assert_eq!(found, values, "{ty}");
        // The same as a large decimal, whose bytes are in the order of the numbers.
        if let Type::Decimal { digits: 19.., .. } = expected {
            let wanted = vec![(0, plan.columns[0].reading.clone().into_large())];
            let plan = Arc::new(Plan::new(relation, &wanted, Filter::default(), None));
            let mut scan = Scan::new(snapshot.clone(), plan.clone());
            let mut reader = PartReader::new(plan);
            reader.start(scan.next().await.unwrap().unwrap());
            let count = reader.next().unwrap();
            let mut large: Vec<(Vec<u8>, i64)> = (0..count).map(|row| (if let Some(Value::Bytes(bytes)) = reader.value(0, row) { bytes.to_vec() } else { panic!() }, values[row][0].as_ref().unwrap().parse().unwrap())).collect();
            assert!(large.iter().all(|(bytes, _)| bytes.len() == 12));
            large.sort();
            assert!(large.is_sorted_by_key(|(_, number)| *number), "{large:?}");
            while scan.next().await.unwrap().is_some() {}
        }
    }
}

/// The parts of a stored interval, and the values of a stored list.
#[tokio::test]
async fn intervals_and_lists() {
    let Some(server) = &*SERVER else { return };
    let (url, _) = database(server, "lists", &[
        "CREATE TABLE intervals (x interval)",
        "INSERT INTO intervals VALUES ('1 month 2 days 03:04:05'), ('-1 year'), ('100000 days'), (NULL), ('0'), ('20000 years')",
        "CREATE TABLE lists (a integer[], b text[], c numeric(10, 2)[], d date[], e float8[], f jsonb[], g uuid[], h interval[], i boolean[])",
        "INSERT INTO lists VALUES ('{1,NULL,-3}', '{a,NULL,\"some longer text\"}', '{1.5,2}', '{1970-01-02}', '{-0,NaN}', '{\"{}\"}', '{a0eebc99-9c0b-4ef8-bb6d-6bb9bd380a11}', '{1 day}', '{t,NULL,f,t,t,t,t,t,t}'), ('{}', '{}', '{}', NULL, '{}', '{}', '{}', '{}', '{NULL}')",
        "CREATE TABLE square (x integer[])",
        "INSERT INTO square VALUES ('{{1,2},{3,4}}')",
        "CREATE TABLE odd (x numeric[], y integer)",
    ]).await;
    let bytes = |reader: &PartReader, column: usize, row: usize| match reader.value(column, row) {
        Some(Value::Bytes(bytes)) => Some(bytes.to_vec()),
        None => None,
        other => panic!("{other:?}"),
    };
    let first = async |table: &str| {
        let (snapshot, relation) = snapshot(&url, table).await;
        let plan = everything(&relation);
        let mut reader = PartReader::new(plan.clone());
        reader.start(Scan::new(snapshot, plan).next().await.unwrap().unwrap());
        reader.next().map(|count| (reader, count))
    };
    let (reader, count) = first("intervals").await.unwrap();
    assert_eq!(count, 6);
    const DAY: i64 = 86_400_000_000;
    let packed = |months: i64, days: i64, time: i64| {
        let length = ((months * 30 + days) * DAY + time) as u64 ^ 1 << 63;
        let rest = if (-32768..32768).contains(&days) && (-32768..32768).contains(&months) { [(days as i16).to_le_bytes(), (months as i16).to_le_bytes()].concat() } else { [(days as i32).to_le_bytes(), (months as i32).to_le_bytes()].concat() };
        Some([&length.to_be_bytes()[..], &rest].concat())
    };
    let expected = [packed(1, 2, 11_045_000_000), packed(-12, 0, 0), packed(0, 100_000, 0), None, packed(0, 0, 0), packed(240_000, 0, 0)];
    assert_eq!((0..6).map(|row| bytes(&reader, 0, row)).collect::<Vec<_>>(), expected);

    let (reader, _) = first("lists").await.unwrap();
    let words = |words: &[i32]| words.iter().flat_map(|word| word.to_le_bytes()).collect::<Vec<u8>>();
    const NULLS: i32 = i32::MIN;
    let lists: Vec<Vec<u8>> = vec![
        [words(&[NULLS + 3, 1, 0, -3]), vec![0b101]].concat(),
        [words(&[NULLS + 3, 18, 18, 34]), vec![0b101], b"asome longer text".to_vec()].concat(),
        [words(&[2]), [150i64, 200].map(i64::to_le_bytes).concat()].concat(),
        words(&[1, 1]),
        [words(&[2]), [0, f64::INFINITY.to_bits() + 1].map(u64::to_le_bytes).concat()].concat(),
        [words(&[1, 10]), b"{}".to_vec()].concat(),
        [words(&[1, 24]), 0xa0eebc999c0b4ef8bb6d6bb9bd380a11u128.to_be_bytes().to_vec()].concat(),
        [words(&[1, 20]), packed(0, 1, 0).unwrap()].concat(),
        [words(&[NULLS + 9, 1, 0, 0, 1, 1, 1, 1, 1, 1]), vec![0b1111_1101, 1]].concat(),
    ];
    for (column, expected) in lists.into_iter().enumerate() {
        assert_eq!(bytes(&reader, column, 0), Some(expected), "column {column}");
        let empty = [Some(words(&[0])), None, Some([words(&[NULLS + 1, 0]), vec![0]].concat())];
        assert_eq!(bytes(&reader, column, 1), empty[match column { 3 => 1, 8 => 2, _ => 0 }], "column {column}");
    }
    assert!(matches!(first("square").await, Err(Error::Value(text)) if text == "the column `x` in PostgreSQL has an array with several dimensions, and our lists only have one. As a text, it can be read, with `x::text` in `postgres_query`"));
    let odd = relations(&url, &["odd"]).await.unwrap().remove(0);
    let odd = schema(&odd.columns, 1, zone());
    assert_eq!((&odd.names[..], &odd.unsupported[0].reason[..]), (&["y".to_string()][..], "is a list of decimals with more than 18 digits, which isn't supported"));
}

/// Values that can't be read are errors that say which column it is.
#[tokio::test]
async fn wrong_values() {
    let Some(server) = &*SERVER else { return };
    let (url, mut connection) = database(server, "wrong", &[]).await;
    for (number, (ty, value, expected)) in [
        ("numeric(10, 2)", "NaN", "the column `Some \"x\"` in PostgreSQL has `NaN`"),
        ("numeric(30, 2)", "NaN", "has `NaN`"),
        ("numeric", "infinity", "has an infinite value"),
        ("numeric", "1.12345678901", "more digits after the point"),
        ("numeric", "1e35", "more digits than its type"),
        ("timestamp", "294247-06-01", "after the year 294246"),
        ("interval", "infinity", "an infinite interval"),
        ("interval", "300000 years", "an interval above 292,000 years"),
    ].into_iter().enumerate() {
        ask(&mut connection, &format!("CREATE TABLE t{number} (\"Some \"\"x\"\"\" {ty})")).await.unwrap();
        ask(&mut connection, &format!("INSERT INTO t{number} VALUES ('{value}')")).await.unwrap();
        let (snapshot, relation) = snapshot(&url, &format!("t{number}")).await;
        let error = rows(&snapshot, &everything(&relation)).await.unwrap_err();
        assert!(matches!(&error, Error::Value(text) if text.contains(expected)), "{ty}: {error}");
    }
}

#[tokio::test(flavor = "multi_thread")]
async fn ranges() {
    let Some(server) = &*SERVER else { return };
    let (url, mut connection) = database(server, "ranges", &[
        "CREATE TABLE large (id integer NOT NULL, filler text)",
        "INSERT INTO large SELECT n, repeat('x', n % 200) FROM generate_series(1, 600000) AS s(n)",
        "CREATE TABLE parts (id integer NOT NULL, p integer NOT NULL) PARTITION BY LIST (p)",
        "CREATE TABLE parts_0 PARTITION OF parts FOR VALUES IN (0)",
        "CREATE TABLE parts_1 PARTITION OF parts FOR VALUES IN (1, 2, 3)",
        "INSERT INTO parts SELECT n, n % 4 FROM generate_series(1, 400000) AS s(n)",
        "CREATE TABLE holes AS SELECT * FROM large",
        "DELETE FROM holes WHERE id % 300000 > 10",
        "CREATE TABLE empty (id integer)",
        "CREATE VIEW half AS SELECT id FROM large WHERE id % 2 = 0",
        "CREATE TABLE narrow ()",
        "INSERT INTO narrow SELECT FROM generate_series(1, 1000)",
    ]).await;
    for (table, count, most) in [("large", 600_000, CONNECTIONS), ("parts", 400_000, 1), ("holes", 22, CONNECTIONS), ("empty", 0, 1), ("half", 300_000, 1), ("narrow", 1000, 1)] {
        let (snapshot, relation) = snapshot(&url, table).await;
        let plan = everything(&relation);
        // The same again uses the connections that are there already.
        for _ in 0..2 {
            let rows = rows(&snapshot, &plan).await.unwrap();
            assert_eq!(rows.len(), count, "{table}");
            if table != "narrow" {
                assert_eq!(rows.iter().map(|(_, values)| &values[0]).collect::<BTreeSet<_>>().len(), count, "{table}");
            }
            assert!(rows.is_sorted_by(|a, b| a.0 < b.0), "{table}: each row has a place of its own");
            assert!(rows.last().is_none_or(|(place, _)| *place < 1 << 40));
            if table == "large" {
                let order = ask(&mut connection, "SELECT id FROM large ORDER BY ctid").await.unwrap();
                assert!(rows.iter().map(|(_, values)| &values[0]).eq(order.iter().map(|values| &values[0])), "places are in the order of the table");
            }
            assert_eq!(snapshot.connections(), most, "{table}");
        }
    }
    // What others do meanwhile makes no difference.
    let (before, relation) = snapshot(&url, "large").await;
    ask(&mut connection, "INSERT INTO large SELECT n, 'new' FROM generate_series(1, 300000) AS s(n)").await.unwrap();
    ask(&mut connection, "UPDATE large SET filler = 'other' WHERE id < 1000").await.unwrap();
    ask(&mut connection, "DELETE FROM large WHERE id % 10 = 5").await.unwrap();
    let rows = rows(&before, &everything(&relation)).await.unwrap();
    assert!(rows.len() == 600_000 && !rows.iter().any(|(_, values)| values[1].as_deref() == Some("other")));
}

/// Some programs in between have fewer connections to the server than we'd like, and let all others wait, for minutes. So we'd wait for ourselves.
#[tokio::test(flavor = "multi_thread")]
async fn small_pools() {
    let Some(server) = &*SERVER else { return };
    let (url, mut connection) = database(server, "pools", &["CREATE TABLE large AS SELECT n AS id, repeat('x', 100) AS filler FROM generate_series(1, 600000) AS s(n)", "ANALYZE large"]).await;
    for most in 1..=3 {
        let pool = small_pool(server.port, most).await;
        let url = url.replace(&server.port.to_string(), &pool.port.to_string()) + "?sslmode=disable";
        let all = async {
            // Another statement tries it again.
            for _ in 0..2 {
                let (snapshot, relation) = snapshot(&url, "large").await;
                let plan = everything(&relation);
                assert_eq!(rows(&snapshot, &plan).await.unwrap().len(), 600_000);
                assert_eq!(snapshot.connections(), most, "the next one doesn't ask for more");
                // Two at the same time, of which one may have to wait for the other.
                let (one, other) = tokio::join!(rows(&snapshot, &plan), rows(&snapshot, &plan));
                assert_eq!((one.unwrap().len(), other.unwrap().len()), (600_000, 600_000));
            }
            // Nobody waits for one that isn't there yet. And the snapshot is still there, also if nobody can be asked to stop.
            let (snapshot, relation) = snapshot(&url, "large").await;
            for _ in 0..2 {
                let mut scan = Scan::new(snapshot.clone(), everything(&relation));
                scan.next().await.unwrap().unwrap();
                scan.stop().await;
                assert_eq!(rows(&snapshot, &everything(&relation)).await.unwrap().len(), 600_000);
                pool.listens.abort();
            }
        };
        timeout(Duration::from_secs(20), all).await.unwrap_or_else(|_| panic!("it waits for itself with {most} connections"));
        until("nobody should wait anymore", async || pool.waiting.load(SeqCst) == 0).await;
    }
    until("all connections should be closed", async || value(&mut connection, "SELECT count(*) FROM pg_stat_activity WHERE datname = 'pools' AND pid <> pg_backend_pid()").await == "0").await;
}

/// If only a few rows are needed, there's a single connection, and it stops.
#[tokio::test(flavor = "multi_thread")]
async fn stopping_early() {
    let Some(server) = &*SERVER else { return };
    let (url, mut connection) = database(server, "stopping", &["CREATE TABLE large AS SELECT n AS id, repeat('x', 100) AS filler FROM generate_series(1, 1000000) AS s(n)", "CREATE VIEW slow AS SELECT id, pg_sleep(id / 1000)::text || filler AS nothing FROM large"]).await;
    let knows = Arc::new(Server::new(settings(&url)).unwrap());
    let (snapshot, mut relations) = Snapshot::open(knows.clone(), &[name("large")], CONNECTIONS).await.unwrap();
    let relation = relations.remove(0);
    let plan = everything(&relation);
    // Without knowing whether the first rows are enough, there's a single connection at first.
    let mut careful = (*plan).clone();
    careful.can_end_early = true;
    let mut scan = Scan::new(snapshot.clone(), Arc::new(careful));
    let part = scan.next().await.unwrap().unwrap();
    assert!(part.rows.len() > 100 && snapshot.connections() == 1);
    scan.stop().await;
    // Others can still be read, and see the same.
    assert_eq!(snapshot.connections(), 1);
    ask(&mut connection, "INSERT INTO large VALUES (0, 'new')").await.unwrap();
    assert_eq!(rows(&snapshot, &plan).await.unwrap().len(), 1_000_000);
    // Also if all of them have to stop, and nobody says so, on any thread.
    let mut scan = Scan::new(snapshot.clone(), plan.clone());
    for _ in 0..10 {
        scan.next().await.unwrap().unwrap();
    }
    std::thread::spawn(move || drop(scan)).join().unwrap();
    knows.settle().await;
    assert_eq!((snapshot.connections(), rows(&snapshot, &plan).await.unwrap().len()), (CONNECTIONS, 1_000_000));

    let (snapshot, relation) = self::snapshot(&url, "slow").await;
    let mut scan = Scan::new(snapshot, everything(&relation));
    // After this, there's only one row for each second.
    scan.next().await.unwrap().unwrap();
    let busy = "SELECT count(*) FROM pg_stat_activity WHERE query LIKE '%\"slow\"%' AND state = 'active' AND pid <> pg_backend_pid()";
    assert_eq!(value(&mut connection, busy).await, "1");
    scan.stop().await;
    until("the server should stop", async || value(&mut connection, busy).await == "0").await;
}

/// Somebody wants to change a table while we read it. They have to wait for us, and then everybody who comes later waits for them, also other connections of ours. The server can't see that as a deadlock.
#[tokio::test(flavor = "multi_thread")]
async fn changes_have_to_wait() {
    let Some(server) = &*SERVER else { return };
    let (url, mut connection) = database(server, "waiting", &["CREATE TABLE large AS SELECT n AS id, repeat('x', 100) AS filler FROM generate_series(1, 1000000) AS s(n)"]).await;
    let (snapshot, relation) = snapshot(&url, "large").await;
    let plan = everything(&relation);
    let mut scan = Scan::new(snapshot.clone(), plan.clone());
    let mut found = scan.next().await.unwrap().unwrap().rows.len();
    let change = tokio::spawn({
        let url = url.clone();
        async move { ask(&mut open(&url).await, "ALTER TABLE large ADD COLUMN more integer").await.map(|_| ()) }
    });
    until("somebody should wait", async || value(&mut connection, "SELECT count(*) FROM pg_locks WHERE NOT granted").await == "1").await;
    let everything = timeout(Duration::from_secs(20), async {
        while let Some(part) = scan.next().await.unwrap() {
            found += part.rows.len();
        }
        // The second time, connections are there already that haven't read it yet.
        rows(&snapshot, &plan).await.unwrap().len()
    });
    assert_eq!((everything.await.expect("it waits for itself"), found), (1_000_000, 1_000_000));
    assert!(!change.is_finished());
    drop((scan, snapshot));
    change.await.unwrap().unwrap();
}

/// A server that doesn't want as many connections, and one that has changed its tables.
#[tokio::test(flavor = "multi_thread")]
async fn unwilling_servers() {
    let Some(server) = &*SERVER else { return };
    let (url, mut connection) = database(server, "unwilling", &[
        "CREATE TABLE large AS SELECT n AS id, repeat('x', 100) AS filler FROM generate_series(1, 500000) AS s(n)",
        "CREATE USER two PASSWORD 'x' CONNECTION LIMIT 2",
        "GRANT SELECT ON large TO two",
    ]).await;
    let limited = format!("postgres://two@/unwilling?host={}&port={}&password=x", server.folder.display(), server.port);
    let (snapshot, relation) = snapshot(&limited, "large").await;
    assert_eq!(rows(&snapshot, &everything(&relation)).await.unwrap().len(), 500_000);
    // The server counts each new connection before it looks at the limit. So if three come at the same moment, it can refuse all of them, and the scan goes on with the first one.
    assert!((1..=2).contains(&snapshot.connections()), "{}", snapshot.connections());
    // Until the transactions are over, nobody can change the table.
    drop(snapshot);

    let (snapshot, relation) = self::snapshot(&url, "large").await;
    ask(&mut connection, "ALTER TABLE large ALTER COLUMN id TYPE bigint").await.unwrap();
    let error = rows(&snapshot, &everything(&relation)).await.unwrap_err();
    assert!(matches!(&error, Error::Table(text) if text.contains("somebody has changed the columns")), "{error}");
    drop(snapshot);
    let (snapshot, relation) = self::snapshot(&url, "large").await;
    ask(&mut connection, "DROP TABLE large").await.unwrap();
    assert!(matches!(rows(&snapshot, &everything(&relation)).await, Err(Error::Server(error)) if error.code == "42P01"));
}

/// Everything about the tables comes together with the login, and the first rows are one round trip later.
#[tokio::test(flavor = "multi_thread")]
async fn round_trips() {
    let Some(server) = &*SERVER else { return };
    let (url, _) = database(server, "trips", &["CREATE TABLE t AS SELECT n AS id FROM generate_series(1, 100) AS s(n)", "ANALYZE t", "CREATE TABLE u (x integer)"]).await;
    let proxy = Proxy::start(server.port, Duration::from_millis(10)).await;
    let url = url.replace(&server.port.to_string(), &proxy.port.to_string()) + "?sslmode=disable";
    let server = Arc::new(Server::new(settings(&url)).unwrap());
    // The second time, the connection is still there.
    for expected in [(1, 2), (0, 1)] {
        proxy.seen.take();
        let (snapshot, relations) = Snapshot::open(server.clone(), &[name("t"), name("public.u")], CONNECTIONS).await.unwrap();
        assert_eq!(proxy.seen.take(), expected);
        assert_eq!(rows(&snapshot, &everything(&relations[0])).await.unwrap().len(), 100);
        assert_eq!(proxy.seen.take(), (0, 1));
        drop(snapshot);
        // The connection stays open, and what ends the transaction would count for the next one.
        proxy.seen.answer().await;
    }
}
