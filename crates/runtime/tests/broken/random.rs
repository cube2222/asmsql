//! Random files with everything that the format allows, in which some numbers or bytes are replaced.

use crate::{
    changes::{Change, Changes, Number, To},
    common::{Random, TestColumn},
    nested::{NestedColumn, Node, random_nested},
    parquet_writer::{Contents, write_nested},
    random_columns::{ListColumn, random_column, random_lists, random_vectors},
};
use compiler::IntervalKind;
use runtime::{Filtering, Type};

pub struct File {
    /// What's broken.
    pub name: String,
    pub bytes: Vec<u8>,
    pub queries: Vec<String>,
    pub filtering: Filtering,
}

pub fn file(seed: u64) -> File {
    let mut random = Random(seed);
    let most = *random.pick(&[10, 300, 3000, 3000, 10_000]);
    let mut rows = random.below(most + 1);
    let mut columns = vec![TestColumn::new("id", Type::Int64, (0..rows as i64).map(Some).collect(), false)];
    columns.extend((0..1 + random.below(3)).map(|i| random_column(i, rows, &mut random)));
    if random.below(5) == 0 {
        let most = *random.pick(&[5, 1000, 1 << 40]);
        let values = (0..rows).map(|_| (random.below(9) > 0).then(|| random.below(most) as i64)).collect();
        columns.push(TestColumn::new("interval_1", Type::Interval(IntervalKind::Parts), values, true));
    }
    if random.below(4) == 0 {
        let len = *random.pick(&[1, 3, 12, 13, 16, 200, 3000]);
        let texts: Vec<String> = (0..*random.pick(&[1, 5, 100])).map(|_| (0..len).map(|_| *random.pick(&['\0', '\x01', 'a', 'b', '\x7f'])).collect()).collect();
        let values = (0..rows).map(|_| (random.below(9) > 0).then(|| random.below(texts.len()) as i64)).collect();
        columns.push(TestColumn { texts, ..TestColumn::new("bytes_1", Type::Blob, values, true) });
    }
    let mut lists: Vec<ListColumn> = (0..*random.pick(&[0, 0, 1, 1, 2])).map(|i| random_lists(i, rows, &mut random)).collect();
    let has_vectors = random.below(4) == 0;
    if has_vectors {
        // There are fewer of them if they're long.
        lists.push(random_vectors(rows, &mut random));
        rows = rows.min(lists.last().expect("it was just added").starts.len() - 1);
    }
    let nested: Vec<NestedColumn> = (0..*random.pick(&[0, 0, 1, 1, 2])).map(|i| {
        let depth = 1 + random.below(4);
        random_nested(i, rows, depth, &mut random)
    }).collect();
    let contents = if random.below(2) == 0 { Contents::Mixed } else { Contents::Exotic };

    // Find out first which numbers there are. Kinds that are rare are changed as often as others.
    let (writer_seed, mut found) = (random.next(), Changes::new(vec![]));
    write_nested(&columns, &lists, &nested, 0..rows, contents, &mut Random(writer_seed), &mut found);
    // Every now and then, nothing is wrong, which has to work twice as well.
    let count = *random.pick(&[0, 1, 1, 1, 1, 1, 1, 2, 3]);
    let changes: Vec<Change> = (0..count)
        .map(|_| {
            let (number, count) = *random.pick(&found.seen);
            // The first ones are more often read before everything stops.
            let nth = if random.below(2) == 0 { random.below(count) } else { random.below(count.min(3)) };
            Change { number, nth, to: another_value(number, &mut random) }
        })
        .collect();
    let mut file = write_nested(&columns, &lists, &nested, 0..rows, contents, &mut Random(writer_seed), &mut Changes::new(changes.clone()));
    let mut name = format!("seed {seed}, {changes:?}");
    if random.below(4) == 0 {
        for _ in 0..1 + random.below(3) {
            let (at, byte) = (random.below(file.bytes.len()), random.next() as u8);
            file.bytes[at] = byte;
            name += &format!(", byte {at} is {byte}");
        }
    }
    let mut types: Vec<Type> = columns.iter().map(|column| column.ty).collect();
    let mut names: Vec<String> = columns.into_iter().map(|column| column.name).collect();
    let structs: Vec<String> = nested.iter().map(|column| column.name.clone()).collect();
    let (mut fields, mut maps) = (vec![], vec![]);
    let lists: Vec<String> = lists.into_iter().map(|column| column.values.name).collect();
    let mut queries = vec![format!("SELECT {} FROM t", [&names[..], &lists, &structs].concat().join(", "))];
    for column in &nested {
        for (path, node) in column.node.paths() {
            let sql = path.iter().fold(column.name.clone(), |sql, name| format!("{sql}.\"{name}\""));
            match node {
                Node::Values(values) => {
                    names.push(sql);
                    types.push(values.ty);
                }
                _ => {
                    maps.extend(matches!(node, Node::Maps { .. }).then(|| sql.clone()));
                    fields.push(sql);
                }
            }
        }
    }
    let others = queries_for(&names, &types, &mut random);
    queries.extend((0..3).map(|_| random.pick(&others).clone()));
    let others: Vec<String> = lists.iter().flat_map(|name| queries_for_lists(name, &mut random)).collect();
    queries.extend((0..others.len().min(3)).map(|_| random.pick(&others).clone()));
    if has_vectors {
        queries.extend(["SELECT list_dot_product(v, v) FROM t", "SELECT id, list_distance(v, v) AS d FROM t WHERE id % 7 < 3 ORDER BY d DESC, id LIMIT 20"].map(str::to_string));
    }
    let others: Vec<String> = fields.iter().flat_map(|name| queries_for_fields(name, random.pick(&names).clone().as_str())).collect();
    queries.extend((0..others.len().min(3)).map(|_| random.pick(&others).clone()));
    let others: Vec<String> = maps.iter().flat_map(|name| queries_for_maps(name)).collect();
    queries.extend((0..others.len().min(3)).map(|_| random.pick(&others).clone()));
    File { name, bytes: file.bytes, queries, filtering: *random.pick(&[Filtering::First, Filtering::Together, Filtering::AnyOrder]) }
}

fn another_value(number: Number, random: &mut Random) -> To {
    let limits = [0, 1, -1, 2, 7, 8, i32::MAX as i64, i32::MIN as i64, u32::MAX as i64, i64::MAX, i64::MIN];
    match (number, random.below(8)) {
        (Number::Width | Number::DeltaWidth, 0..4) => To::Value(random.below(256) as i64),
        // Only these can be right.
        (Number::Encoding, 0..6) => To::Value(random.below(10) as i64),
        (Number::PageType | Number::PhysicalType | Number::CodecNumber | Number::Repetition, 0..6) => To::Value(random.below(8) as i64),
        (_, 0) => To::Value(*random.pick(&limits)),
        (_, 1) => To::Value(random.below(100) as i64),
        // As many bits as it takes to get anywhere.
        (_, 2 | 3) => To::Value((random.next() >> random.below(64)) as i64),
        (_, 4 | 5) => To::Plus(*random.pick(&[-1, 1, -8, 8, 64, 1000, 1 << 16, 1 << 20, 1 << 31, 1 << 32, -1 << 31])),
        (_, 6) => To::Plus(random.below(2000) as i64 - 1000),
        _ => To::Times(*random.pick(&[-1, 2, 10, 1000, 1 << 20])),
    }
}

/// Queries that do something else with the values of these columns, including everything that relies on what's known about them.
pub fn queries_for(names: &[String], types: &[Type], random: &mut Random) -> Vec<String> {
    let mut queries = vec!["SELECT count(*) FROM t".to_string()];
    for (name, ty) in names.iter().zip(types) {
        let other = random.pick(names);
        queries.extend([
            format!("SELECT CAST({name} AS VARCHAR) || CAST({other} AS VARCHAR) || '.' FROM t"),
            format!("SELECT {name}, count(*), min({other}), max(CAST({other} AS VARCHAR)) FROM t GROUP BY {name}"),
            format!("SELECT DISTINCT {name}, {other} FROM t"),
            format!("SELECT {name}, {other} FROM t ORDER BY {name}, {other} LIMIT 100"),
            format!("SELECT {name}, {other} FROM t ORDER BY {name} DESC, {other}"),
            format!("SELECT min({name}), max({name}), count({name}), count(DISTINCT {name}) FROM t"),
            format!("SELECT min({name}), max({name}), count({name}) FROM t"),
            format!("SELECT {name}, median(length(CAST({other} AS VARCHAR))) FROM t GROUP BY {name}"),
            format!("SELECT {name}, row_number() OVER (ORDER BY {name}, {other}), count(*) OVER (PARTITION BY {name} ORDER BY {other} ROWS BETWEEN 3 PRECEDING AND CURRENT ROW) FROM t"),
            format!("SELECT first_value({other}) OVER (PARTITION BY {name} ORDER BY {other}), lag({name}, 2) OVER (ORDER BY {name}, {other}) FROM t"),
            format!("SELECT count(*), min(t.{other}), max(other.{other}) FROM t JOIN t AS other ON t.{name} = other.{name}"),
            format!("SELECT count(*) FROM t WHERE {name} IN (SELECT {name} FROM t WHERE {other} IS NOT NULL)"),
            format!("SELECT {name} FROM t UNION ALL SELECT {name} FROM t"),
            format!("SELECT string_agg(CAST({name} AS VARCHAR), ',' ORDER BY {name}) FROM t"),
        ]);
        if names.iter().any(|name| name == "id") {
            let (a, b) = (random.below(3000), random.below(3000));
            queries.push(format!("SELECT {name}, {other} FROM t WHERE id IN ({a}, {b}, {}) OR id BETWEEN {b} AND {}", a / 2, b + 5));
        }
        match ty {
            Type::Boolean => queries.push(format!("SELECT count(*) FROM t WHERE {name}")),
            Type::Date | Type::Timestamp | Type::TimestampNs => queries.extend([
                format!("SELECT year({name}), month({name}), count(*) FROM t GROUP BY 1, 2"),
                format!("SELECT date_trunc('month', {name}) FROM t"),
                format!("SELECT strftime({name}, '%Y-%m-%d %H:%M:%S.%f, %B'), dayname({name}), CAST({name} - TIMESTAMP '2000-01-01' AS VARCHAR) FROM t"),
            ]),
            Type::Time | Type::TimeNs => queries.extend([
                format!("SELECT extract(hour FROM {name}), extract(minute FROM {name}), count(*) FROM t GROUP BY 1, 2"),
                format!("SELECT {name} + INTERVAL '5 hours', DATE '2024-01-01' + {name}, strftime({name}, '%H:%M:%S.%f %p'), CAST({name} AS VARCHAR) || '!' FROM t"),
            ]),
            Type::Interval(_) => queries.extend([
                format!("SELECT TIMESTAMP '2024-01-31' + {name}, {name} + INTERVAL '1 month', extract(day FROM {name}), extract(hour FROM {name}) FROM t"),
                format!("SELECT count(*) FROM t WHERE {name} > INTERVAL '1 year 2 days'"),
            ]),
            Type::Text => queries.extend([
                format!("SELECT upper({name}), length({name}), substring({name}, 2, 5), reverse({name}) FROM t"),
                format!("SELECT count(*) FROM t WHERE {name} LIKE '%a_b%' OR {name} ILIKE 'ß%'"),
                format!("SELECT regexp_replace({name}, '(\\w+) ', '\\1-') FROM t"),
                format!("SELECT {name} FROM t WHERE {name} > 'b' AND {name} <> ''"),
            ]),
            Type::Blob => queries.extend([
                format!("SELECT length({name}), hex({name}), md5({name}), substring({name}, 2, 5), {name} || {name} FROM t"),
                format!("SELECT count(*) FROM t WHERE {name} = 'a' OR {name} > 'ab'"),
                format!("SELECT decode({name}) FROM t WHERE {name} IN ('a', X'000000')"),
            ]),
            Type::Json => queries.extend([format!("SELECT {name}->>'$', {name}->'a', {name}->0 FROM t"), format!("SELECT TRY_CAST({name} AS INTEGER) FROM t")]),
            Type::Float32 | Type::Float64 => queries.push(format!("SELECT count(*) FROM t WHERE {name} / 2 > 1")),
            _ => queries.extend([format!("SELECT sum({name}), avg({name}) FROM t"), format!("SELECT {name} + 1, {name} * 2 FROM t WHERE {name} > 5")]),
        }
    }
    queries
}

fn queries_for_lists(name: &str, random: &mut Random) -> Vec<String> {
    let (a, b, place) = (random.below(3000), random.below(3000), random.below(9) as i64 - 3);
    vec![
        format!("SELECT len({name}), {name} IS NULL, {name}[{place}], {name}[2:{place}] FROM t"),
        format!("SELECT id, CAST({name} AS VARCHAR) || '.' FROM t WHERE id IN ({a}, {b}, {}) OR id BETWEEN {b} AND {}", a / 2, b + 5),
        format!("SELECT id, unnest({name}) FROM t"),
        format!("SELECT v, count(*), min(id) FROM t, unnest({name}) u(v) GROUP BY v"),
        format!("SELECT {name}, count(*) FROM t GROUP BY {name}"),
        format!("SELECT {name} FROM t ORDER BY {name} DESC, id LIMIT 100"),
        format!("SELECT count(*) FROM t JOIN t AS other ON t.{name} = other.{name}"),
        format!("SELECT count(*) FROM t WHERE {name} IS NOT NULL"),
        format!("SELECT array_agg({name}[1] ORDER BY id) FROM t"),
        // These don't need the lists, only some of their values.
        format!("SELECT id, {name}[1], {name}[-1], {name}[{place}] FROM t"),
        format!("SELECT id, {name}[id % 7 - 3] FROM t WHERE id % 5 <> 2"),
        format!("SELECT {name}[2], count(*) FROM t WHERE id > {a} GROUP BY 1"),
        format!("SELECT list_filter({name}, lambda x, i: {name}[i] IS NOT NULL) FROM t"),
    ]
}

fn queries_for_maps(name: &str) -> Vec<String> {
    vec![
        format!("SELECT map_keys({name})[2], map_values({name}), cardinality({name}) FROM t"),
        format!("SELECT {name}[map_keys({name})[1]], {name}[map_keys({name})[-1]] FROM t"),
        format!("SELECT id, unnest(map_keys({name})), unnest(map_values({name})) FROM t"),
        format!("SELECT unnest(map_entries({name})) AS e, count(*) FROM t GROUP BY e"),
        format!("SELECT map_concat({name}, {name}), map_from_entries(map_entries({name})) FROM t"),
    ]
}

/// Queries for a struct, or for a list that's in one.
fn queries_for_fields(name: &str, other: &str) -> Vec<String> {
    vec![
        format!("SELECT {name} IS NULL, count(*), count({name}), count({other}) FROM t GROUP BY 1"),
        format!("SELECT {name}, count(*) FROM t GROUP BY {name}"),
        format!("SELECT id, {name} FROM t ORDER BY {name} DESC, id LIMIT 100"),
        format!("SELECT count(*), max({other}) FROM t WHERE {name} IS NOT NULL"),
        format!("SELECT count(DISTINCT {name}), max({name}) FROM t"),
        format!("SELECT count(*) FROM t JOIN t AS other ON t.{name} = other.{name}"),
        format!("SELECT CAST({name} AS VARCHAR) || '.' FROM t WHERE {other} IS NOT NULL"),
        format!("SELECT to_json({name}), {other} FROM t"),
        format!("SELECT lag({name}) OVER (ORDER BY id) FROM t"),
    ]
}
