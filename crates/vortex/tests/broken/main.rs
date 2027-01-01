//! Files that nobody should trust. Reading a broken file may return anything or an error, but it must never use memory that isn't ours, run forever, panic, or crash the process.
//!
//! All files are read in another process, which can crash. There, every larger buffer is next to memory that can't be accessed. Everything is read twice, and before the second time, this memory moves
//! to the other side of the buffers, and new memory is filled with something else. If the results are different then, they came from outside of the file. The same is done for
//! [Parquet files](../../../runtime/tests/broken/main.rs).
//!
//! - [`every_number`] changes each number that says something about a file from `tests/files`, one after the other, to several others.
//! - [`random_changes`] changes random bytes, also those of the values, and cuts files off.
//! - [`handmade`] has files that say something that no official writer would.
//!
//! The last ones, and some of the random ones, are also read by queries.
//!
//! `BROKEN_FILE` only uses the files with this in their name, `BROKEN_SEED` and `BROKEN_FILES` are for the random ones, and with `BROKEN_ALL`, it's not only a part of all changes.

#[path = "../common/mod.rs"]
#[allow(dead_code)]
mod common;
#[path = "../../src/flat.rs"]
#[allow(dead_code)]
mod flat;
mod handmade;
mod model;

use common::{Limited, block_on, file, files};
use extension::{Bytes, Column, ColumnBatch, ColumnType, Comparison, Condition, Error, KeyCondition, ListPart, ListQuestion, TEXT_SLACK, TextCondition, TextKeyCondition, TextPattern, TextRange, Type, Zone};
use handmade::HANDMADE;
use model::Model;
use random::guard::{self, Side, TOO_MUCH_MEMORY};
use runtime::{Engine, Options};
use std::{
    collections::BTreeMap,
    env::var,
    hash::{DefaultHasher, Hash, Hasher},
    os::unix::process::ExitStatusExt,
    panic::{AssertUnwindSafe, catch_unwind, set_hook, take_hook},
    process::{Command, Stdio},
    sync::{
        Arc, Mutex,
        atomic::{AtomicUsize, Ordering::Relaxed},
    },
};
use vortex::{Conditions, Pattern, VortexFile, VortexFormat};

#[global_allocator]
static ALLOCATOR: guard::Guard = guard::Guard;

/// How many processes run at the same time.
const PROCESSES: usize = 3;

/// How many seconds of CPU time reading a file once may take, together with all queries over it.
const TIME_LIMIT: u32 = if cfg!(debug_assertions) { 60 } else { 10 };

/// The most memory that reading a file may take.
const MEMORY: usize = 256 << 20;

/// What starts the lines that are for the parent.
const MARK: &str = "@ ";

// ---- The changes ----

/// Numbers that could be wrong instead of this one.
fn others(number: u64, size: usize) -> Vec<u64> {
    let most = if size == 8 { u64::MAX } else { (1 << (8 * size)) - 1 };
    let first_bit = most / 2 + 1;
    let mut others = vec![0, 1, 2, 7, 11, 63, 64, 200, 1025, number.wrapping_add(1), number.wrapping_sub(1), number.wrapping_mul(2), number ^ first_bit, most, most - 1, 1 << 20, 1 << 31, 1 << 40, 1 << 47];
    others.iter_mut().for_each(|other| *other &= most);
    others.sort_unstable();
    others.dedup();
    others.retain(|other| *other != number);
    others
}

/// Goes through all numbers that say something about a file, apart from those in the footer.
fn numbers(model: &mut Model, visit: &mut dyn FnMut(&mut u64, usize)) {
    model.ty.numbers(visit);
    model.layout.numbers(visit);
    if let Some(statistics) = &mut model.statistics {
        statistics.numbers(visit);
    }
    // Where each part is, and how long it is. The right numbers are only known once the file is written, so this is what's added to them.
    for number in 0..8 {
        let mut change = 0;
        visit(&mut change, if number % 2 == 0 { 8 } else { 4 });
        model.postscript.push((number, change));
    }
    model.segments.iter_mut().for_each(|segment| segment.tree.numbers(visit));
}

/// All ways to change one number of a file: which one, and what it becomes.
fn all_changes(model: &Model) -> Vec<(usize, u64)> {
    let (mut model, mut all, mut number) = (model.clone(), vec![], 0);
    let mut visit = |value: &mut u64, size: usize| {
        all.extend(others(*value, size).into_iter().map(|other| (number, other)));
        number += 1;
    };
    numbers(&mut model, &mut visit);
    model.footer.numbers(&mut visit);
    all
}

fn changed(model: &Model, (wanted, to): (usize, u64)) -> Vec<u8> {
    let (mut model, mut number) = (model.clone(), 0);
    let mut change = |value: &mut u64, _: usize| {
        if number == wanted {
            *value = to;
        }
        number += 1;
    };
    numbers(&mut model, &mut change);
    // The footer has the places of the segments, so it's changed when these are right.
    model.write(|footer| footer.numbers(&mut change))
}

fn random_file(seed: u64) -> (String, Vec<u8>) {
    let mut state = seed;
    let mut below = |n: usize| random::next(&mut state) as usize % n;
    let names = files();
    let name = &names[below(names.len())];
    let mut bytes = file(name);
    let mut changes = vec![];
    if below(10) == 0 {
        let len = below(bytes.len());
        // Either the end is missing, or something before it.
        if below(2) == 0 { bytes.truncate(len) } else { _ = bytes.splice(4..4 + len.min(bytes.len() - 12), []) };
        changes.push(format!("{len} bytes are missing"));
    } else {
        // More often close to the end, because that's about all of the file.
        let from = if below(3) == 0 { bytes.len() - bytes.len().min(6000) } else { 0 };
        for _ in 0..1 + below(4) {
            let (at, byte) = (from + below(bytes.len() - from), if below(3) == 0 { [0, 1, 0x7f, 0x80, 0xff][below(5)] } else { below(256) as u8 });
            bytes[at] = byte;
            changes.push(format!("byte {at} is {byte}"));
        }
    }
    (format!("{name}, {}", changes.join(", ")), bytes)
}

// ---- The process that can crash ----

/// What runs in the other process. In a normal run of all tests, it does nothing.
#[test]
fn child() {
    let Ok(job) = var("BROKEN_JOB") else { return };
    let parts: Vec<&str> = job.split(' ').collect();
    let (start, end) = (parts[2].parse::<usize>().unwrap(), parts[3].parse::<usize>().unwrap());
    println!();
    match parts[0] {
        "numbers" => {
            let model = Model::parse(&file(parts[1]));
            let changes = all_changes(&model);
            let step = parts[4].parse().unwrap();
            for number in (start..end).step_by(step) {
                let (wanted, to) = changes[number];
                check(number, &format!("{}, number {wanted} is {to}", parts[1]), changed(&model, changes[number]), false);
            }
        }
        "random" => (start..end).for_each(|seed| {
            let (name, bytes) = random_file(seed as u64);
            check(seed, &name, bytes, seed % 10 == 0);
        }),
        "handmade" => {
            let (name, is_fine, make) = HANDMADE[start];
            let outcomes = check(start, name, make(), true);
            let fails = outcomes.iter().any(|outcome| outcome.is_err());
            if fails == is_fine {
                println!("{MARK}problem {}", if is_fine { "it's a valid file" } else { "it should be an error" });
            }
        }
        _ => unreachable!(),
    }
    println!("{MARK}done");
    std::process::exit(0);
}

type Outcome = Result<u64, String>;

/// Reads a file twice, maybe also with queries, and says what's wrong with that.
fn check(number: usize, name: &str, bytes: Vec<u8>, with_queries: bool) -> Vec<Outcome> {
    println!("{MARK}start {number} {name}");
    let runs = [(Side::After, 0xc9), (Side::Before, 0x9c)].map(|(side, pattern)| {
        let bytes = bytes.clone();
        guard::limit_time(TIME_LIMIT);
        // Those that are caught only go into the error, and others are found here.
        set_hook(Box::new(|_| {}));
        guard::protect(side, pattern);
        let run = catch_unwind(AssertUnwindSafe(|| {
            let of_queries = if with_queries { run_queries(&bytes) } else { vec![] };
            read_all(bytes).into_iter().chain(of_queries).collect::<Vec<_>>()
        }));
        guard::stop_protecting();
        _ = take_hook();
        guard::limit_time(0);
        run.unwrap_or_else(|panic| {
            println!("{MARK}problem it panics: {:?}", panic.downcast_ref::<String>().cloned().or(panic.downcast_ref::<&str>().map(|text| text.to_string())));
            vec![]
        })
    });
    if runs[0] != runs[1] {
        let place = runs[0].iter().zip(&runs[1]).position(|(a, b)| a != b);
        println!("{MARK}problem two different results: {:?}", place.map(|place| [&runs[0][place], &runs[1][place]]));
    }
    for outcome in &runs[0] {
        // Without the name of the column.
        println!("{MARK}outcome {}", outcome.as_ref().map_or_else(|error| error.split("`: ").last().unwrap().replace('\n', " "), |_| "values".into()));
    }
    let [run, _] = runs;
    run
}

/// How many rows are read at the start and at the end. A small file can have any number of them.
const ROWS: usize = 3000;

/// Reads all columns of a file. Whatever a batch says is there has to be there.
fn read_all(bytes: Vec<u8>) -> Vec<Outcome> {
    let file = match block_on(VortexFile::open(Arc::new(common::InMemory(Arc::new(bytes))), Zone::utc())) {
        Ok(file) => file,
        Err(error) => return vec![Err(error.to_string())],
    };
    let mut outcomes = vec![];
    for (number, Column { ty, .. }) in file.schema().facts.columns.iter().enumerate() {
        let (memory, held) = (Limited::new(MEMORY), file.held());
        let ty = if let Type::Decimal { digits: digits @ 19.., scale } = *ty { Type::LargeDecimal { digits, scale } } else { *ty };
        let read = |rows: std::ops::Range<usize>| -> Result<u64, Error> {
            let fetched = block_on(file.read(&[number], rows.clone()))?;
            let mut hash = DefaultHasher::new();
            let patterns = ["a", "1", "tt", "example"].map(|part| Pattern::new(TextPattern { parts: vec![b""[..].into(), part.as_bytes().into(), b""[..].into()] }));
            let scan = file.scan(&fetched, &memory).with_patterns(vec![(number, &patterns)]);
            let mut batches = scan.batches(&[(number, ty)], rows);
            while let Some(mut batch) = batches.next() {
                let count = batch.rows().len();
                look_at(common::in_rows(batch.read(0, None)?.unwrap(), count).batch, count, ty, &mut hash);
                let some: Vec<u32> = (0..count as u32).step_by(3).collect();
                if let Some(dictionary) = batch.dictionary(0)? {
                    // Nobody reads anything after the last one.
                    let size = if ty.stored() == ColumnType::Int32 { 4 } else { 8 };
                    let mut entries = unsafe { std::slice::from_raw_parts(dictionary.entries, dictionary.count * size) }.to_vec();
                    entries.resize(entries.len() + extension::ROWS_PER_STEP * size, 0);
                    look_at(ColumnBatch { values: entries.as_ptr(), valid: std::ptr::null() }, dictionary.count, ty, &mut hash);
                    let numbers: Vec<u32> = (0..dictionary.codes as u32).collect();
                    for (rows, numbers) in [(None, None), (None, Some(&numbers[..])), (Some(&some[..]), None), (Some(&some[..]), Some(&numbers[..]))] {
                        look_at(batch.read_as(0, rows, numbers)?, rows.map_or(count, |rows| rows.len()), Type::Int32, &mut hash);
                    }
                }
                for (pattern, rows) in (0..4).flat_map(|pattern| [(pattern, None), (pattern, Some(&some[..]))]).filter(|_| ty == Type::Text) {
                    if let Some(matches) = batch.matching(0, pattern, rows)? {
                        look_at(matches, rows.map_or(count, |rows| rows.len()), Type::Int32, &mut hash);
                    }
                }
                // Very few rows can go another way.
                for step in [5, 50] {
                    let some: Vec<u32> = (0..count as u32).filter(|row| row % step == 1).collect();
                    let Some(values) = batch.read(0, Some(&some))? else { continue };
                    look_at(common::in_rows(values, some.len()).batch, some.len(), ty, &mut hash);
                }
            }
            Ok(hash.finish())
        };
        outcomes.push(read(0..file.rows().min(ROWS)).map_err(|error| error.to_string()));
        if file.rows() > ROWS {
            outcomes.push(read(file.rows() - ROWS..file.rows()).map_err(|error| error.to_string()));
        }
        if file.has_zones(number) {
            block_on(file.read_zones(&[number], &memory)).unwrap();
            let mut hash = DefaultHasher::new();
            format!("{:?}", file.zones(number).map(|zones| zones.all.iter().take(100).collect::<Vec<_>>())).hash(&mut hash);
            format!("{:?}", file.known_in(number, file.rows() / 3..file.rows() / 2)).hash(&mut hash);
            outcomes.push(Ok(hash.finish()));
        }
        outcomes.push(with_conditions(&file, number, ty, &memory).map_err(|error| error.to_string()));
        if let Type::List(of @ (Type::Float32 | Type::Float64)) = ty {
            outcomes.push(vectors(&file, (number, ty), *of, &memory).map_err(|error| error.to_string()));
        }
        assert_eq!(memory.used.load(Relaxed), file.held() - held, "all of it is given back, apart from what's known about zones");
    }
    outcomes
}

/// Lists of floats of which only the numbers are needed, and how many there are.
fn vectors(file: &VortexFile, (number, ty): (usize, Type), of: Type, memory: &Limited) -> Result<u64, Error> {
    let rows = 0..file.rows().min(ROWS);
    let fetched = block_on(file.read(&[number], rows.clone()))?;
    let (mut hash, width) = (DefaultHasher::new(), of.stored().width());
    let scan = file.scan(&fetched, memory).with_parts(vec![(number, ListPart::All, &[ListQuestion::Numbers, ListQuestion::Length])]);
    let mut batches = scan.batches(&[(number, ty)], rows);
    while let Some(mut batch) = batches.next() {
        if !batch.has_vectors(0)? {
            continue;
        }
        let count = batch.rows().len();
        let some: Vec<u32> = (0..count as u32).step_by(3).collect();
        // First only some rows, or all and then some of them.
        for rows in [Some(&some[..]), None, Some(&some[..])] {
            let len = rows.map_or(count, |rows| rows.len());
            let [vectors, lengths] = [batch.answer(0, 0, rows)?, batch.answer(0, 1, rows)?];
            look_at(vectors, len, Type::Blob, &mut hash);
            look_at(lengths, len, Type::Int32, &mut hash);
            for row in (0..len).filter(|row| vectors.valid.is_null() || unsafe { *vectors.valid.add(row / 8) } >> (row % 8) & 1 == 1) {
                let [vector, count] = unsafe { [(*vectors.values.cast::<Bytes>().add(row)).len(), *lengths.values.cast::<i32>().add(row) as usize] };
                // One more byte says that there are nulls.
                assert!(vector == count * width || vector == count * width + 1, "a vector has {vector} bytes for {count} numbers");
            }
        }
    }
    Ok(hash.finish())
}

/// What the engine says about a file.
fn run_queries(bytes: &[u8]) -> Vec<Outcome> {
    let path = std::env::temp_dir().join(format!("broken-{}.vortex", std::process::id()));
    std::fs::write(&path, bytes).unwrap();
    // With a single thread, the results don't depend on time. But a file can have another error in each of its pieces, and which of them comes first does.
    let engine = Engine::new(Options { threads: 1, query_memory: MEMORY, ..Options::default() }).with_format(VortexFormat { rows_of_piece: 640 });
    // A small file can have any number of rows.
    let outcomes = ["SELECT * FROM t LIMIT 5000", "SELECT count(*) FROM (SELECT DISTINCT * FROM (SELECT * FROM t LIMIT 5000))"].map(|sql| {
        let result = engine.query(&sql.replace("FROM t", &format!("FROM '{}'", path.display()))).map_err(|_| "a query over it fails".to_string())?;
        let mut hash = DefaultHasher::new();
        result.rows.iter().for_each(|row| row.for_each(|value| value.map(|value| value.to_string()).hash(&mut hash)));
        Ok(hash.finish())
    });
    std::fs::remove_file(path).unwrap();
    outcomes.into()
}

/// Which rows are left with some conditions. What decides about that comes from the file, so it can be anything, but it has to be the same each time.
fn with_conditions(file: &VortexFile, column: usize, ty: Type, memory: &Limited) -> Result<u64, Error> {
    let mut hash = DefaultHasher::new();
    let number = |op: Comparison, constant: i64| Condition { column, op, constant };
    let text = |range: TextRange, negated: bool| TextCondition { column, range, negated };
    let (keys, text_keys): (Arc<[i64]>, Arc<[Arc<[u8]>]>) = ([1, 5, 1 << 40].into(), [b"a"[..].into(), b"https://"[..].into()].into());
    let (keys, text_keys) = ([KeyCondition { column, numbers: keys }], [TextKeyCondition { column, texts: text_keys }]);
    for i in 0..3 {
        let numbers = [[number(Comparison::Gt, 0), number(Comparison::Ne, 7)], [number(Comparison::Eq, 5), number(Comparison::Le, 5)], [number(Comparison::Lt, -3), number(Comparison::Ge, i64::MIN)]][i];
        let texts = [text(TextRange::starting_with(b"h"), false), text(TextRange::only(b"a"), true), text(TextRange::only(b""), false)][i..=i].to_vec();
        let conditions = match (i, ty.is_text()) {
            (2, false) => Conditions { keys: &keys, ..Conditions::default() },
            (2, true) => Conditions { text_keys: &text_keys, ..Conditions::default() },
            (_, true) => Conditions { texts: &texts, ..Conditions::default() },
            _ => Conditions { numbers: &numbers, ..Conditions::default() },
        };
        block_on(file.read_zones(&[column], memory))?;
        let needed = file.needed_rows(0..file.rows(), &conditions);
        assert!(needed.windows(2).all(|pair| pair[0].end < pair[1].start) && needed.iter().all(|rows| !rows.is_empty() && rows.end <= file.rows()), "ranges of rows are in order");
        needed.iter().take(100).for_each(|rows| rows.hash(&mut hash));
        let Some(first) = needed.first() else { continue };
        let rows = first.start..first.end.min(first.start + ROWS);
        let fetched = block_on(file.read(&[column], rows.clone()))?;
        let scan = file.scan(&fetched, memory).only(conditions);
        let mut batches = scan.batches(&[(column, ty)], rows);
        while let Some(batch) = batches.next() {
            batch.rows().hash(&mut hash);
        }
    }
    Ok(hash.finish())
}

/// Reads everything that generated code would, but only what's a value counts.
fn look_at(batch: ColumnBatch, count: usize, ty: Type, hash: &mut DefaultHasher) {
    let padded = count.next_multiple_of(extension::ROWS_PER_STEP);
    unsafe {
        let valid = |row: usize| batch.valid.is_null() || *batch.valid.add(row / 8) >> (row % 8) & 1 == 1;
        if !batch.valid.is_null() {
            (0..count.next_multiple_of(64) / 8).for_each(|byte| _ = batch.valid.add(byte).read_volatile());
        }
        for row in 0..padded {
            let is_value = row < count && valid(row);
            match ty.stored() {
                ColumnType::Int32 => {
                    let value = batch.values.cast::<i32>().add(row).read_unaligned();
                    if is_value { value.hash(hash) }
                }
                ColumnType::Int64 => {
                    let value = batch.values.cast::<i64>().add(row).read_unaligned();
                    if is_value { value.hash(hash) }
                }
                ColumnType::Text => {
                    let text = batch.values.cast::<Bytes>().add(row).read_unaligned();
                    if !is_value {
                        continue;
                    }
                    let bytes = text.bytes();
                    // Only the start and the end of long ones, because many rows can have the same.
                    (bytes.len(), &bytes[..bytes.len().min(100)], &bytes[bytes.len() - bytes.len().min(100)..]).hash(hash);
                    if text.has_address() {
                        (0..TEXT_SLACK).for_each(|i| _ = bytes.as_ptr().add(bytes.len() + i).read_volatile());
                    }
                    if let Type::List(of) = ty {
                        look_at_list(bytes, *of);
                    }
                }
            }
        }
    }
}

/// Whether everything in a list is where it says, because nothing checks that later.
fn look_at_list(list: &[u8], of: Type) {
    let number = |at: usize| u32::from_le_bytes(list[at..at + 4].try_into().unwrap()) as usize;
    let (count, has_nulls) = (number(0) & i32::MAX as usize, number(0) >> 31 == 1);
    let size = if of.stored() == ColumnType::Int64 { 8 } else { 4 };
    let mut end = 4 + count * size + if has_nulls { count.div_ceil(8) } else { 0 };
    if of.stored() == ColumnType::Text {
        for i in 0..count.min(1000) {
            let next = number(4 + 4 * i);
            assert!(next >= end, "a value in a list ends before it starts");
            if let Type::List(of) = of
                && next > end
            {
                look_at_list(&list[end..next], *of);
            }
            end = next;
        }
        assert!(count > 1000 || end == list.len(), "a list has more bytes than its values");
    } else {
        assert_eq!(end, list.len(), "a list has another length than its values");
    }
}

// ---- The process that looks at the others ----

/// What was wrong, and how often each outcome was there.
#[derive(Default)]
struct Found {
    problems: Vec<String>,
    outcomes: BTreeMap<String, usize>,
    files: usize,
}

/// Does a job in another process. If that ends too early, another one goes on after the file where it did.
fn run(kind: &str, name: &str, range: std::ops::Range<usize>, step: usize, found: &Mutex<Found>) {
    let mut next = range.start;
    while next < range.end {
        let mut command = Command::new(std::env::current_exe().unwrap());
        command.args(["child", "--exact", "--nocapture"]).env("BROKEN_JOB", format!("{kind} {name} {next} {} {step}", range.end)).stdin(Stdio::null());
        let output = command.output().unwrap();
        let (mut last, mut is_done) = (String::new(), false);
        let mut found = found.lock().unwrap();
        for line in String::from_utf8_lossy(&output.stdout).lines().filter_map(|line| line.strip_prefix(MARK)) {
            match line.split_once(' ') {
                Some(("start", text)) => {
                    let (number, text) = text.split_once(' ').unwrap();
                    next = number.parse::<usize>().unwrap() + step;
                    last = text.into();
                    found.files += 1;
                }
                Some(("problem", text)) => found.problems.push(format!("{last}: {text}")),
                Some(("outcome", text)) => *found.outcomes.entry(text.into()).or_default() += 1,
                _ => is_done = true,
            }
        }
        if is_done {
            return;
        }
        let errors = String::from_utf8_lossy(&output.stderr);
        assert!(!last.is_empty(), "{kind} {name} {next}: {errors}");
        found.problems.push(match (output.status.signal(), output.status.code()) {
            (Some(signal), _) => format!("{last}: {}", guard::without_end(signal).map_or_else(|| format!("signal {signal}. {}", errors.trim()), String::from)),
            (_, Some(TOO_MUCH_MEMORY)) => format!("{last}: it needs too much memory"),
            (_, code) => format!("{last}: it ends with {code:?}. {}", errors.trim()),
        });
        // If everything is broken, that's enough.
        if found.problems.len() > 30 {
            return;
        }
    }
}

/// Does several jobs at the same time.
fn run_all(jobs: Vec<(&str, String, std::ops::Range<usize>, usize)>) -> Found {
    let (next, found) = (AtomicUsize::new(0), Mutex::new(Found::default()));
    std::thread::scope(|scope| {
        for _ in 0..PROCESSES {
            scope.spawn(|| {
                while let Some((kind, name, range, step)) = jobs.get(next.fetch_add(1, Relaxed)) {
                    run(kind, name, range.clone(), *step, &found);
                }
            });
        }
    });
    let found = found.into_inner().unwrap();
    // Only visible with `--nocapture`.
    let mut outcomes: Vec<_> = found.outcomes.iter().collect();
    outcomes.sort_by_key(|(_, count)| std::cmp::Reverse(**count));
    println!("{} files", found.files);
    outcomes.iter().for_each(|(outcome, count)| println!("{count:8} columns: {outcome}"));
    found
}

fn no_problems(found: &Found) {
    assert!(found.problems.is_empty(), "{} problems, such as\n{}", found.problems.len(), found.problems.iter().take(30).cloned().collect::<Vec<_>>().join("\n"));
}

/// Everything that the files say about themselves is wrong once. Usually, that's only every so many of these changes, and with other random numbers, it's others.
#[test]
fn every_number() {
    let only = var("BROKEN_FILE").unwrap_or_default();
    let step = if var("BROKEN_ALL").is_ok() { 1 } else { 23 };
    let first = random::next(&mut 1) as usize % step;
    let mut jobs = vec![];
    for name in files().into_iter().filter(|name| name.contains(&only)) {
        let model = Model::parse(&file(&name));
        let count = all_changes(&model).len();
        const AT_ONCE: usize = 5000;
        (first..count).step_by(AT_ONCE.next_multiple_of(step)).for_each(|start| jobs.push(("numbers", name.clone(), start..count.min(start + AT_ONCE.next_multiple_of(step)), step)));
    }
    no_problems(&run_all(jobs));
}

/// Without a change, a file that was written again has to be the same.
#[test]
fn models_are_right() {
    for name in files() {
        let bytes = file(&name);
        let again = Model::parse(&bytes).write(|_| {});
        let (before, after) = (read_all(bytes), read_all(again));
        assert!(before.iter().all(|outcome| outcome.is_ok()), "{name}: {before:?}");
        assert_eq!(before, after, "{name}");
    }
}

#[test]
fn random_changes() {
    let seeds = random::seeds("BROKEN_SEED", "BROKEN_FILES", 3000);
    let jobs = (seeds.start as usize..seeds.end as usize).step_by(500).map(|start| ("random", "-".into(), start..(start + 500).min(seeds.end as usize), 1)).collect();
    no_problems(&run_all(jobs));
}

#[test]
fn handmade() {
    let jobs = (0..HANDMADE.len()).map(|number| ("handmade", "-".into(), number..number + 1, 1)).collect();
    no_problems(&run_all(jobs));
}

/// What can't be read yet is an error that says so, but only if somebody reads that column.
#[test]
fn not_supported() {
    let error = |name| read_all(handmade::with_encoding(name)).remove(0).unwrap_err();
    assert_eq!(error("vortex.pco"), "x.vortex, column `value`: it's stored as `vortex.pco`, which can't be read yet. Files that were written without the \"compact\" option don't have it");
    let other = "It isn't one of those that every version of Vortex can read. A file that was written without `preview`, `unstable` or other additions doesn't have it";
    assert_eq!(error("fastlanes.delta"), format!("x.vortex, column `value`: it's stored as `fastlanes.delta`, which can't be read yet. {other}"));

    let bytes = handmade::with_types(&[("any", 11, &[]), ("large", 4, &[50, 2]), ("fine", 3, &[7]), ("negative", 4, &[5, 254])]);
    let file = block_on(VortexFile::open(Arc::new(common::InMemory(Arc::new(bytes))), Zone::utc())).unwrap();
    assert_eq!(file.schema().names, ["fine"]);
    let reasons: Vec<String> = file.schema().unsupported.iter().map(|column| format!("{}, {}", column.name, column.reason)).collect();
    assert_eq!(reasons, ["any, whose type `variant` can't be read yet", "large, whose type `DECIMAL(50, 2)` can't be read yet", "negative, whose type `DECIMAL(5, -2)` can't be read yet"]);
}

/// A file that ends too early is always an error.
#[test]
fn cut_off() {
    let bytes = file("maps");
    for len in 0..bytes.len() {
        let outcomes = read_all(bytes[..len].to_vec());
        assert!(outcomes.iter().all(|outcome| outcome.is_err()), "with {len} bytes");
    }
}
