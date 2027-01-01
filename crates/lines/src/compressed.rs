//! Reads compressed files with lines.
//!
//! Nobody can start in the middle of such a file. So there are four ways, and in each of them, the pieces that a file is split into are parts of the compressed file, because only their
//! number is known in advance:
//!
//! 1. **A small file** is a single piece. The thread that gets it decompresses it itself, and goes through the lines right after that. With many files, nothing has to wait for anything.
//! 2. **If there are many frames** in a large file with zstd, each of them can be decompressed on its own. Finding out where they start only takes a look at the header of each block. So
//!    each piece is the frames that start in it, and it's like a small file.
//! 3. **A large file with gzip** has blocks. Where they start has to be guessed, and each of them can refer to what comes before it. How that works is in [`blocks`].
//! 4. **Any other large file** gets a thread of its own, which decompresses one piece after the other, and passes on what comes out. All others look for lines and fields in there. If they
//!    have to wait for that, and it's zstd, several threads [share the work](super::one_frame).
//!
//! A few bytes can stand for very many. So what comes out of a piece is passed on in several **chunks** if it's a lot, and nobody has to have all of it at once.

use super::{LineFile, Morsel, Scan, blocks::{Links, Part}, one_frame::Apart};
use crossbeam_channel::{Receiver, SendTimeoutError, Sender, bounded};
use kernels::{decompress::{Decompressor, Frames, Kind}, generate::lines::LINES_SLACK};
use extension::{Budget, BufferPool, Counted, Error, Fetch, Fetched, FileBytes, ReadMemory, Reservation, Result, Taken, reading};
use std::{
    collections::VecDeque,
    sync::{Arc, atomic::{AtomicUsize, Ordering::Relaxed}},
    time::{Duration, Instant},
};
use tokio::task::JoinHandle;

/// How files are split.
#[derive(Clone, Copy)]
pub struct Pieces {
    /// How many bytes of the file a piece has.
    pub size: usize,
    /// Compressed files with at most this many bytes are a single piece.
    pub whole: usize,
    /// About how many bytes a chunk has at most.
    pub chunk: usize,
}

impl Pieces {
    /// Of a file with this size.
    pub fn count(self, size: u64) -> usize {
        if size > 0 && size <= self.whole as u64 { 1 } else { size.div_ceil(self.size as u64) as usize }
    }
}

/// Where a piece starts. Only errors need that, to say which line it is.
#[derive(Clone, Copy, Debug, PartialEq)]
pub enum PieceStart {
    /// With a file or a frame, at this byte.
    Frame(u64),
    /// With a block in a file with gzip, at this bit.
    Block(u64),
    /// Where the piece before it has ended, which nobody knows anymore.
    Unknown,
}

/// How the bytes of a piece get to whoever goes through its lines.
#[derive(Default)]
pub enum More {
    /// They are all there.
    #[default]
    Nothing,
    /// They have to be decompressed first, in chunks of about this size.
    Compressed(usize),
    /// The same for a part of a file with gzip.
    Part(usize, Box<Part>),
    /// Another thread decompresses them, and more of them come here.
    Chunks(Receiver<Result<Fetched>>),
    /// Some of them were decompressed, and this has the rest. It can be another thread that goes on with it.
    Started(usize, Box<Decompressor>, Option<Box<Part>>),
}

/// What a thread needs for decompressing. It keeps it for the next file.
#[derive(Default)]
pub struct Decompressing {
    decompressor: Option<Box<Decompressor>>,
    counted: Counted,
}

impl Decompressing {
    /// The next chunk of a piece, and how it goes on after that.
    #[allow(clippy::too_many_arguments)]
    fn next(&mut self, most: usize, mut decompressor: Box<Decompressor>, part: Option<Box<Part>>, reservation: Option<Reservation>, scan: &Scan, file: usize, memory: &ReadMemory) -> Result<(Fetched, More)> {
        let name = || scan.table.files[file].storage.name();
        let now = Instant::now();
        let output = reading(name, || Ok(decompressor.next(most)))?;
        if let Some(part) = &part {
            part.links.count_decompressing(now.elapsed());
        }
        let (chunk, has_more) = (chunk(output, scan.buffers, reservation), output.len() >= most);
        // Counting can wait for memory, so everything that others wait for comes first.
        if !has_more {
            self.decompressor = match part {
                Some(mut part) => reading(name, || Ok(part.finish(decompressor)))?,
                None => Some(decompressor),
            };
            if let Some(decompressor) = &mut self.decompressor {
                decompressor.count(memory);
            }
            self.counted.grow_to(2 * most, memory);
            return Ok((chunk, More::Nothing));
        }
        decompressor.count(memory);
        self.counted.grow_to(2 * most, memory);
        Ok((chunk, More::Started(most, decompressor, part)))
    }
}

/// Copies some bytes, so that their place can be used again.
fn chunk(bytes: &[u8], pool: &Arc<BufferPool>, reservation: Option<Reservation>) -> Fetched {
    let mut buffer = pool.take(bytes.len() + LINES_SLACK);
    buffer[..bytes.len()].copy_from_slice(bytes);
    buffer[bytes.len()..].fill(0);
    Fetched::new(FileBytes::Buffer(buffer, bytes.len()), pool.clone(), reservation)
}

impl More {
    /// What the pieces of the file tell each other, if there's something.
    pub fn links(&self) -> Option<Arc<Links>> {
        if let More::Part(_, part) = self { Some(part.links.clone()) } else { None }
    }

    /// Decompresses the first chunk of a piece, if nobody has done that. Without a result, nobody needs it anymore.
    pub fn start(self, mut data: Fetched, scan: &Scan, file: usize, own: &mut Decompressing, memory: &ReadMemory, is_needed: &dyn Fn() -> bool) -> Result<Option<(Fetched, More)>> {
        let (most, decompressor, part) = match self {
            More::Compressed(most) => {
                let mut decompressor = own.decompressor.take().unwrap_or_default();
                decompressor.start();
                decompressor.add(&data.ranges[0], true);
                (most, decompressor, None)
            }
            More::Part(most, mut part) => {
                let Some(decompressor) = part.start(&mut own.decompressor, is_needed) else { return Ok(None) };
                scan.files[file].starts.lock().unwrap()[part.piece] = part.start;
                (most, decompressor, Some(part))
            }
            _ => return Ok(Some((data, self))),
        };
        // As long as nobody has gone through the first chunk, the next file isn't read if there's only room for one. With a `LIMIT`, it may not be needed.
        let reservation = data.take_reservation();
        drop(data);
        own.next(most, decompressor, part, reservation, scan, file, memory).map(Some)
    }

    /// The next chunk of the piece.
    pub fn next(&mut self, scan: &Scan, file: usize, own: &mut Decompressing, memory: &ReadMemory) -> Result<Option<Fetched>> {
        match std::mem::take(self) {
            More::Nothing => Ok(None),
            More::Compressed(_) | More::Part(..) => unreachable!("it was started"),
            More::Chunks(chunks) => {
                let next = chunks.recv().ok().transpose();
                *self = More::Chunks(chunks);
                next
            }
            More::Started(most, decompressor, part) => {
                let (next, more) = own.next(most, decompressor, part, None, scan, file, memory)?;
                *self = more;
                Ok(Some(next))
            }
        }
    }
}

/// How far all threads together are with the large files.
#[derive(Default)]
pub struct StreamsDone {
    next: AtomicUsize,
    done: AtomicUsize,
}

/// What the threads that only decompress need.
pub struct Streams<'a, 'q> {
    pub scan: &'a Scan<'q>,
    /// How many threads go through the lines.
    pub threads: usize,
    pub budget: Arc<Budget>,
}

/// If the first frame has more bytes than this, a file is decompressed by a single thread. `pzstd` makes frames of up to 8 MB before they're compressed.
const LARGEST_FRAME: u64 = 8 << 20;

/// Why a thread stops early. Without an error, nobody needs more of the file.
pub type Ended<T> = std::result::Result<T, Option<Error>>;

impl Streams<'_, '_> {
    /// Decompresses files until there are none left. They have more than one piece. `ready` passes on the pieces, and returns false if nobody needs them anymore.
    pub fn run(&self, ready: &dyn Fn(Result<(Morsel, Fetched)>) -> bool) {
        let mut decompressor = Decompressor::default();
        while let Some(file) = self.scan.streamed.get(self.scan.streams_done.next.fetch_add(1, Relaxed)) && !self.scan.progress.is_stopped() {
            // Each file counts its memory on its own, and the next one uses it again.
            let run = || self.file(*file, &mut decompressor, ready).err().flatten().map_or(Ok(()), Err);
            if let Err(error) = reading(|| self.scan.table.files[*file].storage.name(), run) {
                ready(Err(error));
                return;
            }
            self.scan.streams_done.done.fetch_add(1, Relaxed);
        }
    }

    fn file(&self, file: usize, decompressor: &mut Decompressor, ready: &dyn Fn(Result<(Morsel, Fetched)>) -> bool) -> Ended<()> {
        let of = &self.scan.table.files[file];
        let mut input = Input { streams: self, file: of, first: self.scan.files[file].first, pieces: self.scan.pieces.count(of.size), next: 0, reads: VecDeque::new() };
        let send = |morsel: Morsel, data: Fetched| if ready(Ok((morsel, data))) { Ok(()) } else { Err(None) };
        let mut held = VecDeque::new();
        // If only the first rows are needed, there's only room for one piece at a time.
        if self.scan.ahead > 0 {
            held.push_back(input.next(false)?);
            let is_done = match Kind::of(&held[0].0.ranges[0]) {
                Kind::Zstd => self.frames(file, &mut input, &mut held, &send)?,
                Kind::Gzip => self.blocks(file, &mut input, &mut held, &send)?,
                Kind::None => false,
            };
            if is_done {
                return Ok(());
            }
        }
        let memory = ReadMemory::new(self.scan.memory);
        let most = self.scan.pieces.chunk;
        decompressor.start();
        let (mut start, mut decompressing) = (0, Duration::ZERO);
        let threads = self.threads_for_each();
        for piece in 0..input.pieces {
            let (data, reservation) = match held.pop_front() {
                Some(held) => held,
                None => input.next(false)?,
            };
            decompressor.add(&data.ranges[0], piece + 1 == input.pieces);
            drop(data);
            // What was read already has to go through the usual way.
            if held.is_empty()
                && self.are_waiting(file, threads, decompressing, piece)
                && let Ok(taken) = Taken::new(Streams::for_sharing(threads), self.scan.memory)
                && let Some(steps) = decompressor.take_apart()
            {
                return self.share_frames(Apart { steps, file, piece, start, reservation, threads, taken }, &mut input, &send);
            }
            let now = Instant::now();
            let output = decompressor.next(most);
            decompressing += now.elapsed();
            let len = output.len();
            let (sender, chunks) = bounded(1);
            let more = if len >= most { More::Chunks(chunks) } else { More::Nothing };
            let first = chunk(output, self.scan.buffers, reservation.map(|reservation| reservation.shrunk_to(len + LINES_SLACK)));
            send(Morsel { file, piece, start, more }, first)?;
            start += len as u64;
            if len >= most {
                // Whoever has the piece waits for these, so they can't wait for room in the budget.
                let _taken = Taken::new(3 * most, self.scan.memory).map_err(|error| Some(error.into()))?;
                let now = Instant::now();
                self.rest(file, decompressor, &sender, &mut start)?;
                decompressing += now.elapsed();
            }
            decompressor.count(&memory);
        }
        Ok(())
    }

    /// Passes on another chunk of a piece. If the query stops, nobody may ever take it: the piece can still wait for the one before it.
    pub fn pass_on(&self, sender: &Sender<Result<Fetched>>, mut chunk: Result<Fetched>) -> Ended<()> {
        const PATIENCE: Duration = Duration::from_millis(5);
        loop {
            match sender.send_timeout(chunk, PATIENCE) {
                Ok(()) => return Ok(()),
                Err(SendTimeoutError::Timeout(left)) if !self.scan.progress.is_stopped() => chunk = left,
                Err(_) => return Err(None),
            }
        }
    }

    /// Passes on the other chunks of a piece.
    fn rest(&self, file: usize, decompressor: &mut Decompressor, sender: &Sender<Result<Fetched>>, start: &mut u64) -> Ended<()> {
        loop {
            let output = match reading(|| self.scan.table.files[file].storage.name(), || Ok(decompressor.next(self.scan.pieces.chunk))) {
                Ok(output) => output,
                // Whoever has the piece fails then.
                Err(error) => return self.pass_on(sender, Err(error)).and(Err(None)),
            };
            let len = output.len();
            if len > 0 {
                *start += len as u64;
                self.pass_on(sender, Ok(chunk(output, self.scan.buffers, None)))?;
            }
            if len < self.scan.pieces.chunk {
                return Ok(());
            }
        }
    }

    /// If a file has many frames, passes on those that start in each piece, and returns true. Otherwise, the pieces that it has read are in `held`, which already has the first one.
    fn frames(&self, file: usize, input: &mut Input, held: &mut VecDeque<(Fetched, Option<Reservation>)>, send: &dyn Fn(Morsel, Fetched) -> Ended<()>) -> Ended<bool> {
        // Most files have a single one, which only turns out once enough of it is there.
        let (mut frames, mut bytes, size) = (Frames::default(), held[0].0.ranges[0].to_vec(), input.file.size);
        let mut there = bytes.len() as u64;
        // What's for other programs doesn't count.
        let first_end = |frames: &mut Frames, bytes: &[u8], mut end: Option<u64>| {
            while frames.count == 0 {
                end = Some(frames.next_end(bytes, 0, 1)?);
            }
            end
        };
        let mut end = first_end(&mut frames, &bytes, None);
        while end.is_none_or(|end| end > there) && there < size.min(LARGEST_FRAME) {
            held.push_back(input.next(true)?);
            bytes.extend_from_slice(&held.back().unwrap().0.ranges[0]);
            there = bytes.len() as u64;
            end = first_end(&mut frames, &bytes, end);
        }
        if end.is_none_or(|end| end > there || end >= size) {
            return Ok(false);
        }
        let mut reservations: VecDeque<Reservation> = held.drain(..).filter_map(|(_, reservation)| reservation).collect();
        let mut in_memory = Taken::nothing(self.scan.memory);
        // The first byte that wasn't passed on, and the end of a frame that was found already.
        let mut start = 0;
        for piece in 0..input.pieces {
            let until = size.min((piece as u64 + 1) * self.scan.pieces.size as u64);
            let mut reservation = reservations.pop_front();
            let mut len = 0;
            if start < until {
                let end = loop {
                    let found = end.take().filter(|end| *end >= until).or_else(|| frames.next_end(&bytes, start, until));
                    if let Some(found) = found && found <= there {
                        break found;
                    }
                    end = found;
                    if there == size {
                        // The last one isn't complete, which is noticed when it's decompressed.
                        break size;
                    }
                    let (data, more) = input.next(reservation.is_some() || !reservations.is_empty())?;
                    bytes.extend_from_slice(&data.ranges[0]);
                    in_memory.grow_to(2 * bytes.len()).map_err(|error| Some(error.into()))?;
                    there += data.ranges[0].len() as u64;
                    if reservation.is_none() { reservation = more } else { reservations.extend(more) }
                };
                len = (end - start) as usize;
            }
            self.scan.files[file].starts.lock().unwrap().push(PieceStart::Frame(start));
            let data = chunk(&bytes[..len], self.scan.buffers, reservation);
            bytes.drain(..len);
            start += len as u64;
            // In CSV, others wait for the end of a piece if it has several chunks. So it's better to have only one.
            let more = More::Compressed(self.single_chunk(len));
            // Where it starts in the output isn't known.
            send(Morsel { file, piece, start: (piece as u64) << super::BITS_IN_PIECE, more }, data)?;
        }
        Ok(true)
    }
}

impl Streams<'_, '_> {
    /// How many threads there are for each file that isn't done yet.
    fn threads_for_each(&self) -> f64 {
        self.threads as f64 / (self.scan.streamed.len() - self.scan.streams_done.done.load(Relaxed)) as f64
    }

    /// The most bytes of a chunk, so that a piece of this size probably only has one.
    fn single_chunk(&self, len: usize) -> usize {
        let expected = (len as f64 * self.scan.table.ratio.expect("the file is compressed")) as usize;
        (2 * expected).clamp(self.scan.pieces.chunk, super::LARGEST_CHUNK.max(self.scan.pieces.chunk))
    }

    /// If a file with gzip has blocks that can be found, passes on its pieces, and returns true. Whoever gets one finds out where its blocks are. Otherwise, it's as for
    /// [frames](Self::frames).
    fn blocks(&self, file: usize, input: &mut Input, held: &mut VecDeque<(Fetched, Option<Reservation>)>, send: &dyn Fn(Morsel, Fetched) -> Ended<()>) -> Ended<bool> {
        // Each file has a thread that decompresses it from start to end. With enough of them, all threads have something to do, and that costs less.
        let threads = self.threads_for_each();
        if input.pieces == 1 || threads <= 2.0 {
            return Ok(false);
        }
        held.push_back(input.next(true)?);
        if Part::find(&held[1].0.ranges[0]).is_none() {
            // It's probably a single block.
            return Ok(false);
        }
        *self.scan.files[file].starts.lock().unwrap() = vec![PieceStart::Unknown; input.pieces];
        let links = Links::new(threads);
        let mut held = held.drain(..).map(|(data, reservation)| (Arc::new(data), reservation)).collect::<VecDeque<_>>();
        for piece in 0..input.pieces {
            if piece > 0 && piece + 1 < input.pieces {
                let (data, reservation) = input.next(true)?;
                held.push_back((Arc::new(data), reservation));
            }
            let (own, reservation) = held.pop_front().expect("there's one for each piece");
            let next = held.front().map(|(data, _)| data.clone());
            let more = More::Part(self.single_chunk(own.ranges[0].len()), Box::new(Part::new(links.clone(), piece, (piece * self.scan.pieces.size) as u64, own, next, piece + 2 == input.pieces)));
            // Where it starts in the output isn't known.
            send(Morsel { file, piece, start: (piece as u64) << super::BITS_IN_PIECE, more }, Fetched::nothing(self.scan.buffers.clone(), reservation))?;
        }
        Ok(true)
    }
}

/// The pieces of a file as they are read.
pub struct Input<'a, 'q> {
    pub streams: &'a Streams<'a, 'q>,
    file: &'a LineFile,
    /// The number of its first morsel.
    first: usize,
    pub pieces: usize,
    /// The next one to read, after those that are being read.
    next: usize,
    reads: VecDeque<(JoinHandle<Result<Fetched>>, Option<Reservation>)>,
}

impl Input<'_, '_> {
    /// The next piece, and room for what comes out of it. Whoever has other pieces that weren't passed on can't wait for room, because that may never come. So then, there may be none.
    pub fn next(&mut self, has_others: bool) -> Ended<(Fetched, Option<Reservation>)> {
        let Streams { scan, budget, .. } = self.streams;
        let Scan { table, progress, pieces: Pieces { size, chunk, .. }, .. } = scan;
        while self.next < self.pieces && self.reads.len() <= self.streams.scan.ahead {
            if !progress.needs(self.first + 2 * self.next) {
                break;
            }
            let start = self.next as u64 * *size as u64;
            let range = start..self.file.size.min(start + *size as u64);
            let bytes = (range.end - range.start) as usize + chunk + 2 * LINES_SLACK;
            let reservation = match budget.try_reserve(bytes) {
                // What's there already can go on without this one.
                None if !self.reads.is_empty() => break,
                None if !has_others => Some(self.wait_for(budget.reserve(bytes))?),
                reservation => reservation,
            };
            let fetch = Fetch::new(self.file.storage.clone(), vec![range], 0);
            self.reads.push_back((table.io.spawn(fetch.run(scan.buffers.clone(), None)), reservation));
            self.next += 1;
        }
        let (read, reservation) = self.reads.pop_front().ok_or(None)?;
        let data = self.wait_for(read)?.expect("reading doesn't panic").map_err(|error| Some(error.into()))?;
        Ok((data, reservation))
    }

    fn wait_for<T>(&self, work: impl Future<Output = T>) -> Ended<T> {
        self.streams.scan.table.io.block_on(async {
            tokio::select! {
                biased;
                () = self.streams.scan.progress.stopped() => Err(None),
                done = work => Ok(done),
            }
        })
    }
}

impl Drop for Input<'_, '_> {
    fn drop(&mut self) {
        self.reads.iter().for_each(|(read, _)| read.abort());
    }
}
