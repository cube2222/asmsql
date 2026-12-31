//! How long decoding a value takes, for each column with numbers, on one core and without any IO:
//!
//! ```sh
//! ALONE=1 scripts/heavy.sh cargo bench -p vortex -- lineitem.vortex [lineitem.parquet] [columns...]
//! ```
//!
//! With a Parquet file that has the same values, it's compared with our engine: the time for `sum(x)`, without what the same takes over a table in memory.

use extension::{BATCH, BoxFuture, ColumnType, Compiled, End, FileBytes, Memory, Storage, Type, Zone};
use runtime::{Engine, MemoryColumn, MemoryTable, Options};
use std::{
    hint::black_box,
    io,
    ops::Range,
    pin::pin,
    sync::Arc,
    task::{Context, Poll, Waker},
};
use vortex::{PART, VortexFile};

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

struct Unlimited;

impl Memory for Unlimited {
    fn take(&self, _: usize) -> extension::Result<()> {
        Ok(())
    }

    fn give_back(&self, _: usize) {}
}

fn block_on<T>(future: impl Future<Output = T>) -> T {
    let Poll::Ready(result) = pin!(future).poll(&mut Context::from_waker(Waker::noop())) else { panic!("there's nothing to wait for") };
    result
}

/// How much time all threads have used so far, in ns.
fn cpu_time() -> f64 {
    let mut time = libc::timespec { tv_sec: 0, tv_nsec: 0 };
    unsafe { libc::clock_gettime(libc::CLOCK_PROCESS_CPUTIME_ID, &mut time) };
    time.tv_sec as f64 * 1e9 + time.tv_nsec as f64
}

/// The shortest of several times.
fn best(mut run: impl FnMut()) -> f64 {
    let once = |run: &mut dyn FnMut()| {
        let start = cpu_time();
        run();
        cpu_time() - start
    };
    let first = once(&mut run);
    // About a fifth of a second for each.
    let times = (2e8 / first).clamp(3.0, 200.0) as usize;
    (0..times).map(|_| once(&mut run)).fold(first, f64::min)
}

fn main() {
    let arguments: Vec<String> = std::env::args().skip(1).filter(|argument| argument != "--bench").collect();
    let (files, wanted): (Vec<_>, Vec<_>) = arguments.iter().partition(|argument| argument.contains('.'));
    let Some(path) = files.iter().find(|path| path.ends_with(".vortex")) else { return println!("Which file?") };
    let mut bytes = std::fs::read(path).unwrap();
    let size = bytes.len();
    // What can be read after the end.
    bytes.reserve(64);
    let file = block_on(VortexFile::open(Arc::new(InMemory(Arc::new(bytes))), Zone::utc())).unwrap();
    let mut engine = Engine::new(Options { threads: 1, time_zone: Zone::utc(), ..Options::default() });
    if let Some(path) = files.iter().find(|path| path.ends_with(".parquet")) {
        let table = engine.open(&[path]).unwrap();
        engine.add("t", table);
    }
    println!("{} MB, {} rows\n\n{:28} {:>10} {:>10} {:>10} {:>10} {:>10} {:>12}", size / 1_000_000, file.rows(), "column", "ns/value", "in parts", "one in 50", "Parquet", "kernels", "compiled, µs");
    let mut all_compiled = Compiled::default();
    let columns = &file.schema().facts.columns;
    for (number, column) in columns.iter().enumerate() {
        let name = &file.schema().names[number];
        if column.ty.stored() == ColumnType::Text || !wanted.is_empty() && !wanted.contains(&name) {
            continue;
        }
        let fetched = block_on(file.read(&[number], 0..file.rows())).unwrap();
        let before = Compiled::so_far();
        // In parts of so many rows, which is what threads do.
        let decode = |part: usize| {
            let scan = file.scan(&fetched, &Unlimited);
            for start in (0..file.rows()).step_by(part) {
                let mut batches = scan.batches(&[(number, column.ty)], start..start + part);
                while let Some(mut batch) = batches.next() {
                    black_box(batch.all(0).unwrap());
                }
            }
        };
        let time = best(|| decode(file.rows())) / file.rows() as f64;
        let compiled = Compiled::so_far().since(before);
        let in_parts = best(|| decode(PART)) / file.rows() as f64;
        // One row in 50, for each of these.
        let some: Vec<u32> = (0..BATCH as u32).filter(|row| row.wrapping_mul(0x9e37_79b9) >> 16 < 65_536 / 50).collect();
        let few = best(|| {
            let scan = file.scan(&fetched, &Unlimited);
            let mut batches = scan.batches(&[(number, column.ty)], 0..file.rows() / BATCH * BATCH);
            while let Some(mut batch) = batches.next() {
                black_box(batch.some(0, &some).unwrap());
            }
        }) / (file.rows() / BATCH * some.len()).max(1) as f64;
        all_compiled = Compiled { kernels: all_compiled.kernels + compiled.kernels, time: all_compiled.time + compiled.time };
        let has_parquet = files.iter().any(|path| path.ends_with(".parquet"));
        let parquet = (has_parquet && !column.bounds.nullable && !column.ty.is_time_of_day()).then(|| {
            let mut values = vec![];
            let scan = file.scan(&fetched, &Unlimited);
            let mut batches = scan.batches(&[(number, column.ty)], 0..file.rows());
            while let Some(mut batch) = batches.next() {
                let (count, batch) = (batch.rows().len(), batch.all(0).unwrap());
                values.extend((0..count).map(|row| unsafe { if column.ty.stored() == ColumnType::Int32 { batch.values.cast::<i32>().add(row).read_unaligned() as i64 } else { batch.values.cast::<i64>().add(row).read_unaligned() } }));
            }
            engine.add("m", MemoryTable::new(vec![(name.clone(), MemoryColumn::typed(column.ty, &values))]));
            parquet(&engine, name, column.ty, file.rows())
        }).flatten();
        println!("{name:28} {time:10.3} {in_parts:10.3} {few:10.3} {:>10} {:10} {:12}", parquet.map_or("-".into(), |time| format!("{time:.3}")), compiled.kernels, compiled.time.as_micros());
    }
    println!("{:72} {:10} {:12}", "together", all_compiled.kernels, all_compiled.time.as_micros());
}

/// The same for our engine over Parquet.
fn parquet(engine: &Engine, name: &str, ty: Type, rows: usize) -> Option<f64> {
    if !matches!(ty, Type::Int32 | Type::Int64 | Type::Float32 | Type::Float64 | Type::Decimal { .. } | Type::Small(_)) {
        return None;
    }
    let sum = |table: &str| {
        let query = format!("SELECT sum(\"{name}\") FROM {table}");
        engine.query(&query).unwrap();
        best(|| _ = black_box(engine.query(&query).unwrap())) / rows as f64
    };
    Some(sum("t") - sum("m"))
}
