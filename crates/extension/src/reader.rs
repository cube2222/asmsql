//! Reading a table. It makes [parts](Part), which the engine passes on together with what they need, and a [`Reader`], which goes through them on all threads:
//!
//! ```text
//! parts (a stream) → fetching, as far ahead as there's room → threads: Reader::run → PassOn → the query
//! ```

use crate::{Bound, BoxFuture, Budget, BufferPool, Error, Fetch, Fetched, Memory, ReadBatch, ReadMemory, Result, Start, Wanted, WantedColumn};
use futures_core::stream::BoxStream;
use std::{any::Any, ops::Range, sync::Arc};

/// What a thread takes at once.
pub struct Part {
    /// The one of its first morsel. If the table has an order, its morsels are numbered in it.
    pub number: usize,
    pub file: usize,
    /// If single rows are [read again](Chosen): which [parts of the table](crate::Pieces::parts) this has.
    pub of_table: Range<usize>,
    /// If only the best rows are needed: the first start that its rows can have by each [key](crate::BestRows). Without any, nothing is known about them.
    pub least: Vec<Start>,
    /// Whatever the reader wants to remember.
    pub own: Box<dyn Any + Send>,
    /// What was fetched for it.
    pub data: Option<Fetched>,
}

impl Part {
    /// The one with this number, in a file, and with whatever the reader wants to remember.
    pub fn new(number: usize, file: usize, own: impl Any + Send) -> Part {
        Part { number, file, of_table: 0..0, least: vec![], own: Box::new(own), data: None }
    }

    /// What the reader has remembered. It has to have this type, and can only be taken once.
    pub fn take_own<T: 'static>(&mut self) -> T {
        *std::mem::replace(&mut self.own, Box::new(())).downcast().expect("`read` has put it there")
    }

    /// Whether any of its rows can still be needed. For a part with several morsels, that's the first one.
    pub fn is_needed(&self, progress: &dyn Progress) -> bool {
        !progress.is_stopped() && progress.needs(self.number) && progress.is_needed(&self.least)
    }
}

/// What a scan needs of some files, going by everything that the engine knows about them.
pub struct NeededFiles {
    /// For each file, whether it's needed.
    pub files: Vec<bool>,
    /// If the table has [pieces](crate::Pieces): the numbers of those that are needed, in the order of the table. No others may be read, because what the engine knows about them can be a part of
    /// the result already.
    pub pieces: Vec<usize>,
    /// If only the [best rows](crate::BestRows) are needed.
    pub best: Option<BestPieces>,
    /// Whether the files are somewhere else, so that every read takes a while to start.
    pub is_remote: bool,
}

/// In which order to read some pieces, if only the best rows are needed.
pub struct BestPieces {
    /// Which ones come first, by their places among those that are needed.
    pub order: Vec<usize>,
    /// The first start that the rows of each one can have, for each key.
    pub least: Vec<Vec<Start>>,
    /// How many of them, from the first one on, probably have all of these rows.
    pub probably: usize,
}

/// Everything else that a scan knows and offers.
#[derive(Clone, Copy)]
pub struct ReadWith<'s> {
    pub wanted: &'s Wanted,
    /// If single rows are read again, which ones.
    pub chosen: Option<&'s dyn Chosen>,
    /// Whether every part of the table has to have its own number, also those that aren't read, because single rows are read again later.
    pub finds_places: bool,
    /// Whether it should only read a few rows, from many places.
    pub is_sample: bool,
    /// Whether these are all files of the table, and not only some of many.
    pub is_alone: bool,
    pub threads: usize,
    /// How many bytes can be fetched ahead of what's processed.
    pub most: usize,
    /// The number of the first morsel, if others come before these files.
    pub first: usize,
    pub memory: &'s dyn Memory,
    /// For reading or decompressing something in threads of its own. Everything else is fetched by the engine.
    pub buffers: &'s Arc<BufferPool>,
    pub progress: &'s Arc<dyn Progress>,
}

/// Which rows of a table are read again.
pub trait Chosen: Sync {
    /// Whether any of them is in these [parts of the table](crate::Pieces::parts).
    fn has_any(&self, parts: Range<usize>) -> bool;

    /// Where they are in some parts, which have so many rows in total, with few others in between.
    fn stretches(&self, parts: Range<usize>, rows: usize) -> Vec<Range<usize>>;
}

/// What the query knows so far. A reader asks for that before it starts with something that takes a while, such as a batch.
pub trait Progress: Send + Sync {
    /// Whether nothing more is needed at all, because there are enough rows, or the query was cancelled. Then a reader returns without an error.
    fn is_stopped(&self) -> bool;

    /// Waits until then.
    fn stopped(&self) -> BoxFuture<()>;

    /// Whether the rows of a morsel can still be needed, going by its number. If not, those after it aren't either.
    fn needs(&self, number: usize) -> bool;

    /// Whether some rows can still be among the [best ones](crate::BestRows), given the first start that they can have by each key. Without any, nothing is known about them.
    fn is_needed(&self, least: &[Start]) -> bool;

    /// Rows after this one aren't good enough anymore, going by the key with this number.
    fn tighten(&self, key: usize, bound: Bound);

    /// A row of this morsel can't be read. That's only an error if the rows before it aren't enough, and the first such error counts. So nobody needs what comes after it.
    fn fail_at(&self, number: usize, error: Error);

    /// Writes something down for whoever wants to know how the query ran.
    fn note(&self, text: &dyn Fn() -> String);
}

/// A number for people, such as 1,500,000. That's for [notes](Progress::note).
pub fn grouped(number: usize) -> String {
    let digits = number.to_string();
    let is_start = |at: usize| at > 0 && (digits.len() - at) % 3 == 0;
    digits.char_indices().flat_map(|(at, digit)| is_start(at).then_some(',').into_iter().chain([digit])).collect()
}

/// How much of the memory for files a query should use at first, if they are local. Reading further ahead makes queries slightly slower.
pub const START_MEMORY: usize = 32 << 20;

/// What a table makes of a scan.
pub struct Reading<'s> {
    /// With what has to be fetched for each of them. After an error, nobody asks for more.
    pub parts: BoxStream<'static, Result<(Part, Fetch)>>,
    pub reader: Box<dyn Reader + 's>,
    /// How many parts there are in all, also those that [feeders](Reader::feeders) make. A table of files always has to know it.
    pub count: Option<usize>,
    /// Whether threads that have nothing to do can get some of a part.
    pub may_share: bool,
    /// How many numbers the morsels in them have. The same goes for it.
    pub numbers: Option<usize>,
    /// About how much memory a thread takes.
    pub each: usize,
    /// How many bytes to fetch before anything is processed, and at most.
    pub ahead: [usize; 2],
    /// Whether only the first rows are needed, so that one thread should read one part after the other.
    pub in_order: bool,
}

impl<'s> Reading<'s> {
    /// So many parts with a morsel each, if that's known, for a reader that hardly needs any memory of its own. The engine fetches them as far ahead as there's room.
    pub fn new(count: Option<usize>, parts: BoxStream<'static, Result<(Part, Fetch)>>, reader: impl Reader + 's, with: &ReadWith) -> Reading<'s> {
        Reading { parts, reader: Box::new(reader), count, may_share: false, numbers: count, each: 0, ahead: [with.most; 2], in_order: false }
    }
}

/// Goes through parts. All threads share it.
pub trait Reader: Send + Sync {
    /// Passes on the rows of a part.
    fn run(&self, part: Part, thread: Thread, to: &mut dyn PassOn) -> Result<()>;

    /// How many threads of its own it needs, which make more parts.
    fn feeders(&self) -> usize {
        0
    }

    /// What each of these does. `pass_on` returns false if nobody needs more.
    fn feed(&self, _budget: &Arc<Budget>, _threads: usize, _pass_on: &dyn Fn(Result<Part>) -> bool) {}

    /// Called at the end, with how many parts were fetched. It can write something down for the record of the statement.
    fn finish(&self, _fetched: usize) {}
}

/// What a reader has for a part.
pub struct Thread<'a> {
    /// What the query wants of the part's file. If that has other types than the table, it's different from what the scan [wants](ReadWith::wanted).
    pub columns: &'a [WantedColumn],
    pub own: &'a mut Own,
    /// What the reader needs of it counts for as long as the thread reads the table.
    pub memory: &'a ReadMemory<'a>,
    pub helping: &'a dyn Helping,
}

/// Buffers that a thread keeps from one part to the next, and from one query to the next.
#[derive(Default)]
pub struct Own(Vec<Box<dyn Any + Send>>);

impl Own {
    /// The ones of this type.
    pub fn get<T: Default + Send + 'static>(&mut self) -> &mut T {
        let at = self.0.iter().position(|own| own.is::<T>()).unwrap_or_else(|| {
            self.0.push(Box::<T>::default());
            self.0.len() - 1
        });
        self.0[at].downcast_mut().expect("it was just looked for")
    }
}

/// For a reader that gives some of a part to threads that have nothing to do.
pub trait Helping {
    /// How many of them there are.
    fn count(&self) -> usize;

    fn give(&self, part: Part);
}

/// What a reader passes its rows on to. They come in morsels, and those in batches of up to [`BATCH`](crate::BATCH) rows.
pub trait PassOn {
    /// If the next morsels are from this one. A thread can also go on with a morsel of another file that had to wait.
    fn start_file(&mut self, file: usize);

    /// The next rows come from the morsel with this number. If the query needs the first rows, or the order of the table, it goes by these numbers.
    fn start_morsel(&mut self, number: usize);

    /// Nobody needs so many rows of the morsel, before the next batch. They have to be counted, because single rows can be [read again](Chosen) by their places.
    fn skip_rows(&mut self, rows: usize);

    fn end_morsel(&mut self);

    /// The entries of all dictionaries so far go away after this. A reader that has returned some has to call it before that, for [numbers](crate::ReadBatch::dictionary) and for
    /// [texts](crate::TextValues::Codes). Until then, a column can have several of them, one after the other.
    fn end_dictionaries(&mut self) -> Result<()>;

    /// Passes the next rows on. The first ones of a part are number 0, and `rows` says which of them these are.
    ///
    /// # Safety
    /// Everything that the reader returns has to be readable as its types say.
    unsafe fn batch(&mut self, columns: &mut dyn ReadBatch, rows: Range<usize>) -> Result<()>;

    /// Whether an error in a row only counts if the rows before it aren't enough. Then it goes to [`Self::fail`] once these were passed on.
    fn ends_at_errors(&self) -> bool;

    fn fail(&mut self, error: Error) -> Result<()>;
}
