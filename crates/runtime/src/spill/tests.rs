use super::{*, parts::{PartWriter, RowsOnDisk, by_part}};
use crate::Options;
use std::{collections::HashMap, ops::Range, time::Instant};

/// A disk in memory, with its problems.
#[derive(Clone, Copy, PartialEq)]
enum Problem {
    None,
    /// It has no more room after this many bytes.
    Full(usize),
    /// Every write takes this long.
    Slow(Duration),
    /// Some bits change.
    Broken,
    /// Nothing can be read.
    Unreadable,
}

struct Fake {
    problem: Problem,
    blocks: Mutex<HashMap<u64, Vec<u8>>>,
    /// The most that was written at the same time.
    most: Mutex<(usize, usize)>,
}

impl Disk for Fake {
    fn write(&self, at: u64, parts: &[&[u8]]) -> io::Result<()> {
        let bytes = parts.concat();
        let len = bytes.len();
        {
            let mut most = self.most.lock().unwrap();
            most.0 += len;
            most.1 = most.1.max(most.0);
        }
        if let Problem::Slow(time) = self.problem {
            std::thread::sleep(time);
        }
        let mut blocks = self.blocks.lock().unwrap();
        let before: usize = blocks.values().map(Vec::len).sum();
        self.most.lock().unwrap().0 -= len;
        if matches!(self.problem, Problem::Full(room) if before + len > room) {
            return Err(io::Error::from_raw_os_error(libc::ENOSPC));
        }
        blocks.insert(at, bytes);
        Ok(())
    }

    fn read(&self, at: u64, bytes: &mut [u8]) -> io::Result<()> {
        if self.problem == Problem::Unreadable {
            return Err(io::Error::from_raw_os_error(libc::EIO));
        }
        bytes.copy_from_slice(&self.blocks.lock().unwrap()[&at]);
        if self.problem == Problem::Broken {
            let middle = bytes.len() / 2;
            bytes[middle] ^= 4;
        }
        Ok(())
    }

    fn free(&self, range: Range<u64>) {
        self.blocks.lock().unwrap().retain(|start, _| !range.contains(start));
    }
}

#[derive(Clone)]
struct In(Arc<Fake>);

impl Place for In {
    fn name(&self) -> String {
        "a fake".into()
    }

    fn open(&self) -> io::Result<Arc<dyn Disk>> {
        Ok(self.0.clone())
    }
}

fn fake(problem: Problem) -> In {
    In(Arc::new(Fake { problem, blocks: Mutex::default(), most: Mutex::default() }))
}

/// Rows with a number and two texts, which can be long.
const ROW: usize = 5;
const TEXTS: TextsAt = TextsAt { size: ROW * 8, at: &[1, 3] };

fn texts(row: usize) -> [String; 2] {
    let long = |salt: usize| format!("{row} {}", "-".repeat((row * 7919 + salt) % 61));
    [long(1), if row.is_multiple_of(3) { String::new() } else { long(2) }]
}

fn rows(from: usize, count: usize, texts_of_rows: &[[String; 2]]) -> Vec<u64> {
    let row = |number: usize| {
        let [a, b] = texts_of_rows[number - from].each_ref().map(|text| Bytes::new(text.as_bytes()));
        [number as u64, a.first, a.rest, b.first, b.rest]
    };
    (from..from + count).flat_map(row).collect()
}

/// Writes some rows, whose texts are gone after that.
fn write<'a>(spill: &Spill<'a>, memory: &'a QueryMemory, from: usize, count: usize) -> Result<Block> {
    let own: Vec<[String; 2]> = (from..from + count).map(texts).collect();
    let rows = rows(from, count, &own);
    // In several pieces.
    let piece = |rows: &[u64]| Ok(Rows { memory: rows.to_vec(), bytes: size_of_val(rows), reservation: memory.reserve(size_of_val(rows))?, texts: None });
    let pieces = rows.chunks(ROW * (1 + count / 3)).map(piece).collect::<Result<_>>()?;
    unsafe { spill.write(pieces, TEXTS) }
}

fn check(loaded: &Rows, from: usize, count: usize) {
    assert_eq!(loaded.bytes, count * ROW * 8);
    for (number, row) in (from..).zip(loaded.words().chunks(ROW)) {
        let texts_of_row = [1, 3].map(|at| unsafe { String::from_utf8(Bytes { first: row[at], rest: row[at + 1] }.bytes().to_vec()) }.unwrap());
        assert_eq!((row[0], texts_of_row), (number as u64, texts(number)));
    }
}

fn io() -> tokio::runtime::Runtime {
    tokio::runtime::Builder::new_multi_thread().worker_threads(1).build().unwrap()
}

/// The texts of a thread are gone with the last row in memory that has one of them, and not only once everything is done.
#[test]
fn texts_go_with_their_rows() {
    let (io, memory, cancel, options) = (io(), QueryMemory::new(4 << 20), Cancel::new(), Options::default());
    let spill = Spill::new(Arc::new(fake(Problem::None)), UseZstd::Never, io.handle(), &memory, &cancel);
    let on_disk = RowsOnDisk { spill: &spill, options: &options, memory: &memory, size: ROW * 8, texts: TEXTS.at.to_vec() };
    let split = on_disk.split(2, 100, usize::MAX);
    let mut writer = PartWriter::new(&on_disk, &split);
    let (own, mut kept): (Vec<[String; 2]>, _) = ((0..200).map(texts).collect(), Texts::new(&memory));
    let mut all = rows(0, 200, &own);
    TEXTS.each(&mut all, |text| *text = unsafe { kept.keep(*text).unwrap() });
    drop(own);
    let half = all.len() / 2;
    let places = writer.places(&[half * 8; 2]).unwrap();
    all.chunks(half).zip(places).for_each(|(rows, to)| unsafe { to.copy_from_nonoverlapping(rows.as_ptr(), half) });
    writer.write_from(1).unwrap();
    writer.with_texts(kept);
    spill.wait_until_written().unwrap();
    let [first, mut second] = by_part([writer], 2).try_into().unwrap_or_else(|_| panic!("there are two"));
    check(&first.rows[0], 0, 100);
    drop(first);
    assert_eq!(memory.used(), 0);
    check(&on_disk.rows_of(Err(second.blocks.pop().unwrap())).unwrap(), 100, 100);
}

/// From several threads, in any order, on a real file and a slow one.
#[test]
fn rows_come_back() {
    let io = io();
    let slow = fake(Problem::Slow(Duration::from_micros(300)));
    for (place, zstd) in [(Arc::new(Folder(std::env::temp_dir())) as Arc<dyn Place>, UseZstd::IfBusy), (Arc::new(slow), UseZstd::IfBusy), (Arc::new(Folder(std::env::temp_dir())), UseZstd::Always), (Arc::new(fake(Problem::None)), UseZstd::Never)] {
        let (memory, cancel) = (QueryMemory::new(4 << 20), Cancel::new());
        let spill = Spill::new(place, zstd, io.handle(), &memory, &cancel);
        std::thread::scope(|scope| {
            for thread in 0..4 {
                let (spill, memory) = (&spill, &memory);
                scope.spawn(move || {
                    // No rows, a single one, and many of them.
                    let ranges: Vec<(usize, usize)> = (0..60).map(|i| ((thread * 100 + i) * 3000, [0, 1, 700, 3000][i % 4])).collect();
                    let blocks: Vec<Block> = ranges.iter().map(|(from, count)| write(spill, memory, *from, *count).unwrap()).collect();
                    for (block, (from, count)) in blocks.into_iter().zip(ranges).rev() {
                        check(&spill.read(block, TEXTS).unwrap(), from, count);
                    }
                });
            }
        });
        let [written, before] = spill.written();
        assert!(before > 4 * 15 * 3700 * 40);
        // Half of each address and most of each number are the same everywhere, and all texts are nearly the same.
        assert!(written < before / if zstd == UseZstd::Always { 4 } else { 1 }, "{written} of {before} bytes, {zstd:?}");
        assert_eq!(spill.space.lock().unwrap().used(), 0);
        drop(spill);
        assert_eq!(memory.used(), 0);
    }
}

#[test]
fn threads_wait_for_a_slow_disk() {
    let (io, slow) = (io(), fake(Problem::Slow(Duration::from_millis(1))));
    let (memory, cancel) = (QueryMemory::new(4 << 20), Cancel::new());
    let spill = Spill::new(Arc::new(slow.clone()), UseZstd::Never, io.handle(), &memory, &cancel);
    std::thread::scope(|scope| {
        for thread in 0..4 {
            let (spill, memory) = (&spill, &memory);
            scope.spawn(move || (0..30).for_each(|i| drop(write(spill, memory, thread * 1000 + i, 1000).unwrap())));
        }
    });
    let (_, most) = *slow.0.most.lock().unwrap();
    assert!((100_000..=memory.limit() / WAITING_SHARE).contains(&most), "{most}");
}

/// The time for a block must not depend on how many others wait for the disk.
#[test]
fn many_blocks_wait() {
    // Until the first ones are written, all others wait.
    let (io, slow) = (io(), fake(Problem::Slow(Duration::from_secs(3))));
    let (memory, cancel, start) = (QueryMemory::new(1 << 30), Cancel::new(), Instant::now());
    let spill = Spill::new(Arc::new(slow.clone()), UseZstd::Never, io.handle(), &memory, &cancel);
    let blocks: Vec<Block> = (0..60_000).map(|i| write(&spill, &memory, i, 1).unwrap()).collect();
    let (waited, time) = (memory.later() / (ROW * 8), start.elapsed());
    drop((blocks, spill));
    assert!(waited > 20_000 && time < Duration::from_secs(12), "{waited} of them, {time:?}");
}

#[test]
fn who_is_faster() {
    let (mut disk, zstd) = (Speed::default(), Speed { bytes: 200e6, seconds: 1.0 });
    assert!(!disk.is_busy_for(1 << 40, zstd, 1));
    // It takes 10 ms for the 1.3 MB that wait, and zstd takes 5 ms for a megabyte.
    disk.add(13_000_000, Duration::from_millis(100));
    assert!(disk.is_busy_for(1_300_000, zstd, 1_000_000) && !disk.is_busy_for(500_000, zstd, 1_000_000) && !disk.is_busy_for(0, zstd, 1));
    // Once it's 100 times as fast for a while, what happened before hardly counts anymore.
    (0..5).for_each(|_| disk.add(13_000_000_000, Duration::from_secs(1)));
    assert!(!disk.is_busy_for(1_300_000, zstd, 1_000_000) && disk.is_busy_for(130_000_000, zstd, 1_000_000));
}

/// How many of 200 blocks of 40 KB were tried with zstd, and how much smaller everything got, with a disk that takes so long for each of them.
fn with_disk(time: Duration, block: impl Fn(&Spill, &QueryMemory, usize)) -> (u64, u64) {
    let (io, slow) = (io(), fake(Problem::Slow(time)));
    // Only a few blocks can wait at the same time, so the first ones are done before most of the others.
    let (memory, cancel) = (QueryMemory::new(4 << 20), Cancel::new());
    let spill = Spill::new(Arc::new(slow.clone()), UseZstd::IfBusy, io.handle(), &memory, &cancel);
    (0..200).for_each(|number| block(&spill, &memory, number));
    let [written, before] = spill.written();
    let tried = spill.compressed[0].load(Relaxed) - ZSTD_SPEED / 100;
    (tried * 200 / before, before / written)
}

#[test]
fn zstd_is_used_if_the_disk_is_busy() {
    // The texts of these rows are nearly the same.
    let similar = |spill: &Spill, memory: &QueryMemory, number: usize| drop(write(spill, memory, number * 1000, 1000).unwrap());
    let (tried, smaller) = with_disk(Duration::from_millis(200), similar);
    assert!(tried > 50 && smaller >= 2, "{tried} of them, a {smaller}th is left");
    // Nothing makes random numbers smaller, so most of these don't try it for long.
    let random = |spill: &Spill, memory: &QueryMemory, number: usize| {
        let mut state = number as u64;
        let rows: Vec<u64> = (0..5000).map(|_| random::next(&mut state)).collect();
        let reservation = memory.reserve(size_of_val(&rows[..])).unwrap();
        drop(unsafe { spill.write(vec![Rows { bytes: size_of_val(&rows[..]), memory: rows, reservation, texts: None }], TextsAt { size: 40, at: &[] }).unwrap() });
    };
    let (tried, _) = with_disk(Duration::from_millis(200), random);
    assert!((1..20).contains(&tried), "{tried} of them");
}

#[test]
fn errors() {
    let io = io();
    let message = |problem: Problem| {
        let (place, memory, cancel) = (fake(problem), QueryMemory::new(4 << 20), Cancel::new());
        let spill = Spill::new(Arc::new(place.clone()), UseZstd::Always, io.handle(), &memory, &cancel);
        // It can take some more blocks until somebody knows about a failed write.
        let blocks: Result<Vec<Block>> = (0..200).map(|i| write(&spill, &memory, i * 100, 100)).collect();
        let message = blocks.and_then(|blocks| blocks.into_iter().try_for_each(|block| spill.read(block, TEXTS).map(drop))).unwrap_err().to_string();
        // Whoever has too little memory meanwhile can tell that this is the reason.
        drop(spill);
        assert_eq!(memory.take_disk_error().expect("the disk had a problem").to_string(), message);
        message
    };
    assert_eq!(message(Problem::Full(100_000)), "spilling to a fake: No space left on device (os error 28)");
    assert_eq!(message(Problem::Unreadable), "spilling to a fake: Input/output error (os error 5)");
    assert_eq!(message(Problem::Broken), "spilling to a fake: the disk returned something else than what was written");
    let (nowhere, memory, cancel) = (Folder("/nothing/like/that".into()), QueryMemory::new(4 << 20), Cancel::new());
    let error = write(&Spill::new(Arc::new(nowhere), UseZstd::IfBusy, io.handle(), &memory, &cancel), &memory, 0, 10).unwrap_err();
    assert_eq!(error.to_string(), "spilling to /nothing/like/that: No such file or directory (os error 2)");
}

/// Only what's on the disk right now counts, but over all files of the query, and with what was there before.
#[test]
fn limits() {
    let (io, limit, before) = (io(), 1 << 20, 100_000);
    let (memory, cancel) = (QueryMemory::new(64 << 20).with_disk(before, Some(limit)), Cancel::new());
    let first = Spill::new(Arc::new(fake(Problem::None)), UseZstd::Never, io.handle(), &memory, &cancel);
    let second = Spill::of(&Store::new(Arc::new(fake(Problem::None)), UseZstd::Never, io.handle(), &memory), &memory, &cancel);
    for number in 0..100 {
        let block = write(&first, &memory, number, 1000).unwrap();
        check(&first.read(block, TEXTS).unwrap(), number, 1000);
    }
    assert!(first.written()[0] > 2 * limit);
    let mut sizes = vec![];
    let error = (0..100).find_map(|number| write([&first, &second][number % 2], &memory, number, 1000).map(|block| sizes.push(block.form.size())).err()).unwrap();
    assert!(matches!(error, Error::DiskLimit(most) if most == limit), "{error}");
    let used = before + sizes.iter().sum::<u64>();
    assert!(used <= limit && used + 2 * sizes[0] > limit, "{used} bytes");
    // That makes room for others.
    drop(second);
    write(&first, &memory, 0, 1000).unwrap();
    drop(first);
    assert_eq!([limit - before, 1].map(|bytes| memory.disk_use().take(bytes)), [Ok(()), Err(limit)]);
}

/// A thread that waits for the disk notices that nobody needs the query anymore.
#[test]
fn cancelled_while_waiting() {
    let (io, stuck) = (io(), fake(Problem::Slow(Duration::from_secs(2))));
    let (memory, cancel) = (QueryMemory::new(1 << 20), Cancel::new());
    let spill = Spill::new(Arc::new(stuck.clone()), UseZstd::Never, io.handle(), &memory, &cancel);
    let start = Instant::now();
    let error = std::thread::scope(|scope| {
        let writes = scope.spawn(|| (0..10).try_for_each(|i| write(&spill, &memory, i * 1000, 1000).map(drop)).unwrap_err());
        std::thread::sleep(Duration::from_millis(50));
        cancel.cancel();
        writes.join().unwrap()
    });
    assert!(matches!(error, Error::Cancelled) && start.elapsed() < Duration::from_secs(1), "{error} after {:?}", start.elapsed());
}
