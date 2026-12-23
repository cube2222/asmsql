//! Awkward queries written as lists of loops, checked against DuckDB.
//! `cargo test --test loops -- --nocapture --test-threads 1` prints the lists.

use poc::{duck, loops::{Bin::*, Cell, Input::*, Listing, Loop, Op, State, Step::{self, *}, Table}};
use std::rc::Rc;

/// `a`, `b`, `k`, `big` are integers of different sizes. `b` is sometimes 0, and `k` has duplicates.
const DATA: &str = "(SELECT i, (i * 7919 % 1000)::int AS a, (i % 7)::tinyint AS b, (i * 31 % 40)::smallint AS k,
    i * 1000003 AS big, ['', 'x', 'red', 'blue'][1 + i % 4] AS name,
    ['http://google.com/', 'http://a.b/', 'https://x.y/google'][1 + i % 3] || i AS url
    FROM range(1000) r(i))";

fn table(filter: &str) -> Table {
    let ints = ["i", "a", "b", "k", "big"];
    let mut table = Table::new();
    for row in duck::query(None, &format!("SELECT i, a, b, k, big, name, url FROM {DATA} WHERE {filter} ORDER BY i")) {
        for (name, cell) in ints.into_iter().zip(&row) {
            table.entry(name).or_default().push(Cell::Int(cell.parse().unwrap()));
        }
        for (name, cell) in ["name", "url"].into_iter().zip(&row[5..]) {
            table.entry(name).or_default().push(Cell::Str(Rc::from(cell.as_str())));
        }
    }
    table
}

fn expect(sql: &str) -> Vec<Vec<i64>> {
    duck::query(None, &sql.replace("$t", DATA)).iter().map(|r| r.iter().map(|c| c.parse().unwrap()).collect()).collect()
}

fn run(name: &str, state: &mut State, ops: &[Op], table: &Table) {
    println!("\n{name}\n{}", Listing(ops));
    state.run(ops, table).unwrap();
}

fn on_batch(rows_per_step: usize, steps: Vec<Step>) -> Op {
    Op::Loop(Loop { input: Batch, rows_per_step, steps })
}

fn on_buffer(buffer: &'static str, rows_per_step: usize, steps: Vec<Step>) -> Op {
    Op::Loop(Loop { input: Buffer(buffer), rows_per_step, steps })
}

fn col(out: &'static str) -> Step {
    Column { out, column: out, at: None }
}

fn col_at(out: &'static str, at: &'static str) -> Step {
    Column { out, column: out, at: Some(at) }
}

fn int(out: &'static str, value: i64) -> Step {
    Const { out, value: Cell::Int(value) }
}

fn bin(out: &'static str, op: poc::loops::Bin, a: &'static str, b: &'static str) -> Step {
    Binary { out, op, a, b, only: None }
}

/// The same query as one masked loop and as two loops with a buffer of row numbers in between.
#[test]
fn filter_and_sum() {
    let expected = expect("SELECT sum(big), count(*) FROM $t WHERE a < 300");
    let masked = vec![on_batch(8, vec![
        col("a"), int("limit", 300), bin("pass", Lt, "a", "limit"), Keep("pass"), SkipIfNone,
        col("big"), Sum { into: "sum", value: "big" }, Count { into: "count" },
    ])];
    let compact = vec![
        on_batch(8, vec![
            col("a"), int("limit", 300), bin("pass", Lt, "a", "limit"), Keep("pass"),
            RowNumber("row"), Append { buffer: "passed", fields: vec!["row"] },
        ]),
        on_buffer("passed", 4, vec![Field { out: "row", field: 0 }, col_at("big", "row"), Sum { into: "sum", value: "big" }, Count { into: "count" }]),
    ];
    for (name, ops) in [("filter, masked", masked), ("filter, compact", compact)] {
        let mut state = State::default();
        run(name, &mut state, &ops, &table("true"));
        assert_eq!(vec![vec![state.sums["sum"], state.sums["count"]]], expected);
    }
}

#[test]
fn string_filter_and_group_by() {
    let ops = vec![
        // The cheap filter runs with SIMD, and strings one row at a time.
        on_batch(8, vec![
            col("a"), int("limit", 900), bin("pass", Lt, "a", "limit"), Keep("pass"),
            RowNumber("row"), Append { buffer: "passed", fields: vec!["row"] },
        ]),
        Op::MakeRoom { table: "groups" },
        on_buffer("passed", 1, vec![
            Field { out: "row", field: 0 },
            col_at("name", "row"), Const { out: "empty", value: Cell::Str("".into()) }, bin("named", Ne, "name", "empty"), Keep("named"), SkipIfNone,
            col_at("url", "row"), Like { out: "match", value: "url", needle: "google" }, Keep("match"), SkipIfNone,
            CountGroup { table: "groups", key: "name" },
        ]),
    ];
    let mut state = State::default();
    run("string filter and GROUP BY", &mut state, &ops, &table("true"));
    let expected = duck::query(None, &format!(
        "SELECT name, count(*) FROM {DATA} WHERE a < 900 AND name <> '' AND url LIKE '%google%' GROUP BY name ORDER BY name"));
    let mut actual: Vec<_> = state.groups["groups"].iter().map(|(k, n)| {
        let Cell::Str(k) = k else { panic!() };
        vec![k.to_string(), n.to_string()]
    }).collect();
    actual.sort();
    assert_eq!(actual, expected);
}

#[test]
fn join_with_several_matches_per_row() {
    let build = vec![on_batch(1, vec![col("k"), col("a"), Insert { table: "join", key: "k", payload: "a" }])];
    let probe = vec![
        on_batch(8, vec![
            col("k"), int("limit", 30), bin("pass", Lt, "k", "limit"), Keep("pass"), SkipIfNone, col("big"),
            ChainHead { out: "entry", table: "join", key: "k" }, int("end", -1), bin("found", Ne, "entry", "end"), Keep("found"),
            Append { buffer: "pending", fields: vec!["k", "big", "entry"] },
        ]),
        // Each round follows every chain by one entry, so a round never produces more than a batch.
        Op::Repeat { until_empty: "pending", body: vec![
            on_buffer("pending", 8, vec![
                Field { out: "k", field: 0 }, Field { out: "big", field: 1 }, Field { out: "entry", field: 2 },
                ChainEntry { key: "build_k", payload: "a", next: "next", table: "join", entry: "entry" },
                bin("same", Eq, "k", "build_k"), int("zero", 0), int("one", 1),
                Select { out: "n", mask: "same", yes: "one", no: "zero" }, Sum { into: "count", value: "n" },
                bin("product", Mul, "big", "a"), Select { out: "product", mask: "same", yes: "product", no: "zero" }, Sum { into: "sum", value: "product" },
                int("end", -1), bin("more", Ne, "next", "end"), Keep("more"),
                Append { buffer: "pending", fields: vec!["k", "big", "next"] },
            ]),
        ] },
    ];
    let mut state = State::default();
    run("join, build side", &mut state, &build, &table("i % 3 = 0"));
    run("join, probe side", &mut state, &probe, &table("true"));
    let expected = expect("SELECT sum(p.big * b.a)::bigint, count(*) FROM $t p JOIN (SELECT * FROM $t WHERE i % 3 = 0) b ON p.k = b.k WHERE p.k < 30");
    assert_eq!(vec![vec![state.sums["sum"], state.sums["count"]]], expected);
}

/// The division must only run for rows that take its branch, or it would fail.
#[test]
fn case_with_an_expression_that_can_fail() {
    let ops = |guard| vec![on_batch(8, vec![
        col("a"), col("b"), int("zero", 0), bin("nonzero", Ne, "b", "zero"),
        Binary { out: "ratio", op: Div, a: "a", b: "b", only: guard },
        Select { out: "value", mask: "nonzero", yes: "ratio", no: "a" }, Sum { into: "sum", value: "value" },
    ])];
    let mut state = State::default();
    run("CASE", &mut state, &ops(Some("nonzero")), &table("true"));
    assert_eq!(vec![vec![state.sums["sum"]]], expect("SELECT sum(CASE WHEN b <> 0 THEN a // b ELSE a END) FROM $t"));
    assert!(State::default().run(&ops(None), &table("true")).is_err());
}

/// 1, 2 and 8-byte columns. The narrow ones are filtered 16 rows at a time.
#[test]
fn mixed_widths() {
    let ops = vec![
        on_batch(16, vec![
            col("b"), int("three", 3), bin("b_ok", Eq, "b", "three"), Keep("b_ok"), SkipIfNone,
            col("k"), int("limit", 20), bin("k_ok", Lt, "k", "limit"), Keep("k_ok"),
            RowNumber("row"), Append { buffer: "passed", fields: vec!["row"] },
        ]),
        on_buffer("passed", 2, vec![Field { out: "row", field: 0 }, col_at("big", "row"), Sum { into: "sum", value: "big" }]),
    ];
    let mut state = State::default();
    run("mixed widths", &mut state, &ops, &table("true"));
    assert_eq!(vec![vec![state.sums["sum"]]], expect("SELECT sum(big) FROM $t WHERE b = 3 AND k < 20"));
}

#[test]
fn limit() {
    let ops = vec![
        on_batch(8, vec![
            col("a"), int("limit", 100), bin("pass", Lt, "a", "limit"), Keep("pass"),
            RowNumber("row"), Append { buffer: "passed", fields: vec!["row"] },
        ]),
        Op::Claim { limit: "limit 10", buffer: "passed" },
        on_buffer("passed", 4, vec![Field { out: "row", field: 0 }, col_at("i", "row"), col_at("a", "row"), Output(vec!["i", "a"])]),
    ];
    let mut state = State::default();
    state.limits.insert("limit 10", 10);
    run("LIMIT", &mut state, &ops, &table("true"));
    let actual: Vec<Vec<i64>> = state.output.iter().map(|r| r.iter().map(Cell::int).collect()).collect();
    assert_eq!(actual, expect("SELECT i, a FROM $t WHERE a < 100 ORDER BY i LIMIT 10"));
    assert!(state.batches < 5, "the pipeline should stop early");
}
