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
};
use runtime::{Engine, Filtering, Options, PartOptions, SkipOptions, Type};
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
            let mut engine = Engine::new(Options { threads, parts, filtering, enough_known: 0, record: true, skip: SkipOptions { always, ..Default::default() }, ..options() });
            let table = engine.open_storage(files.iter().map(|file| Arc::new(InMemory(file.clone())) as _).collect()).unwrap();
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
