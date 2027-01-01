//! Row groups that several threads work on. The parts are small here, and everybody who has nothing to do gets some, so that also happens with small files. All of it has to
//! be the same as with a single thread, also the order of the rows.
//!
//! `PARTS_SEED` and `PARTS_TABLES` choose the first table and how many there are.

use crate::{
    changes::Changes,
    common::*,
    nested::random_nested,
    parquet_writer::{Contents, write_nested},
    random_columns::{random_lists, random_small_column},
    random_files::InMemory,
    s3_server::Server,
};
use runtime::{Filtering, Options, QueryResult, S3Options, Type};
use parquet::{ParquetOptions, PartOptions, SkipOptions};
use std::{sync::Arc, time::Duration};

#[test]
fn same_as_with_one_thread() {
    let mut shared = 0;
    for seed in random::seeds("PARTS_SEED", "PARTS_TABLES", 60) {
        let random = &mut Random(seed);
        let most = *random.pick(&[300, 5000, 20_000]);
        let rows = 1 + random.below(most);
        let mut columns = vec![TestColumn::new("id", Type::Int64, (0..rows as i64).map(Some).collect(), false)];
        columns.extend((0..1 + random.below(3)).map(|i| random_small_column(i, rows, random)));
        let lists: Vec<_> = (0..random.below(2)).map(|i| random_lists(i, rows, random)).collect();
        let nested: Vec<_> = (0..random.below(2)).map(|i| random_nested(i, rows, 2, random)).collect();
        // A few files, most of them with several row groups.
        let ends: Vec<usize> = [vec![0], (0..random.below(3)).map(|_| random.below(rows)).collect(), vec![rows]].concat();
        let files: Vec<_> = ends.is_sorted().then_some(&ends[..]).unwrap_or(&[0, rows]).windows(2).map(|ends| {
            let file = write_nested(&columns, &lists, &nested, ends[0]..ends[1], Contents::Mixed, random, &mut Changes::default());
            Arc::new(file.bytes)
        }).collect();

        let filtering = *random.pick(&[Filtering::Adaptive, Filtering::First, Filtering::Together]);
        let engine = |threads: usize, parts: PartOptions, always: bool| {
            let mut engine = with_parquet(Options { threads, filtering, enough_known: 0, record: true, ..options() }, ParquetOptions { parts, skip: SkipOptions { always, ..Default::default() } });
            let table = engine.open_storage("parquet", &[], files.iter().map(|file| Arc::new(InMemory(file.clone())) as _).collect()).unwrap();
            engine.add("t", table);
            engine
        };
        let one = engine(1, PartOptions::default(), false);
        let several = engine(2 + random.below(5), PartOptions { rows: 64 * *random.pick(&[1, 10, 32, 100]), least: Duration::ZERO }, random.below(2) == 0);

        let names: Vec<String> = columns.iter().map(|column| column.name.clone()).chain(lists.iter().map(|list| list.values.name.clone())).chain(nested.iter().map(|column| column.name.clone())).collect();
        let (all, some) = (names.join(", "), random.pick(&names[1..]).clone());
        let (a, b) = (random.below(rows), random.below(rows));
        let queries = [
            format!("SELECT {all} FROM t"),
            format!("SELECT {all} FROM t WHERE id % 3 = 1 AND {some} IS NOT NULL"),
            format!("SELECT id, {some} FROM t WHERE id >= {a} LIMIT {b} OFFSET {}", a / 3),
            format!("SELECT {some}, id FROM t WHERE id % 7 <> 3 LIMIT {a}"),
            format!("SELECT string_agg(id::VARCHAR, ' ') FROM t WHERE id > {b}"),
            format!("SELECT id % 5 AS k, string_agg(id::VARCHAR, ' '), count({some}), first(id), last(id) FROM t GROUP BY k ORDER BY k"),
            format!("SELECT {some}, count(*), min(id), max(id) FROM t GROUP BY {some} ORDER BY min(id)"),
            format!("SELECT {all} FROM t WHERE id % 11 = 5 ORDER BY id DESC LIMIT 10"),
            format!("SELECT {all} FROM t ORDER BY {some}, id LIMIT {}", a.min(500)),
            format!("SELECT {all} FROM t QUALIFY row_number() OVER (PARTITION BY id % 100 ORDER BY id DESC) = 1 ORDER BY id"),
            format!("SELECT id, row_number() OVER () FROM t WHERE id < {b}"),
            format!("SELECT count(*), sum(t.id + o.id) FROM t JOIN t AS o ON t.id = o.id + {} WHERE t.id % 4 = 1", a % 100),
            format!("SELECT id FROM t WHERE id IN ({a}, {b}) OR {some} IS NULL"),
        ];
        for query in &queries {
            let expected = one.query(query).unwrap();
            // Who gets what depends on time.
            for _ in 0..3 {
                let result = several.query(query).unwrap();
                assert!(cells(&result) == cells(&expected), "{}PARTS_SEED={seed}: {query}", random::repeat());
                shared += result.record.iter().filter(|note| note.text.contains("parts of row groups went to")).count();
            }
        }
    }
    assert!(shared > 100, "only {shared} row groups were shared");
}

/// The same if a query starts before all files are open, which gives the parts their numbers as more files come.
#[test]
fn while_files_are_being_opened() {
    let (mut shared, mut waited) = (0, vec![]);
    for seed in random::seeds("PARTS_SEED", "PARTS_TABLES", 6) {
        let random = &mut Random(seed);
        let count = 20 + random.below(60);
        let sizes: Vec<usize> = (0..count).map(|_| *random.pick(&[1, 100, 2000, 6000])).collect();
        let ends: Vec<usize> = std::iter::once(0).chain(sizes.iter().scan(0, |end, size| { *end += size; Some(*end) })).collect();
        let rows = ends[count];
        let mut columns = vec![TestColumn::new("id", Type::Int64, (0..rows as i64).map(Some).collect(), false)];
        columns.push(random_small_column(0, rows, random));
        let files = ends.windows(2).enumerate().map(|(i, ends)| {
            (format!("part-{i:03}.parquet"), write_nested(&columns, &[], &[], ends[0]..ends[1], Contents::Mixed, random, &mut Changes::default()).bytes)
        });
        let server = Server::start(files.collect::<Vec<_>>().into_iter(), 10);
        let engine = |threads: usize, parts: PartOptions, starts_early: bool| {
            let s3 = S3Options { endpoint: Some(server.url.clone()), region: Some("here".into()), sign: false, ..Default::default() };
            with_parquet(Options { threads, starts_early, s3, record: true, ..options() }, ParquetOptions { parts, ..Default::default() })
        };
        let one = engine(1, PartOptions::default(), false);
        let several = engine(4, PartOptions { rows: 64 * *random.pick(&[1, 10, 32]), least: Duration::ZERO }, true);
        let (some, a) = (columns[1].name.clone(), random.below(rows));
        // The files come in any order, and so do their rows.
        for (query, limit) in [
            (format!("SELECT id, {some} FROM t WHERE id >= {a}"), Some(3000)),
            (format!("SELECT id, {some} FROM t WHERE id % 97 = 5"), Some(rows / 200)),
            ("SELECT id FROM t".into(), Some(rows / 2)),
            ("SELECT id FROM t WHERE id % 7 = 1".into(), None),
            (format!("SELECT count({some}), sum(id) FROM t WHERE id % 5 = 1"), None),
            (format!("SELECT {some}, count(*), min(id), max(id) FROM t GROUP BY {some}"), None),
        ] {
            let query = query.replace("FROM t", "FROM 's3://bucket/*.parquet'");
            let sorted = |result: &QueryResult| {
                let mut rows = cells(result);
                rows.sort();
                rows
            };
            let all = sorted(&one.query(&query).unwrap());
            let limited = limit.map_or(query.clone(), |limit| format!("{query} LIMIT {limit}"));
            for _ in 0..3 {
                let result = several.query(&limited).unwrap();
                let mut found = sorted(&result);
                let is_right = match limit {
                    Some(limit) => found.len() == limit.min(all.len()) && found.iter().all(|row| all.binary_search(row).is_ok()) && { found.dedup(); found.len() == limit.min(all.len()) },
                    None => found == all,
                };
                assert!(is_right, "{}PARTS_SEED={seed}: {limited}", random::repeat());
                let has = |text: &str| result.record.iter().any(|note| note.text.contains(text));
                shared += has("parts of row groups went to") as usize;
                waited.extend((!has("while others were still being searched for")).then(|| limited.clone()));
            }
        }
    }
    assert!(shared > 10 && waited.is_empty(), "row groups were only shared by {shared} queries, and these waited for all files: {waited:?}");
}
