//! How a format reads its files. It makes [parts](Part), which one task passes on together with what they need of the files, and a [`Reader`], which goes through them on all threads.
//!
//! ```text
//! parts (a stream) → fetching, as far ahead as there's room → threads: Reader::run → FromFile → the query
//! ```

use crate::{
    Error, Result,
    bound::Start,
    chosen::ChosenRows,
    from_file::FromFile,
    limit::{QueryMemory, ReadMemory},
    schedule::{Budget, BufferPool, Fetch, Fetched, Helpers, Stop},
};
use extension::Wanted;
use futures_util::stream::BoxStream;
use std::{
    any::Any,
    ops::Range,
    sync::{Arc, Mutex, atomic::{AtomicUsize, Ordering::Relaxed}},
};
use tokio::runtime::Runtime;

/// What a thread takes at once.
pub struct Part {
    pub file: usize,
    /// If single rows are [read again](ChosenRows): which [parts of the table](crate::skipping::Pieces::parts) this has.
    pub of_table: Range<usize>,
    /// Whatever the reader wants to remember.
    pub own: Box<dyn Any + Send>,
    /// What was fetched for it.
    pub data: Option<Fetched>,
}

/// What a scan needs of some files, going by everything that the engine knows about them.
pub struct NeededFiles {
    /// For each file, whether it's needed.
    pub files: Vec<bool>,
    /// If the table has [pieces](crate::skipping::Pieces): the numbers of those that are needed, in the order of the table. No others may be read, because what the engine knows about them can be a part of
    /// the result already.
    pub pieces: Vec<usize>,
    /// If only the best rows are needed.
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
    pub chosen: Option<&'s ChosenRows>,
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
    /// If this is only a part of a table: how many rows all of them had so far, and for how many the query was planned.
    pub limit: Option<(&'s AtomicUsize, usize)>,
    pub failure: &'s Failure,
    pub memory: &'s QueryMemory,
    pub pool: &'s Arc<BufferPool>,
    pub io: &'s Runtime,
    pub stop: &'s Stop,
}

/// What a format makes of a scan.
pub struct Reading<'s> {
    /// With what has to be fetched for each of them.
    pub parts: BoxStream<'static, (Part, Fetch)>,
    pub reader: Box<dyn Reader + 's>,
    /// How many parts there are in all, also those that [feeders](Reader::feeders) make.
    pub count: usize,
    /// Whether threads that have nothing to do can get some of a part.
    pub may_share: bool,
    /// How many numbers the morsels in them have.
    pub numbers: usize,
    /// About how much memory a thread takes.
    pub each: usize,
    /// How many bytes to fetch before anything is processed, and at most.
    pub ahead: [usize; 2],
    /// Whether only the first rows are needed, so that one thread should read one part after the other.
    pub in_order: bool,
}

impl Part {
    /// One of a file, with whatever the reader wants to remember.
    pub fn new(file: usize, own: impl Any + Send) -> Part {
        Part { file, of_table: 0..0, own: Box::new(own), data: None }
    }
}

impl<'s> Reading<'s> {
    /// So many parts with a morsel each, for a reader that hardly needs any memory of its own. The engine fetches them as far ahead as there's room.
    pub fn new(count: usize, parts: BoxStream<'static, (Part, Fetch)>, reader: impl Reader + 's, with: &ReadWith) -> Reading<'s> {
        Reading { parts, reader: Box::new(reader), count, may_share: false, numbers: count, each: 0, ahead: [with.most; 2], in_order: false }
    }
}

/// Goes through parts. All threads share it.
pub trait Reader: Send + Sync {
    /// Passes on the rows of a part. It can give some of it to threads that have nothing to do.
    fn run(&self, part: Part, own: &mut Own, memory: &ReadMemory, to: &mut FromFile, helping: &Helping) -> Result<()>;

    /// How many threads of its own it needs, which make more parts.
    fn feeders(&self) -> usize {
        0
    }

    /// What each of these does. `pass_on` returns false if nobody needs more.
    fn feed(&self, _budget: &Arc<Budget>, _threads: usize, _pass_on: &dyn Fn(Result<Part>) -> bool) {}

    /// Called at the end, with how many parts were fetched. It can write something down for the record of the statement.
    fn finish(&self, _fetched: usize) {}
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

/// The first line of all that can't be read, and the number of its morsel. Other threads may find another one sooner.
#[derive(Default)]
pub struct Failure(Mutex<Option<(usize, Error)>>);

impl Failure {
    /// Then nobody needs what comes later, but what's before that can still have another one.
    pub fn note(&self, morsel: usize, error: Error, stop: &Stop) {
        let mut first = self.0.lock().unwrap();
        if first.as_ref().is_none_or(|(earlier, _)| morsel < *earlier) {
            *first = Some((morsel, error));
        }
        stop.end_before(morsel);
    }

    pub fn take(&self) -> Option<Error> {
        self.0.lock().unwrap().take().map(|(_, error)| error)
    }
}

/// For a reader that gives away some of a part.
pub struct Helping<'a> {
    pub helpers: &'a Helpers<'a>,
    /// Puts it into the queue.
    pub give: &'a dyn Fn(Part),
}

/// For the record of a statement: how often a thread gave something away.
pub fn note_given(given: &AtomicUsize, stop: &Stop) {
    let given = given.load(Relaxed);
    if given > 0 {
        stop.note(|| format!("parts of row groups went to {given} other thread{}", if given == 1 { "" } else { "s" }));
    }
}

/// How many threads can read if each of them takes about this much memory. With many columns, all of them together can need more than a small limit allows. Half of it is for the rest of the query.
pub fn fitting(threads: usize, each: usize, memory: &QueryMemory, stop: &Stop) -> usize {
    let fitting = threads.min((memory.left() / 2 / each.max(1)).max(1));
    if fitting < threads {
        stop.note(|| format!("only {fitting} of {threads} threads read, because each one needs about {} MB", each.div_ceil(1 << 20)));
    }
    fitting
}
