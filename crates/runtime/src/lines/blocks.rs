//! Several threads for one large file with gzip.
//!
//! Such a file is split into pieces of the same size. A piece has all blocks that start in it, so its last one usually ends in the next piece. A thread searches for the first block of its
//! piece, and decodes all of them right away. Copies can refer to the last 32 KB before that, so for the bytes themselves, it waits until the thread before it says what these are:
//!
//! ```text
//! thread 1    search ── decode 0 ──┤ where are its last bytes from? ├─ make its bytes ─── lines and rows ───┤
//!                                                                   ↓ where 1 starts, and the last 32 KB
//! thread 2        search ── decode 1 ──┤ where are its last bytes from? ├─ make its bytes ─── lines and rows ───┤
//!                                                                       ↓ where 2 starts, and the last 32 KB
//! ```
//!
//! Finding out where the last bytes come from, before anybody knows what's before the piece, takes about as long as making all bytes. So a thread only does that if it would have to wait
//! otherwise, and if [threads are faster](Links::is_worth_it) like that. For a query that has much to do for each row, one piece after the other is enough. And if there are many files, each
//! of them has a thread of its own instead ([`Streams`](super::Streams)).
//!
//! Something in the middle of a block can look like the start of one. So only the thread before says where a piece really starts. If that's somewhere else, everything that was decoded is
//! thrown away, and the piece starts again, now with all it needs.

use super::compressed::PieceStart;
use crate::{broken::require, compress::deflate::Checksum, decompress::{Checks, Decompressor, LastBytes, Start, WRONG_CHECKSUM, find_start}};
use extension::Fetched;
use std::{
    collections::{BTreeMap, HashMap},
    sync::{Arc, Condvar, Mutex},
    time::{Duration, Instant},
};

/// What a piece needs from the one before.
pub enum Before {
    /// Where that one has ended, counted from the start of the file, and what its last bytes are.
    Ended(Start, LastBytes),
    /// It has a block that goes over all of this piece. This has what's left of it.
    GoesOn(Box<Decompressor>),
    /// Nobody needs this piece anymore.
    Nothing,
}

/// What the pieces of a file tell each other.
pub struct Links {
    state: Mutex<State>,
    changed: Condvar,
    /// How many threads there are for this file.
    threads: f64,
}

#[derive(Default)]
struct State {
    /// For each piece that waits for it, or will.
    before: HashMap<usize, Before>,
    /// How many starts were found, and how many of these were wrong.
    found: usize,
    wrong: usize,
    /// How long decompressing took so far, without what's only for the next piece, and how long everything took that's done with the lines.
    decompressing: Duration,
    lines: Duration,
    /// A file in there can go on over several pieces, which are done in any order. So its checksum is put together here.
    checks: BTreeMap<usize, Checks>,
    /// The piece whose checks are the next ones, and the checksum of the current file up to there.
    next: usize,
    checksum: Checksum,
}

impl Links {
    /// Those of a file that starts with the first piece. If others are read at the same time, that is only its part of all threads.
    pub fn new(threads: f64) -> Arc<Links> {
        let links = Links { state: Mutex::default(), changed: Condvar::new(), threads };
        links.pass_on(0, Before::Ended(Start { bit: 0, is_file: true }, LastBytes::default()));
        Arc::new(links)
    }

    fn pass_on(&self, to: usize, before: Before) {
        self.state.lock().unwrap().before.insert(to, before);
        self.changed.notify_all();
    }

    fn known(&self, piece: usize) -> Option<Before> {
        self.state.lock().unwrap().before.remove(&piece)
    }

    /// Whether a thread should decode a piece before it knows what comes before.
    ///
    /// Without that, one thread after the other decompresses its piece. That's enough if all of them are busy with lines for longer than this takes, and then it costs less. If they aren't, it
    /// takes this much more time, but nobody waits.
    fn is_worth_it(&self) -> bool {
        const MORE: f64 = 0.6;
        let state = self.state.lock().unwrap();
        // As long as nothing was measured, most queries need little time for the lines.
        let (decompressing, lines) = if state.decompressing.is_zero() { (1.0, 0.0) } else { (state.decompressing.as_secs_f64(), state.lines.as_secs_f64()) };
        state.wrong <= 2 + state.found / 4 && (1.0 + MORE) * decompressing + lines <= self.threads * decompressing
    }

    pub fn count_decompressing(&self, time: Duration) {
        self.state.lock().unwrap().decompressing += time;
    }

    pub fn count_lines(&self, time: Duration) {
        self.state.lock().unwrap().lines += time;
    }

    fn wait(&self, piece: usize, is_needed: &dyn Fn() -> bool) -> Before {
        const PATIENCE: Duration = Duration::from_millis(5);
        let mut state = self.state.lock().unwrap();
        loop {
            if let Some(before) = state.before.remove(&piece) {
                return before;
            }
            if !is_needed() {
                return Before::Nothing;
            }
            state = self.changed.wait_timeout(state, PATIENCE).unwrap().0;
        }
    }

    fn count(&self, is_right: bool) {
        let mut state = self.state.lock().unwrap();
        state.found += 1;
        state.wrong += !is_right as usize;
    }

    /// Compares all checksums that are complete with those in the file.
    fn check(&self, piece: usize, checks: Checks) {
        let mut state = self.state.lock().unwrap();
        state.checks.insert(piece, checks);
        let mut all = true;
        while let Some(Checks { first, last }) = { let next = state.next; state.checks.remove(&next) } {
            state.next += 1;
            state.checksum = match first {
                Some((own, end)) => {
                    let whole = state.checksum.then(own);
                    all &= end.is_none_or(|end| whole.is_like(end));
                    if end.is_some() { last } else { whole }
                }
                None => last,
            };
        }
        drop(state);
        require(all, WRONG_CHECKSUM);
    }
}

/// A piece, and how to decompress it.
pub struct Part {
    pub links: Arc<Links>,
    pub piece: usize,
    /// Where it starts in the file.
    pub first: u64,
    pub own: Arc<Fetched>,
    /// The piece after it, which its last block can go on in, and whether that's the last one of the file.
    pub next: Option<Arc<Fetched>>,
    pub is_next_last: bool,
    /// How many bytes of the next one the decompressor has.
    given: usize,
    /// Whether the next one has what it needs.
    has_passed_on: bool,
    /// Where its output really starts.
    pub start: PieceStart,
    /// Someone could have found this.
    #[cfg(test)]
    pub wrong: Option<Start>,
}

/// How many bytes of the next piece are used at once. Most blocks have less than 64 KB.
const AFTER: usize = 128 << 10;

/// How far to search for a block.
const FARTHEST: usize = 512 << 10;

impl Part {
    pub fn new(links: Arc<Links>, piece: usize, first: u64, own: Arc<Fetched>, next: Option<Arc<Fetched>>, is_next_last: bool) -> Part {
        Part {
            links,
            piece,
            first,
            own,
            next,
            is_next_last,
            given: 0,
            has_passed_on: false,
            start: PieceStart::Unknown,
            #[cfg(test)]
            wrong: None,
        }
    }

    /// The first place in these bytes where a block probably starts.
    pub fn find(bytes: &[u8]) -> Option<Start> {
        find_start(bytes, 0..8 * bytes.len().min(FARTHEST) as u64)
    }

    fn guess(&self) -> Option<Start> {
        #[cfg(test)]
        if self.wrong.is_some() {
            return self.wrong;
        }
        Part::find(&self.own.ranges[0]).map(|start| Start { bit: 8 * self.first + start.bit, ..start })
    }

    /// Decompresses it up to where its output can be taken. Without a result, nobody needs it.
    pub fn start(&mut self, own: &mut Option<Box<Decompressor>>, is_needed: &dyn Fn() -> bool) -> Option<Box<Decompressor>> {
        let mut known = self.links.known(self.piece);
        let mut ahead = None;
        if known.is_none() && self.links.is_worth_it() && let Some(start) = self.guess() {
            let mut decompressor = own.take().unwrap_or_default();
            self.decode(&mut decompressor, start);
            // If it's known by now, making the bytes is just as fast as finding out where they come from.
            known = self.links.known(self.piece);
            let traced = decompressor.end().filter(|end| known.is_none() || end.is_file).map(|end| {
                // Nothing in a file refers to what's before it.
                (self.in_file(&decompressor, end), (!end.is_file).then(|| decompressor.trace()))
            });
            ahead = Some((start, decompressor, traced));
        }
        match known.unwrap_or_else(|| self.links.wait(self.piece, is_needed)) {
            Before::Ended(start, before) => {
                self.start = PieceStart::Block(start.bit);
                let mut decompressor = match ahead {
                    Some((found, decompressor, traced)) if found == start => {
                        self.links.count(true);
                        if let Some((end, traced)) = traced {
                            self.pass_on(Before::Ended(end, traced.map(|traced| traced.resolve(&before)).unwrap_or_default()));
                        }
                        decompressor
                    }
                    ahead => {
                        if let Some((_, decompressor, _)) = ahead {
                            self.links.count(false);
                            *own = Some(decompressor);
                        }
                        let mut decompressor = own.take().unwrap_or_default();
                        self.decode(&mut decompressor, start);
                        decompressor
                    }
                };
                decompressor.go_on_after(&before);
                Some(decompressor)
            }
            Before::GoesOn(mut decompressor) => {
                *own = ahead.map(|(_, decompressor, _)| decompressor).or(own.take());
                // It has all of this piece already.
                self.given = 0;
                decompressor.go_on_in(&[], self.next.is_some().then_some(0), self.next.is_none());
                self.decode_rest(&mut decompressor);
                Some(decompressor)
            }
            Before::Nothing => None,
        }
    }

    /// Decodes everything from this place of the file on, up to the first block that starts in the next piece.
    fn decode(&mut self, decompressor: &mut Decompressor, start: Start) {
        let now = Instant::now();
        let own = &self.own.ranges[0][(start.bit / 8 - self.first) as usize..];
        let next = self.next.as_ref().map(|next| &next.ranges[0][..]).unwrap_or_default();
        self.given = next.len().min(AFTER);
        let is_last = self.next.is_none() || self.is_next_last && self.given == next.len();
        decompressor.start_at([own, &next[..self.given]], Start { bit: start.bit % 8, ..start }, self.next.is_some().then_some(8 * own.len() as u64), is_last);
        decompressor.decode_ahead();
        self.decode_rest(decompressor);
        self.links.count_decompressing(now.elapsed());
    }

    /// Goes on as long as the last block isn't over, and there's more of it.
    fn decode_rest(&mut self, decompressor: &mut Decompressor) {
        let Some(next) = self.next.as_ref().map(|next| &next.ranges[0][..]) else { return };
        while decompressor.end().is_none() && !decompressor.has_failed() && self.given < next.len() {
            let more = &next[self.given..next.len().min(self.given + AFTER.max(self.given))];
            self.given += more.len();
            decompressor.decode_more(more, self.is_next_last && self.given == next.len());
        }
    }

    /// A place in the input of its decompressor as one of the file.
    fn in_file(&self, decompressor: &Decompressor, place: Start) -> Start {
        let end = self.first + (self.own.ranges[0].len() + self.given) as u64;
        Start { bit: 8 * (end - decompressor.unused() as u64) + place.bit, ..place }
    }

    fn pass_on(&mut self, before: Before) {
        if !self.has_passed_on {
            self.links.pass_on(self.piece + 1, before);
            self.has_passed_on = true;
        }
    }

    /// Once all of its output was taken: passes on what comes before the next one, and compares checksums. Returns the decompressor, unless that goes on in the next piece.
    pub fn finish(&mut self, mut decompressor: Box<Decompressor>) -> Option<Box<Decompressor>> {
        let checks = decompressor.take_checks();
        let mut left = None;
        if self.has_passed_on || self.next.is_none() {
            left = Some(decompressor);
        } else if let Some(end) = decompressor.end() {
            let last = if end.is_file { LastBytes::default() } else { decompressor.last_bytes() };
            self.pass_on(Before::Ended(self.in_file(&decompressor, end), last));
            left = Some(decompressor);
        } else {
            self.pass_on(Before::GoesOn(decompressor));
        }
        self.links.check(self.piece, checks);
        left
    }
}

impl Drop for Part {
    /// Without an end, nobody may wait for it forever.
    fn drop(&mut self) {
        self.pass_on(Before::Nothing);
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::{broken::reading, decompress::tests::Folder, guard::{Side, protect_here}};
    use extension::{BufferPool, FileBytes};
    use std::{fs, process::Command, sync::atomic::{AtomicBool, AtomicUsize, Ordering::Relaxed}};

    /// Decompresses a file with several threads, and maybe with memory that can't be accessed on one side of all buffers. Some pieces can have a start that was found, but is wrong. Also returns
    /// how many starts were wrong.
    fn run(file: &[u8], piece: usize, threads: usize, most: usize, has_wrong: bool, guard: Option<Side>, random: &mut u64) -> (Result<Vec<u8>, String>, usize) {
        let mut next = |below: u64| random::next(random) % below;
        let pool = Arc::new(BufferPool::default());
        let pieces: Vec<Arc<Fetched>> = file.chunks(piece).map(|bytes| Arc::new(Fetched::new(FileBytes::Buffer(bytes.to_vec(), bytes.len()), pool.clone(), None))).collect();
        let links = Links::new(threads as f64);
        let parts: Vec<Mutex<Option<Part>>> = pieces.iter().enumerate().map(|(number, own)| {
            let first = (piece * number) as u64;
            let mut part = Part::new(links.clone(), number, first, own.clone(), pieces.get(number + 1).cloned(), number + 2 == pieces.len());
            if has_wrong && next(3) == 0 {
                part.wrong = Some(Start { bit: 8 * first + next(8 * own.ranges[0].len().min(1000) as u64), is_file: next(5) == 0 });
            }
            Mutex::new(Some(part))
        }).collect();
        let (at, has_failed) = (AtomicUsize::new(0), AtomicBool::new(false));
        let outputs: Mutex<BTreeMap<usize, Vec<u8>>> = Mutex::default();
        let failure = Mutex::new(None);
        std::thread::scope(|scope| {
            for _ in 0..threads {
                let work = || {
                    let mut own = None;
                    while let Some(part) = parts.get(at.fetch_add(1, Relaxed)) {
                        let mut part = part.lock().unwrap().take().unwrap();
                        let mut output = vec![];
                        let result = reading(|| "x".into(), || {
                            let Some(mut decompressor) = part.start(&mut own, &|| !has_failed.load(Relaxed)) else { return Ok(()) };
                            loop {
                                let bytes = decompressor.next(most);
                                output.extend(bytes);
                                if bytes.len() < most {
                                    break;
                                }
                            }
                            own = part.finish(decompressor);
                            Ok(())
                        });
                        if let Err(error) = result {
                            has_failed.store(true, Relaxed);
                            failure.lock().unwrap().get_or_insert(error.to_string());
                            return;
                        }
                        outputs.lock().unwrap().insert(part.piece, output);
                    }
                };
                scope.spawn(move || match guard {
                    Some(side) => protect_here(side, 0xa5, work),
                    None => work(),
                });
            }
        });
        let result = match failure.into_inner().unwrap() {
            Some(error) => Err(error),
            None => Ok(outputs.into_inner().unwrap().into_values().flatten().collect()),
        };
        let state = links.state.lock().unwrap();
        (result, state.wrong)
    }

    /// Files from `gzip` and Python: whole ones, several in one, and stored blocks with other files in them, so that there are places that look exactly like the start of a block.
    fn files(name: &str) -> Vec<(String, Vec<u8>, Vec<u8>)> {
        let folder = Folder::new(name);
        let script = r#"
import sys, zlib, gzip, random
random.seed(9)
folder = sys.argv[1]
words = [bytes(random.choices(b"abcdefghijklmnopqrstuvwxyz", k=random.randrange(2, 12))) for i in range(3000)]
rows = b"".join(b"%d,%s %s,%d.%02d,%s\n" % (i, random.choice(words), random.choice(words), random.randrange(10000), random.randrange(100), random.choice(words[:20])) for i in range(150_000))
def compress(data, level=6, memory=8, strategy=0):
    c = zlib.compressobj(level, zlib.DEFLATED, 31, memory, strategy)
    return c.compress(data) + c.flush()
inner = compress(rows[:2_000_000], 6, 5)
files = {
    "usual": (rows, compress(rows)),
    "small blocks": (rows, compress(rows, 1, 3)),
    "many files": (rows, b"".join(compress(rows[at:at + 65280]) for at in range(0, len(rows), 65280))),
    "a few files": (rows, b"".join(compress(rows[at:at + 1_500_000]) for at in range(0, len(rows), 1_500_000)) + b"\0" * 5000),
    # Everything that's found in the first one is a start of the wrong file. In the second one, that's only so in the middle.
    "stored files": (inner * 2, compress(inner * 2, 0)),
    "files in between": (rows[:3_000_000] + inner + rows[3_000_000:], compress(rows[:3_000_000] + inner + rows[3_000_000:])),
    "zeros": (bytes(30_000_000), compress(bytes(30_000_000))),
    "fixed codes": (rows, compress(rows, 6, 8, 4)),
    "empty": (b"", compress(b"")),
}
for number, (name, (data, file)) in enumerate(files.items()):
    open(f"{folder}/{number}.{name}.data", "wb").write(data)
    open(f"{folder}/{number}.{name}.gz", "wb").write(file)
"#;
        assert!(Command::new("python3").args(["-c", script]).arg(&folder.0).status().unwrap().success());
        let mut paths: Vec<_> = fs::read_dir(&folder.0).unwrap().map(|file| file.unwrap().path()).filter(|path| path.extension().unwrap() == "gz").collect();
        paths.sort();
        paths.iter().map(|path| (path.file_stem().unwrap().to_str().unwrap().into(), fs::read(path.with_extension("data")).unwrap(), fs::read(path).unwrap())).collect()
    }

    #[test]
    fn pieces_of_files() {
        let mut random = 3;
        let files = files("pieces");
        assert_eq!(files.len(), 9);
        for (name, data, file) in &files {
            for (piece, threads, most, has_wrong) in [(150_000, 4, 32 << 20, false), (300_000, 1, 1 << 20, false), (100_000, 8, 50_000, true), (20_000, 3, 32 << 20, true), (1000, 6, 1 << 20, false), (1 << 30, 2, 100_000, false)] {
                let piece = piece.max(file.len() / 200);
                let guard = [None, Some(Side::After), Some(Side::Before)][random::next(&mut random) as usize % 3];
                let (output, wrong) = run(file, piece, threads, most, has_wrong, guard, &mut random);
                assert!(output.as_ref() == Ok(data), "{name}, in pieces of {piece} bytes for {threads} threads, some wrong: {has_wrong}: {:?}", output.map(|output| output.len()));
                // Places that only look like a start are rare, apart from files that have others in them.
                if !has_wrong && !["stored", "between"].iter().any(|kind| name.contains(kind)) {
                    assert!(wrong <= 1, "{name}: {wrong} pieces of {piece} bytes didn't start where they should");
                }
            }
        }
    }

    /// Threads only decode ahead if one piece after the other would be too slow for them.
    #[test]
    fn when_it_is_worth_it() {
        let is_worth_it = |threads: f64, decompressing: u64, lines: u64, wrong: usize| {
            let links = Links::new(threads);
            links.count_decompressing(Duration::from_millis(decompressing));
            links.count_lines(Duration::from_millis(lines));
            (0..wrong).for_each(|_| links.count(false));
            links.is_worth_it()
        };
        // At first, nobody knows how long the lines take.
        assert!(is_worth_it(8.0, 0, 0, 0) && !is_worth_it(1.0, 0, 0, 0));
        // With 8 threads, a query with lines that take 6 times as long still gets faster, but not with 7 times.
        assert!(is_worth_it(8.0, 100, 50, 0) && is_worth_it(8.0, 100, 600, 0) && !is_worth_it(8.0, 100, 700, 0));
        assert!(is_worth_it(4.0, 100, 200, 0) && !is_worth_it(4.0, 100, 300, 0) && !is_worth_it(1.5, 100, 0, 0));
        // Nor if the places that it finds are usually wrong.
        assert!(is_worth_it(8.0, 100, 50, 2) && !is_worth_it(8.0, 100, 50, 10));
    }

    /// The checksum notices everything else, also if several threads have made it.
    #[test]
    fn broken_pieces() {
        let mut random = 5;
        let (mut errors, mut same) = (0, 0);
        for (name, data, file) in files("broken-pieces").into_iter().filter(|(_, _, file)| file.len() > 10_000 && file.len() < 3_000_000) {
            for round in 0..25 {
                let mut broken = file.clone();
                let at = 10 + random::next(&mut random) as usize % (file.len() - 10);
                match round % 4 {
                    0 => broken.truncate(at),
                    1 => broken[at] ^= 1 << (at % 8),
                    2 => broken[at..].iter_mut().take(5).for_each(|byte| *byte = 0xff),
                    _ => broken[at..].rotate_left(1),
                }
                match run(&broken, 100_000, 4, 1 << 20, round % 2 == 0, [Some(Side::After), None, Some(Side::Before)][round % 3], &mut random).0 {
                    Ok(output) => {
                        assert!(output == data, "{name}: byte {at}, round {round}");
                        same += 1;
                    }
                    Err(_) => errors += 1,
                }
            }
        }
        assert!(errors > 3 * same, "{errors} errors, and {same} times the same");
    }
}
