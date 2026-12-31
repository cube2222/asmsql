//! Tables whose files are still being found and opened while a query reads them.
//!
//! With many small files, finding and opening them takes much longer than anything else, above all on S3. But most queries don't need to know all files before they start:
//!
//! ```text
//! SELECT * FROM 's3://logs/*.csv' LIMIT 10        needs one page of the listing, and the first files
//! SELECT day, count(*) FROM 's3://logs/*.csv' ... can read the first files while others are still being found
//! ```
//!
//! So the query is planned with the first files, as if nothing was known about the values and rows of the others. These come in **chunks**: tables of their own with the same columns, which consist of
//! whatever was found and opened since the last one. All threads work on several of them at the same time.
//!
//! The first files say what the columns are. If a later one doesn't have a column that the query needs, or a value that can't be converted to its type, that's an error.
//!
//! All of this is only possible if a statement reads the files once. If it doesn't, or if it's better to know more about the files, [`Error::NeedsAllFiles`] says so before any of them is read.
//! Then all files are opened first, as if this didn't exist.

use crate::{
    ColumnBuffers, Engine, Error, Result, Table,
    batch::TextKernels,
    converted::{ADVICE, Casts},
    file_columns::Folders,
    file_table::{Contents, FileTable},
    find::{File, Files, Wanted},
    limit::{QueryMemory, ReadMemory},
    lines::{self, Failure, LineFile, LineTable, Streams},
    opening::Opening,
    parquet::{self, DIFFERENT, ParquetFile, Reading, Skipping, parts::Sharing},
    schedule::{self, Budget, Fetched, Helpers, Stop},
    sink::Sink,
};
use extension::OpenFile;
use compiler::{Column, Estimate, Facts, Hashing, Origin, Part, Pipelines, Plan, Scan, Schema, Then, grouped};
use std::{
    collections::{BTreeSet, HashMap, VecDeque},
    sync::{
        Arc, Mutex,
        atomic::{AtomicUsize, Ordering::Relaxed},
    },
    time::Duration,
};
use futures_util::{StreamExt, stream::{self, poll_fn}};
use tokio::{
    sync::{Notify, OwnedSemaphorePermit, Semaphore, mpsc},
    task::JoinSet,
    time::timeout,
};

pub struct GrowingTable {
    pub files: Arc<Files>,
    pub wanted: Wanted,
    /// The first files. What their folders are called decides about the types of these columns.
    pub first: Arc<Table>,
    folders: Folders,
    facts: Facts,
}

/// The query is planned as if there were never more rows than this, as in [`Facts::unknown`]. If there are, it needs another plan.
const MOST_ROWS: usize = u32::MAX as usize;

/// If there are probably more rows than this, the query doesn't even start like that. Otherwise, it would have to start again once it's clear.
const MANY_ROWS: u128 = MOST_ROWS as u128 / 2;

/// If only a part of the files was found, there are probably this many times as many.
const UNKNOWN_FILES: usize = 100;

/// If a query probably doesn't need all files, it asks for more of them once it's done with those before. How many goes by the rows that were found so far. If nobody knows that, it's this many
/// times as many as before, and at first as many as in the first table.
const GROWTH: usize = 4;

/// It asks for at least so many, because reading several files at the same time doesn't take longer than a single one.
const LEAST_FILES: usize = 16;

/// How long to wait before looking again whether anything else is needed.
const LOOK_AGAIN: Duration = Duration::from_millis(5);

/// How much a file counts at least while it's in memory.
const UNIT: usize = 1024;

impl GrowingTable {
    pub async fn new(files: Arc<Files>, first: Arc<Table>, wanted: Wanted) -> GrowingTable {
        // While folders were searched for, there may have been others.
        let of_first = first.as_files();
        let folders = if wanted.is_all() { of_first.folders() } else { wanted.folders().clone() };
        let first = if folders == of_first.folders() { first } else { Arc::new(of_first.with_folders(folders.clone()).into()) };
        let state = files.state.lock().await;
        let rows = usual_rows(first.as_files(), state.files.len().max(1));
        let rows = if state.has_all() { rows } else { rows * UNKNOWN_FILES as u128 };
        drop(state);
        let columns = first.facts().columns.iter().map(|column| Column::any(column.ty, true)).collect();
        let facts = Facts { most_rows: MOST_ROWS, estimated_rows: Estimate(rows.min(MOST_ROWS as u128) as usize), columns };
        GrowingTable { files, wanted, first, folders, facts }
    }

    pub fn are_by_name(&self) -> bool {
        self.files.are_by_name()
    }

    pub fn first(&self) -> &FileTable {
        self.first.as_files()
    }

    pub fn facts(&self) -> Facts {
        self.facts.clone()
    }

    pub fn schema(&self) -> Schema {
        Schema { facts: self.facts(), ..self.first.schema() }
    }

    /// Whether it's a good idea to run a part of a statement like this.
    pub fn is_enough_for(&self, part: &Part, hashing: Hashing) -> bool {
        let is_scan = matches!(part.plan.source(), Plan::Scan { origin: Origin::Table(_), .. });
        // If it's only an attempt, or a part of a recursion, it runs again.
        let is_final = matches!(part.then, Then::Return(_) | Then::Store { unless: None, adds_to: None, .. } | Then::Constant(..)) && part.enough.is_none();
        if !is_final || !is_scan {
            return false;
        }
        let Ok(Pipelines { scan, .. }) = Pipelines::new(&part.plan, hashing) else { return false };
        let first = self.first();
        if scan.columns.iter().any(|column| first.numbers_rows(column.number)) {
            return false;
        }
        // Nobody knows where rows are before they are read.
        if first.known().is_none() {
            return true;
        }
        // What's known about the pieces often answers it without reading anything else, or says what to read first.
        let needs_all = part.plan.over_extremes(&|_| true).is_some() || scan.best_first.is_some() || scan.finds_places;
        // Small files are read as a whole when they are opened. For others, that doesn't take long compared to reading them, and it's better to know what's in all of their footers.
        !needs_all && (scan.can_end_early || first.in_memory > 0)
    }

    /// Whether a scan of these columns needs one that comes from a folder.
    fn needs_folders(&self, reads: &BTreeSet<usize>) -> bool {
        reads.iter().any(|column| self.first().is_folder(*column))
    }

    /// An error if the folders of a file aren't like those of the first ones.
    fn check_folders(&self, file: &str) -> Result<()> {
        let Some((name, difference)) = self.folders.difference(file) else { return Ok(()) };
        if self.are_by_name() {
            return Err(Error::NeedsAllFiles);
        }
        let first = self.first().files()[0].name();
        let ty = self.folders.type_of(name);
        Err(compiler::Error::Unsupported(format!("column `{name}`, {DIFFERENT}: it's {ty} in {first}, and {difference}. {ADVICE}")).into())
    }

    /// Makes a table of some files, of which a scan only needs these columns.
    fn chunk(&self, Opened { files, memory }: Opened, reads: &BTreeSet<usize>, engine: &Engine) -> Result<Chunk> {
        let storages = files.iter().map(|file| file.file.clone()).collect();
        let contents = match &self.first().contents {
            Contents::Lines(first) => self.of_lines(first, files.into_iter().map(LineFile::from).collect()),
            Contents::Parquet(first) => Contents::Parquet(first.with_files(files.into_iter().map(ParquetFile::from).collect(), reads, engine.options.time_zone)?),
        };
        Ok(Chunk { table: self.first().with_contents(contents, storages), memory })
    }

    fn of_lines(&self, first: &LineTable, files: Vec<LineFile>) -> Contents {
        let table = first.with_files(files);
        Contents::Lines(if self.are_by_name() { table.of_first_files() } else { table })
    }

    /// The first files, if they are needed.
    fn first_chunk(&self) -> Option<Chunk> {
        let first = self.first();
        let is_wanted = |name: String| self.wanted.has(&name);
        let table = match &first.contents {
            // It's only one, because opening it says what the columns are.
            Contents::Parquet(_) => is_wanted(first.files()[0].name()).then(|| first.clone())?,
            Contents::Lines(table) => {
                let files: Vec<LineFile> = table.line_files().iter().filter(|file| is_wanted(file.name())).cloned().collect();
                let storages = files.iter().map(LineFile::storage).collect();
                (!files.is_empty()).then(|| first.with_contents(self.of_lines(table, files), storages))?
            }
        };
        Some(Chunk { table, memory: vec![] })
    }
}

/// About how many rows so many files have, if they are like these.
fn usual_rows(first: &FileTable, files: usize) -> u128 {
    first.facts().estimated_rows.0 as u128 * files as u128 / first.files().len() as u128
}

/// The next files of a table, with permits for those that are in memory.
struct Opened {
    files: Vec<OpenFile>,
    memory: Vec<OwnedSemaphorePermit>,
}

/// Some of the files.
struct Chunk {
    table: FileTable,
    memory: Vec<OwnedSemaphorePermit>,
}

/// Finds and opens the files after the first ones.
struct Incoming<'a> {
    engine: &'a Engine,
    table: &'a GrowingTable,
    /// The names of those that are a part of the first table.
    first: BTreeSet<String>,
    needs_folders: bool,
    /// Whether the query can end before all of them were read.
    can_end_early: bool,
    /// How many of the files that were found were looked at.
    seen: usize,
    waiting: VecDeque<File>,
    opening: JoinSet<Result<(OpenFile, OwnedSemaphorePermit)>>,
    /// How many may be opened at the same time. If the query probably doesn't need all of them, that's few at first.
    at_once: usize,
    memory: Arc<Semaphore>,
    most: usize,
    open: Opening,
}

impl Incoming<'_> {
    /// Decides how many files to ask for, given how many rows are wanted, how many were found, and how many files these are from. Without any, it's probably one that's rare, and then all
    /// files are asked for right away.
    fn expect(&mut self, [wanted, found]: [usize; 2], files: usize) {
        if self.at_once != usize::MAX {
            let more = (files as u128 * wanted.saturating_sub(found) as u128 * 5 / 4).checked_div(found as u128);
            self.at_once = more.map_or(usize::MAX, |more| (more as usize).max(LEAST_FILES));
        }
    }

    /// `None` after the last ones.
    async fn next(&mut self) -> Result<Option<Opened>> {
        let state = &mut *self.table.files.state.lock().await;
        if self.at_once == usize::MAX {
            state.hurry();
        }
        loop {
            // Listing the files takes much less time than reading that many rows.
            if state.has_all() && !self.can_end_early && usual_rows(self.table.first(), state.files.len()) > MANY_ROWS {
                return Err(Error::NeedsAllFiles);
            }
            // Those that were found, also before the query started.
            for file in &state.files[self.seen..] {
                let name = file.name();
                if self.table.wanted.has(&name) && !self.first.remove(&name) {
                    if self.needs_folders {
                        self.table.check_folders(&name)?;
                    }
                    self.waiting.push_back(file.clone());
                }
            }
            self.seen = state.files.len();
            // Then opening them takes no time.
            if !self.table.files.format.knows_columns() {
                if !self.waiting.is_empty() {
                    let count = self.waiting.len().min(self.at_once);
                    let files = self.open.open_all(self.waiting.drain(..count).collect(), self.engine.options.threads).await?;
                    self.at_once = self.at_once.saturating_mul(GROWTH);
                    state.look_ahead();
                    return Ok(Some(Opened { files, memory: vec![] }));
                }
                if state.more().await?.is_none() {
                    return Ok(None);
                }
                continue;
            }
            while self.opening.len() < self.at_once
                && let Some(file) = self.waiting.pop_front()
            {
                let (memory, most, open) = (self.memory.clone(), self.most, self.open.clone());
                self.opening.spawn(async move {
                    let size = file.first_read().max(UNIT).div_ceil(UNIT).min(most);
                    let permit = memory.acquire_many_owned(size as u32).await.expect("it's never closed");
                    let file = open.open(file).await?;
                    Ok((file, permit))
                });
            }
            let needs_more = self.waiting.is_empty() && !state.has_all();
            if self.opening.is_empty() && !needs_more {
                return Ok(None);
            }
            tokio::select! {
                biased;
                Some(file) = self.opening.join_next() => {
                    let mut files = vec![file.expect("opening doesn't panic")?];
                    while let Some(file) = self.opening.try_join_next() {
                        files.push(file.expect("opening doesn't panic")?);
                    }
                    // If they come in small steps, nobody asks for more than that.
                    while self.at_once != usize::MAX && let Some(file) = self.opening.join_next().await {
                        files.push(file.expect("opening doesn't panic")?);
                    }
                    if self.at_once != usize::MAX {
                        // Then a limit usually returns the same rows each time.
                        files.sort_by_cached_key(|(file, _)| file.file.name());
                    }
                    self.at_once = self.at_once.saturating_mul(GROWTH);
                    state.look_ahead();
                    let (files, memory) = files.into_iter().unzip();
                    return Ok(Some(Opened { files, memory }));
                }
                more = state.more(), if needs_more => { more?; }
            }
        }
    }
}

/// A chunk while threads work on it.
struct Running<'a> {
    table: FileTable,
    of: RunningChunk<'a>,
    /// What its files take while they are in memory.
    _memory: Vec<OwnedSemaphorePermit>,
    /// How many morsels aren't done yet.
    left: AtomicUsize,
}

enum RunningChunk<'a> {
    Lines(lines::Scan<'a>),
    Parquet(Skipping),
}

/// A piece of the chunk with this number.
struct Morsel(usize, MorselOf);

enum MorselOf {
    Lines(lines::Morsel, Fetched),
    /// Other threads can get parts of it, so they share its data.
    Parquet(parquet::Morsel, Arc<Fetched>),
}

/// The same before its data is there.
enum ToFetch {
    Lines(lines::Morsel),
    Parquet(parquet::Morsel),
}

impl Engine {
    /// Reads such a table with several threads, like [`Engine::scan_one`].
    pub(crate) fn scan_growing<S: Sink + Send>(&self, table: &GrowingTable, scan: &Scan, stop: &Stop, memory: &QueryMemory, start: impl Fn() -> Result<S> + Sync) -> Result<Vec<S>> {
        let kernels = &TextKernels::new(&scan.columns, memory);
        let facts = || table.facts();
        let in_files = &table.first().wanted(scan);
        let wanted = &in_files.wanted;
        let casts = &Casts::new(scan, &facts, memory);
        let (sender, ready) = crossbeam_channel::unbounded::<Result<Morsel>>();
        let (is_done, rows, failure) = (&Notify::new(), &AtomicUsize::new(0), &Failure::default());
        let chunks: &Mutex<HashMap<usize, Arc<Running>>> = &Mutex::default();
        let conditions = scan.conditions.iter().map(|condition| condition.column).chain(scan.text_conditions.iter().map(|condition| condition.column));
        let reads: BTreeSet<usize> = scan.reads().into_iter().chain(conditions).chain(scan.key_conditions.iter().map(|condition| condition.column)).chain(scan.text_key_conditions.iter().map(|condition| condition.column)).collect();

        // How far to read ahead.
        let most = self.options.memory / 2;
        let (budget, threads, pieces) = match &table.first().contents {
            Contents::Lines(first) => {
                let (pieces, in_order) = first.pieces(scan.enough, self.options.threads);
                let one = first.usual_bytes(pieces);
                let budget = match scan.enough {
                    _ if in_order => Budget::new(one, one),
                    Some(rows) => Budget::new(first.usual_size(rows).saturating_add(one), most),
                    None if scan.can_end_early => Budget::new(self.options.threads * one, most),
                    None => Budget::new(most, most),
                };
                let each = first.usual_memory(wanted, pieces);
                (budget, if in_order { 1 } else { self.options.threads.min((memory.left() / 2 / each.max(1)).max(1)) }, Some(pieces))
            }
            Contents::Parquet(_) => (Budget::new(if scan.can_end_early { most.min(self.options.threads << 20) } else { most }, most), self.options.threads, None),
        };
        // Whoever makes the morsels waits if nobody needs them yet.
        let (to_fetch, mut morsels) = mpsc::channel(if scan.can_end_early { 1 } else { 1 << 10 });
        let make = |(number, morsel): (usize, ToFetch), data: Fetched| match morsel {
            ToFetch::Lines(morsel) => Morsel(number, MorselOf::Lines(morsel, data)),
            ToFetch::Parquet(morsel) => Morsel(number, MorselOf::Parquet(morsel, Arc::new(data))),
        };
        let fetching = self.io.spawn(schedule::fetch_all(poll_fn(move |context| morsels.poll_recv(context)), make, sender.clone(), budget.clone(), self.read_buffers.clone(), stop.clone()));

        let units = (most / UNIT).min(Semaphore::MAX_PERMITS).min(u32::MAX as usize);
        let first = table.first().names_of_files().into_iter().collect();
        let at_once = if scan.can_end_early { table.first().files().len() } else { usize::MAX };
        let mut incoming = Incoming { engine: self, table, first, needs_folders: table.needs_folders(&reads), can_end_early: scan.can_end_early, seen: 0, waiting: VecDeque::new(), opening: JoinSet::new(), at_once, memory: Arc::new(Semaphore::new(units)), most: units, open: Opening::new(table.files.format.clone(), usize::MAX) };
        let given = &AtomicUsize::new(0);
        let work = |(sink, buffers, memory): &mut (S, ColumnBuffers, ReadMemory), Morsel(number, morsel), helpers: &Helpers, give: &dyn Fn(Morsel)| {
            let chunk = chunks.lock().unwrap()[&number].clone();
            match (&chunk.of, &chunk.table.contents, morsel) {
                (RunningChunk::Lines(scan), _, MorselOf::Lines(morsel, data)) => {
                    let ColumnBuffers { lines, outputs, .. } = buffers;
                    chunk.table.read(morsel.file, (kernels, in_files, casts), None, (outputs, memory), sink, |to| scan.run(morsel, data, lines, memory, to, stop))?;
                }
                (RunningChunk::Parquet(skipping), Contents::Parquet(table), MorselOf::Parquet(morsel, data)) => {
                    let give = |morsel| {
                        chunk.left.fetch_add(1, Relaxed);
                        give(Morsel(number, MorselOf::Parquet(morsel, data.clone())));
                    };
                    let sharing = Sharing { helpers, give: &give, least: self.options.parts.least, given };
                    let reading = Reading { skipping, wanted, stop };
                    let ColumnBuffers { parquet, outputs, .. } = buffers;
                    chunk.table.read(morsel.file, (kernels, in_files, casts), None, (outputs, memory), sink, |to| table.run(morsel, &data, &reading, parquet, memory, to, &sharing))?;
                }
                _ => unreachable!("morsels belong to their chunk"),
            }
            // Then its files don't take memory anymore.
            if chunk.left.fetch_sub(1, Relaxed) == 1 {
                chunks.lock().unwrap().remove(&number);
                is_done.notify_one();
            }
            Ok(())
        };
        let start = || Ok((start()?, self.column_buffers.lock().unwrap().pop().unwrap_or_default(), ReadMemory::new(memory)));

        let (workers, found) = std::thread::scope(|scope| {
            let failed = sender.clone();
            let mut find = move || -> Result<(usize, usize)> {
                if !scan.can_end_early {
                    self.io.block_on(async { table.files.state.lock().await.hurry() });
                }
                let (mut number, mut morsels, mut files) = (0, 0, 0);
                let mut next = table.first_chunk();
                let mut streaming: Vec<std::thread::ScopedJoinHandle<()>> = vec![];
                loop {
                    let chunk = match next.take() {
                        Some(chunk) => chunk,
                        None => {
                            let next = async {
                                // These may have had enough rows. If one of them fails, nobody reads what comes after it, so they are never done.
                                while incoming.at_once != usize::MAX && stop.needs(morsels) && !chunks.lock().unwrap().is_empty() {
                                    _ = timeout(LOOK_AGAIN, is_done.notified()).await;
                                }
                                if let Some(progress) = stop.progress() {
                                    incoming.expect(progress, files);
                                }
                                if stop.needs(morsels) { incoming.next().await } else { Ok(None) }
                            };
                            let opened = self.io.block_on(async {
                                tokio::select! {
                                    biased;
                                    () = stop.stopped() => Ok(None),
                                    opened = next => opened,
                                }
                            })?;
                            let Some(opened) = opened else { break };
                            table.chunk(opened, &reads, self)?
                        }
                    };
                    let mut streamed = vec![];
                    let Chunk { table, memory: held } = chunk;
                    files += table.files().len();
                    let (of, left, mut to_read) = match &table.contents {
                        Contents::Lines(lines) => {
                            let (needed, pieces) = (&table.needed_files(scan), pieces.expect("it's known how to split them"));
                            streamed = lines.streams(needed, pieces);
                            let to_read = lines.morsels(needed, pieces, morsels).map(move |(morsel, fetch)| ((number, ToFetch::Lines(morsel)), fetch));
                            let (numbers, count) = lines.count_morsels(needed, pieces);
                            let scan = lines::Scan::new(lines.clone(), needed, pieces, morsels, wanted, memory, &self.read_buffers, failure).with_limit(rows, MOST_ROWS);
                            morsels += numbers;
                            (RunningChunk::Lines(scan), count, stream::iter(to_read).boxed())
                        }
                        Contents::Parquet(parquet) => {
                            if rows.fetch_add(parquet.sizes().sum(), Relaxed) > MOST_ROWS {
                                return Err(Error::NeedsAllFiles);
                            }
                            let skipping = Skipping::new(parquet, wanted, scan, false, self.options.skip);
                            let (to_read, numbers) = parquet.morsels_after(morsels, wanted, table.needed(scan));
                            let count = to_read.len();
                            morsels += numbers;
                            let to_read = parquet.narrowed(to_read, wanted, skipping.clone(), stop).map(move |(morsel, fetch)| ((number, ToFetch::Parquet(morsel)), fetch));
                            (RunningChunk::Parquet(skipping), count, to_read.boxed())
                        }
                    };
                    if left > 0 {
                        let chunk = Arc::new(Running { table, of, _memory: held, left: AtomicUsize::new(left) });
                        chunks.lock().unwrap().insert(number, chunk.clone());
                        if !streamed.is_empty() {
                            // These threads are busy enough with one chunk.
                            streaming.drain(..).for_each(|thread| thread.join().unwrap_or_else(|panic| std::panic::resume_unwind(panic)));
                            let (files, progress) = (Arc::new(streamed), Arc::new(lines::Progress::default()));
                            for _ in 0..files.len().min(threads) {
                                let (chunk, sender, files, progress, budget) = (chunk.clone(), sender.clone(), files.clone(), progress.clone(), budget.clone());
                                streaming.push(scope.spawn(move || {
                                    let RunningChunk::Lines(scan) = &chunk.of else { unreachable!("only these are decompressed like that") };
                                    let ahead = if threads == 1 { 0 } else { 2 };
                                    let send = |piece: Result<(lines::Morsel, Fetched)>| sender.send(piece.map(|(morsel, data)| Morsel(number, MorselOf::Lines(morsel, data)))).is_ok();
                                    Streams { scan, files: &files, progress: &progress, threads, ahead, io: &self.io, budget, memory, stop }.run(&send);
                                }));
                            }
                        }
                    }
                    let is_open = self.io.block_on(async {
                        while let Some(morsel) = to_read.next().await {
                            let is_open = tokio::select! {
                                biased;
                                () = stop.stopped() => false,
                                sent = to_fetch.send(morsel) => sent.is_ok(),
                            };
                            if !is_open {
                                return false;
                            }
                        }
                        true
                    });
                    number += 1;
                    if !is_open || !stop.needs(morsels) {
                        break;
                    }
                }
                Ok((files, number))
            };
            // Once this thread is done, there's nothing left to fetch. The others only have to know that it failed.
            let finding = scope.spawn(move || find().inspect_err(|_| _ = failed.send(Err(Error::NeedsAllFiles))));
            let workers = schedule::run_sharing(threads, threads, ready, stop, start, work);
            (workers, finding.join().unwrap_or_else(|panic| std::panic::resume_unwind(panic)))
        });
        self.io.block_on(fetching).unwrap_or_else(|error| std::panic::resume_unwind(error.into_panic()));
        // If finding the files has failed, that's why the others stopped.
        let (files, chunks) = found?;
        stop.note(|| format!("  read {} files in {} parts, while others were still being searched for and opened", grouped(files), grouped(chunks)));
        parquet::parts::note_given(given, stop);
        let (sinks, mut buffers): (Vec<S>, Vec<_>) = workers?.into_iter().map(|(sink, buffers, _)| (sink, buffers)).unzip();
        self.column_buffers.lock().unwrap().append(&mut buffers);
        failure.take().map_or(Ok(sinks), Err)
    }
}
