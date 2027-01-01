//! Several threads for one large frame of zstd.
//!
//! Each block of a frame can refer to everything before it, so its output can only be made in order. But most of the work doesn't need that output, and all threads can do it:
//!
//! ```text
//! this thread      reads the file, and cuts it into groups of four blocks
//! up to 3 others   ├─ decode group 0 ─┤├─ decode group 2 ─┤├─ decode group 4 ─┤
//!                     ├─ decode group 1 ─┤├─ decode group 3 ─┤
//! one more                              ├ copy 0 ┤├ copy 1 ┤├ copy 2 ┤├ copy 3 ┤
//! this thread                                     ├ take 0 ┤├ take 1 ┤├ take 2 ┤       calculates the checksum, and makes pieces with lines
//! ```
//!
//! It only starts after the first pieces of a file, [if the others really wait](Streams::are_waiting). Otherwise a single thread is enough, and takes less time for it.

use super::{
    Morsel,
    compressed::{Ended, Input, More, Streams},
};
use crossbeam_channel::{Receiver, Sender, bounded, unbounded};
use extension::{Error, Fetched, FileBytes, Reservation, Result, Taken, reading};
use kernels::{
    decompress::apart::{Checker, Decoder, Group, Joiner, MOST_IN_GROUP, Prepared, Splitter},
    generate::lines::LINES_SLACK,
};
use std::{collections::VecDeque, sync::atomic::Ordering::Relaxed, thread, time::Duration};

/// More threads than that for decoding would wait for the one that copies.
const MOST_DECODING: usize = 3;

/// How many groups are on their way for each of them. With fewer, threads often wait for each other. But if nobody needs the rest of the file anymore, all of these were decoded for nothing.
const AHEAD: usize = 4;

/// The most memory that a group needs until it's copied. Nearly all take a third of that.
const FOR_GROUP: usize = 4 << 20;

/// What a thread decodes, and where the result goes.
type Job = (Group, Box<Prepared>, Sender<Result<Ready>>);
type Ready = (Group, Box<Prepared>);

/// Output that stays where it is until whoever copies hears that somebody has seen it.
struct Output(*const [u8]);

// Nobody changes it until then.
unsafe impl Send for Output {}

/// A file in separate steps, from some piece on.
pub struct Apart<'a> {
    pub steps: (Splitter, Joiner, Checker),
    pub file: usize,
    /// The first piece, which the splitter has already, and where its output starts.
    pub piece: usize,
    pub start: u64,
    pub reservation: Option<Reservation>,
    /// How many threads there are for the file.
    pub threads: f64,
    pub taken: Taken<'a>,
}

impl Streams<'_, '_> {
    /// Whether all threads together go through the lines of a piece a lot faster than it's decompressed. So far, that took this long for so many pieces.
    pub fn are_waiting(&self, file: usize, threads: f64, decompressing: Duration, pieces: usize) -> bool {
        /// Several threads take a bit more time for it altogether.
        const WORTH_IT: f64 = 1.3;
        // With several large files, each of them has a thread already. Then it takes more than one other for each, or nobody waits less.
        let least = if self.scan.streamed.len() > 1 { 3.0 } else { 2.0 };
        if threads < least || self.scan.ahead == 0 || self.scan.table.shares_frames == Some(false) {
            return false;
        }
        if self.scan.table.shares_frames == Some(true) {
            return true;
        }
        let of = &self.scan.files[file];
        let (lines, done) = (of.lines.load(Relaxed) as f64, of.lines_done.load(Relaxed));
        // At first, nobody has finished one.
        pieces > 0 && done > 0 && WORTH_IT * lines / done as f64 <= (threads - 1.0) * decompressing.as_nanos() as f64 / pieces as f64
    }

    /// The most memory that sharing a frame takes, apart from what one thread would need as well.
    pub fn for_sharing(threads: f64) -> usize {
        most_groups(decoding(threads)) * FOR_GROUP
    }

    /// Decompresses the rest of a file, and passes on its pieces.
    pub fn share_frames(&self, apart: Apart, input: &mut Input, send: &dyn Fn(Morsel, Fetched) -> Ended<()>) -> Ended<()> {
        let Apart { steps: (splitter, mut joiner, checker), file, piece, start, reservation, threads, taken: _taken } = apart;
        let decoding = decoding(threads);
        let most = most_groups(decoding);
        let name = || self.scan.table.files[file].storage.name();
        let (jobs, next_job) = unbounded::<Job>();
        let (in_order, next_ready) = unbounded::<Receiver<Result<Ready>>>();
        let (copied, outputs) = unbounded::<Result<(Group, Output)>>();
        let (seen, was_seen) = unbounded::<()>();
        let (spare, spares) = unbounded::<Box<Prepared>>();
        thread::scope(|scope| {
            for _ in 0..decoding {
                let next_job = next_job.clone();
                scope.spawn(move || {
                    let mut decoder = Decoder::new();
                    for (group, mut prepared, result) in next_job {
                        // If nobody takes it, nobody needs the others either.
                        let _ = result.send(reading(name, || {
                            group.prepare(&mut decoder, &mut prepared);
                            Ok((group, prepared))
                        }));
                    }
                });
            }
            let joiner = &mut joiner;
            scope.spawn(move || {
                // Output that nobody has seen yet, of both buffers.
                let mut unseen = [0; 2];
                for ready in next_ready {
                    // Without a result, nobody needs it anymore.
                    let Ok(ready) = ready.recv() else { return };
                    if joiner.is_full() {
                        for _ in 0..unseen[0] {
                            if was_seen.recv().is_err() {
                                return;
                            }
                        }
                        unseen = [unseen[1], 0];
                    }
                    let result = ready.and_then(|(group, prepared)| {
                        let output = reading(name, || Ok(Output(joiner.add(&group, &prepared))))?;
                        let _ = spare.send(prepared);
                        Ok((group, output))
                    });
                    unseen[1] += 1;
                    let is_over = result.is_err();
                    if copied.send(result).is_err() || is_over {
                        return;
                    }
                }
            });
            // All channels end with this, and then the threads do.
            let steps = Steps { input, splitter, checker, jobs, in_order, outputs, seen, spares, most, sent: 0, done: 0, ends: VecDeque::new(), error: None, reservations: reservation.into_iter().collect() };
            steps.run(file, piece, start, send)
        })
    }
}

/// How many threads decode groups.
fn decoding(threads: f64) -> usize {
    (threads as usize - 1).clamp(1, MOST_DECODING)
}

/// How many of these are on their way at most.
fn most_groups(decoding: usize) -> usize {
    AHEAD * decoding + 2
}

/// What the thread that reads the file has.
struct Steps<'a, 'b, 'q> {
    input: &'a mut Input<'b, 'q>,
    splitter: Splitter,
    checker: Checker,
    jobs: Sender<Job>,
    in_order: Sender<Receiver<Result<Ready>>>,
    outputs: Receiver<Result<(Group, Output)>>,
    seen: Sender<()>,
    spares: Receiver<Box<Prepared>>,
    /// How many groups can be on their way.
    most: usize,
    /// How many were sent so far, and how many have come back.
    sent: usize,
    done: usize,
    /// For each piece that was cut into groups, how many there are up to its end.
    ends: VecDeque<usize>,
    /// What's wrong after all of these.
    error: Option<Error>,
    /// Room for what comes out of the next pieces.
    reservations: VecDeque<Reservation>,
}

impl Steps<'_, '_, '_> {
    fn run(mut self, file: usize, first: usize, mut start: u64, send: &dyn Fn(Morsel, Fetched) -> Ended<()>) -> Ended<()> {
        let streams = self.input.streams;
        let scan = streams.scan;
        let pieces = self.input.pieces;
        let most = scan.pieces.chunk;
        // The piece that's cut into groups now.
        let mut cutting = first;
        for piece in first..pieces {
            let (mut chunk, mut len) = (scan.buffers.take(most / 2 + MOST_IN_GROUP + LINES_SLACK), 0);
            let mut others: Option<Sender<Result<Fetched>>> = None;
            let piece_start = start;
            loop {
                while self.sent - self.done < self.most && cutting < pieces && self.error.is_none() {
                    match reading(|| scan.table.files[file].storage.name(), || Ok(self.splitter.next())) {
                        Ok(Some(group)) => {
                            self.decode(group);
                            continue;
                        }
                        Ok(None) => self.ends.push_back(self.sent),
                        Err(error) => {
                            self.error = Some(error);
                            break;
                        }
                    }
                    cutting += 1;
                    if cutting < pieces {
                        match self.input.next(!self.reservations.is_empty()) {
                            Ok((data, reservation)) => {
                                self.reservations.extend(reservation);
                                self.splitter.add(&data.ranges[0], cutting + 1 == pieces);
                            }
                            Err(Some(error)) => self.error = Some(error),
                            Err(None) => return Err(None),
                        }
                    }
                }
                let is_over = self.ends.front() == Some(&self.done);
                if len >= most && !is_over {
                    // There's more in it than expected.
                    let full = std::mem::replace(&mut chunk, scan.buffers.take(most + MOST_IN_GROUP + LINES_SLACK));
                    let full = self.chunk(full, len, others.is_none());
                    match &others {
                        Some(others) => streams.pass_on(others, Ok(full))?,
                        None => {
                            let (sender, chunks) = bounded(1);
                            send(Morsel { file, piece, start: piece_start, more: More::Chunks(chunks) }, full)?;
                            others = Some(sender);
                        }
                    }
                    len = 0;
                }
                if is_over {
                    break;
                }
                let output = if self.sent > self.done { self.outputs.recv().expect("only an error ends it early") } else { Err(self.error.take().expect("everything else is there")) };
                let (group, Output(bytes)) = match output {
                    Ok(output) => output,
                    // Whoever has the piece fails with it. Otherwise, the next one to come does.
                    Err(error) => match others {
                        Some(others) => return streams.pass_on(&others, Err(error)).and(Err(None)),
                        None => return Err(Some(error)),
                    },
                };
                let bytes = unsafe { &*bytes };
                self.checker.add(&group, bytes);
                let needed = len + bytes.len() + LINES_SLACK;
                if chunk.len() < needed {
                    let mut larger = scan.buffers.take(needed.max(most + MOST_IN_GROUP + LINES_SLACK));
                    larger[..len].copy_from_slice(&chunk[..len]);
                    chunk = larger;
                }
                chunk[len..len + bytes.len()].copy_from_slice(bytes);
                len += bytes.len();
                start += bytes.len() as u64;
                self.done += 1;
                let _ = self.seen.send(());
            }
            self.ends.pop_front();
            let last = self.chunk(chunk, len, others.is_none());
            match others {
                Some(others) => streams.pass_on(&others, Ok(last))?,
                None => send(Morsel { file, piece, start: piece_start, more: More::Nothing }, last)?,
            }
        }
        Ok(())
    }

    fn decode(&mut self, group: Group) {
        let (result, ready) = bounded(1);
        // These threads only end once there's nothing left to send.
        let _ = self.jobs.send((group, self.spares.try_recv().unwrap_or_default(), result));
        let _ = self.in_order.send(ready);
        self.sent += 1;
    }

    /// Lines of a piece. The first of them have the room for all of it.
    fn chunk(&mut self, mut buffer: Vec<u8>, len: usize, is_first: bool) -> Fetched {
        buffer[len..len + LINES_SLACK].fill(0);
        let reservation = if is_first { self.reservations.pop_front() } else { None };
        let reservation = reservation.map(|reservation| reservation.shrunk_to(len + LINES_SLACK));
        Fetched::new(FileBytes::Buffer(buffer, len), self.input.streams.scan.buffers.clone(), reservation)
    }
}
