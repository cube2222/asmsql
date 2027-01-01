//! How long it takes to find a few rows, on one core and without any IO:
//!
//! ```sh
//! ALONE=1 scripts/heavy.sh cargo bench -p vortex --bench conditions -- lineitem.vortex l_partkey=12345 l_orderkey=3000000 "l_shipdate<8100"
//! ```
//!
//! First which rows can match, going by the zones. Then going through the column for these rows, with and without leaving out pieces. After that comes the engine's own filter, which is measured over
//! the same column in memory. It's negative if the engine knows already that nothing matches.

#[path = "../tests/common/mod.rs"]
#[allow(dead_code)]
mod common;

use common::{Limited, block_on};
use extension::{BoxFuture, ColumnType, Comparison, Condition, End, FileBytes, Storage, Values, Zone};
use runtime::{Engine, MemoryColumn, MemoryTable, Options};
use std::{hint::black_box, io, ops::Range, sync::Arc, time::Instant};
use vortex::{Conditions, VortexFile};

struct InMemory(Arc<Vec<u8>>);

impl Storage for InMemory {
    fn name(&self) -> String {
        "a file".into()
    }

    fn read_end(&self, len: usize) -> BoxFuture<io::Result<End>> {
        let end = End { size: self.0.len() as u64, bytes: self.0[self.0.len().saturating_sub(len)..].to_vec().into() };
        Box::pin(async { Ok(end) })
    }

    fn read(&self, _: Vec<(Range<u64>, Vec<u8>)>) -> BoxFuture<io::Result<Vec<Vec<u8>>>> {
        unreachable!("everything is in memory")
    }

    fn cached(&self, range: Range<u64>, _padding: usize) -> Option<FileBytes> {
        Some(FileBytes::Shared(self.0.clone(), range.start as usize..range.end as usize))
    }
}

/// The shortest of several times, in µs.
fn best(mut run: impl FnMut()) -> f64 {
    run();
    (0..30).map(|_| { let start = Instant::now(); run(); start.elapsed().as_secs_f64() * 1e6 }).fold(f64::MAX, f64::min)
}

fn main() {
    let arguments: Vec<String> = std::env::args().skip(1).filter(|argument| argument != "--bench").collect();
    let [path, conditions @ ..] = &arguments[..] else { return println!("Which file?") };
    let mut bytes = std::fs::read(path).unwrap();
    // What can be read after the end.
    bytes.reserve(64);
    let bytes = Arc::new(bytes);
    let open = || block_on(VortexFile::open(Arc::new(InMemory(bytes.clone())), Zone::utc())).unwrap();
    let file = open();
    let memory = Limited::new(1 << 40);
    println!("{} rows\n\n{:28} {:>10} {:>12} {:>12} {:>12} {:>12} {:>12}", file.rows(), "in µs", "zones", "rows left", "column", "pieces left", "filter", "all rows");
    for text in conditions {
        let at = text.find(['=', '<', '>']).expect("such as x=5");
        let (name, op) = (&text[..at], match &text[at..=at] { "=" => Comparison::Eq, "<" => Comparison::Lt, _ => Comparison::Gt });
        let column = file.schema().names.iter().position(|other| other == name).expect("it has this column");
        let ty = file.schema().facts.columns[column].ty;
        let all = [Condition { column, op, constant: text[at + 1..].parse().unwrap() }];
        let conditions = Conditions { numbers: &all, ..Conditions::default() };
        // Zones stay with their file, so each time it has to be opened again.
        let needed = || {
            let file = open();
            block_on(file.read_zones(&[column], &memory)).unwrap();
            file.needed_rows(0..file.rows(), &conditions)
        };
        let zones = best(|| _ = black_box(needed()));
        let needed = needed();
        let fetched = block_on(file.read(&[column], 0..file.rows())).unwrap();
        let read = |rows: &[Range<usize>], conditions: Conditions, mut then: &mut dyn FnMut(&[i64])| {
            let scan = file.scan(&fetched, &memory).only(conditions);
            for rows in rows {
                let mut batches = scan.batches(&[(column, ty)], rows.clone());
                while let Some(mut batch) = batches.next() {
                    let count = batch.rows().len();
                    let Values::Rows(values) = black_box(batch.read(0, None).unwrap().unwrap()) else { panic!("only numbers can have conditions here") };
                    if ty.stored() == ColumnType::Int64 { then(unsafe { std::slice::from_raw_parts(values.values.cast(), count) }) }
                }
            }
            _ = &mut then;
        };
        let nothing = &mut |_: &[i64]| {};
        let without = best(|| read(&needed, Conditions::default(), nothing));
        let nothing = &mut |_: &[i64]| {};
        let with = best(|| read(&needed, conditions, nothing));
        let nothing = &mut |_: &[i64]| {};
        let everything = best(|| read(&[0..file.rows()], Conditions::default(), nothing));
        let mut values = vec![];
        read(&[0..file.rows()], Conditions::default(), &mut |batch| values.extend(batch));
        let filter = (!values.is_empty()).then(|| {
            // This reads the same from memory, and hardly has to do anything else.
            let mut engine = Engine::new(Options { threads: 1, ..Options::default() }).with_format(parquet::ParquetFormat::default());
            engine.add("m", MemoryTable::new(vec![("x".into(), MemoryColumn::int64(&values)), ("y".into(), MemoryColumn::int64(&values))]));
            let time = |sql: &str| best(|| _ = black_box(engine.query(sql).unwrap()));
            time(&format!("SELECT sum(y) FROM m WHERE x {} {}", &text[at..=at], all[0].constant)) - time("SELECT bit_xor(x) FROM m")
        });
        println!("{text:28} {zones:10.0} {:12} {without:12.0} {with:12.0} {:>12} {everything:12.0}", needed.iter().map(|rows| rows.len()).sum::<usize>(), filter.map_or("-".into(), |time| format!("{time:.0}")));
    }
}
