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
    converted::Casts,
    file_columns::Folders,
    file_table::FileTable,
    from_file::RowLimit,
    find::{File, Files, Wanted},
    limit::{QueryMemory, ReadMemory},
    opening::Opening,
    reader::{Giving, ScanProgress, fitting, note_given},
    schedule::{self, Helpers, Stop, Waiting},
    sink::Sink,
};
use compiler::{Column, Estimate, Facts, Hashing, Origin, Part, Pipelines, Plan, Scan, Schema, Then};
use extension::{ADVICE, Budget, DIFFERENT, Fetched, OpenFile, Progress, ReadWith, Reader, Reading, Taken, grouped};
use std::{
    collections::{BTreeSet, HashMap, VecDeque},
    sync::{
        Arc, Mutex,
        atomic::{AtomicUsize, Ordering::Relaxed},
    },
    time::Duration,
};
use futures_util::{StreamExt, stream::poll_fn};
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
    /// The same, as they were opened.
    opened: Vec<OpenFile>,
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
        let opened = state.first.as_ref().expect("they were opened for this").files.clone();
        drop(state);
        let columns = first.facts().columns.iter().map(|column| Column::any(column.ty, true)).collect();
        let facts = Facts { most_rows: MOST_ROWS, estimated_rows: Estimate(rows.min(MOST_ROWS as u128) as usize), columns };
        GrowingTable { files, wanted, first, opened, folders, facts }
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
    fn chunk(&self, Opened { files, memory }: Opened, reads: &BTreeSet<usize>) -> Result<Chunk> {
        Ok(Chunk { table: self.first().more(&self.files.format, files, reads)?, memory })
    }

    /// The first files, if they are needed.
    fn first_chunk(&self, reads: &BTreeSet<usize>) -> Result<Option<Chunk>> {
        let files: Vec<OpenFile> = self.opened.iter().filter(|file| self.wanted.has(&file.file.name())).cloned().collect();
        if files.is_empty() { Ok(None) } else { self.chunk(Opened { files, memory: vec![] }, reads).map(Some) }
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
    // It has some of the table, so it comes first.
    reader: Box<dyn Reader + 'a>,
    table: FileTable,
    /// What it has read for this scan.
    _prepared: Taken<'a>,
    /// What its files take while they are in memory.
    _memory: Vec<OwnedSemaphorePermit>,
    /// How many parts aren't done yet.
    left: AtomicUsize,
    /// If it has pieces: how many rows these have, and how many were read.
    known_rows: Option<usize>,
    rows: AtomicUsize,
}

/// A part of the chunk with this number.
struct OfChunk(usize, extension::Part);

impl Waiting for OfChunk {
    fn part(&self) -> &extension::Part {
        &self.1
    }
}

impl Engine {
    /// Reads such a table with several threads, like [`Engine::scan_one`].
    pub(crate) fn scan_growing<S: Sink + Send>(&self, table: &GrowingTable, scan: &Scan, stop: &Stop, memory: &QueryMemory, start: impl Fn() -> Result<S> + Sync) -> Result<Vec<S>> {
        let kernels = &TextKernels::new(&scan.columns, memory);
        let facts = || table.facts();
        let in_files = &table.first().wanted(scan);
        let wanted = &in_files.wanted;
        let casts = &Casts::new(scan, &facts, memory);
        let (sender, ready) = crossbeam_channel::unbounded::<Result<OfChunk>>();
        let (is_done, rows) = (&Notify::new(), &AtomicUsize::new(0));
        let own_progress = Arc::new(ScanProgress::new(stop));
        let progress: &Arc<dyn Progress> = &(own_progress.clone() as _);
        let chunks: &Mutex<HashMap<usize, Arc<Running>>> = &Mutex::default();
        let conditions = scan.conditions.iter().map(|condition| condition.column).chain(scan.text_conditions.iter().map(|condition| condition.column));
        let reads: BTreeSet<usize> = scan.reads().into_iter().chain(conditions).chain(scan.key_conditions.iter().map(|condition| condition.column)).chain(scan.text_key_conditions.iter().map(|condition| condition.column)).collect();

        // The rest is for files that are open.
        let most = self.options.memory / 2;
        let with = |first| ReadWith {
            wanted,
            chosen: None,
            finds_places: scan.finds_places,
            is_sample: false,
            is_alone: false,
            threads: self.options.threads,
            most,
            first,
            memory,
            buffers: &self.read_buffers,
            progress,
        };
        // The first files say how far to read ahead.
        let Reading { each, ahead: [start_with, most_ahead], in_order, .. } = table.first().start(scan, with(0));
        let (budget, threads) = (Budget::new(start_with, most_ahead), if in_order { 1 } else { fitting(self.options.threads, each, memory, stop) });
        // Whoever makes the morsels waits if nobody needs them yet.
        let (to_fetch, mut morsels) = mpsc::channel(if scan.can_end_early { 1 } else { 1 << 10 });
        let make = |OfChunk(number, part): OfChunk, data: Fetched| OfChunk(number, extension::Part { data: Some(data), ..part });
        let fetching = self.io.spawn(schedule::fetch_all(poll_fn(move |context| morsels.poll_recv(context)), make, sender.clone(), budget.clone(), self.read_buffers.clone(), stop.clone()));

        let units = (most / UNIT).min(Semaphore::MAX_PERMITS).min(u32::MAX as usize);
        let first = table.first().names_of_files().into_iter().collect();
        let at_once = if scan.can_end_early { table.first().files().len() } else { usize::MAX };
        let mut incoming = Incoming { engine: self, table, first, needs_folders: table.needs_folders(&reads), can_end_early: scan.can_end_early, seen: 0, waiting: VecDeque::new(), opening: JoinSet::new(), at_once, memory: Arc::new(Semaphore::new(units)), most: units, open: Opening::new(table.files.format.clone(), usize::MAX, table.files.kept.clone()) };
        let given = &AtomicUsize::new(0);
        let work = |(sink, buffers, memory): &mut (S, ColumnBuffers, ReadMemory), OfChunk(number, part), helpers: &Helpers, give: &dyn Fn(OfChunk)| {
            let chunk = chunks.lock().unwrap()[&number].clone();
            let give = |part| {
                given.fetch_add(1, Relaxed);
                chunk.left.fetch_add(1, Relaxed);
                give(OfChunk(number, part));
            };
            let helping = Giving { helpers, give: &give };
            let limit = match chunk.known_rows {
                // All of them have been counted together already.
                Some(most) => RowLimit { most, rows: &chunk.rows, is_known: true, name: Some(chunk.table.first()) },
                None => RowLimit { most: MOST_ROWS, rows, is_known: false, name: None },
            };
            chunk.table.run((&*chunk.reader, part), (kernels, in_files, casts), None, (buffers, memory, limit), sink, &helping)?;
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
                let mut next = table.first_chunk(&reads)?;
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
                            table.chunk(opened, &reads)?
                        }
                    };
                    let Chunk { table, memory: held } = chunk;
                    let held_before = table.held();
                    self.prepare(&table, &wanted.hints, memory, stop)?;
                    // Unlike other tables, it's gone before the end of the statement.
                    let prepared = Taken::kept(table.held() - held_before, memory);
                    files += table.files().len();
                    let Reading { parts, reader, count: Some(left), numbers: Some(numbers), .. } = table.start(scan, with(morsels)) else { unreachable!("tables of files know it") };
                    let known_rows = table.known().map(|known| known.table.pieces().iter().map(|piece| piece.rows).sum());
                    if known_rows.is_some_and(|known| rows.fetch_add(known, Relaxed) > MOST_ROWS) {
                        return Err(Error::NeedsAllFiles);
                    }
                    morsels += numbers;
                    let mut to_read = parts.map(move |part| part.map(|(part, fetch)| (OfChunk(number, part), fetch)));
                    if left > 0 {
                        let feeders = reader.feeders();
                        let chunk = Arc::new(Running { reader, table, _prepared: prepared, _memory: held, left: AtomicUsize::new(left), known_rows, rows: AtomicUsize::new(0) });
                        chunks.lock().unwrap().insert(number, chunk.clone());
                        if feeders > 0 {
                            // These threads are busy enough with one chunk.
                            streaming.drain(..).for_each(|thread| thread.join().unwrap_or_else(|panic| std::panic::resume_unwind(panic)));
                            for _ in 0..feeders.min(threads) {
                                let (chunk, sender, budget) = (chunk.clone(), sender.clone(), budget.clone());
                                streaming.push(scope.spawn(move || chunk.reader.feed(&budget, threads, &|part| sender.send(part.map(|part| OfChunk(number, part)).map_err(Error::from)).is_ok())));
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
        note_given(given, stop);
        let (sinks, mut buffers): (Vec<S>, Vec<_>) = workers?.into_iter().map(|(sink, buffers, _)| (sink, buffers)).unzip();
        self.column_buffers.lock().unwrap().append(&mut buffers);
        own_progress.take_failure().map_or(Ok(sinks), Err)
    }
}
