//! Reading the rows of a file, from several threads.
//!
//! ```text
//! Scan       one for all threads: the bytes, and each piece of a column that somebody has opened
//! Batches    one for each thread and part of the rows
//! Batch      2,048 rows, of which any column can be read
//! ```

use crate::{
    batch::{Batch, Spaces},
    file::{Fetched, VortexFile},
    layout::{Layout, Piece, Segments},
    numbers::{Entries, Target},
    types::{DType, Shape, Step},
    values::{Room, Values},
};
use extension::{BATCH, ColumnType, Memory, Result, Type, reading};
use std::{
    cell::RefCell,
    collections::HashMap,
    ops::Range,
    sync::{Arc, Mutex, OnceLock},
};

/// What all threads share that read a file.
pub struct Scan<'a> {
    file: &'a VortexFile,
    pub(crate) fetched: &'a Fetched,
    pub(crate) memory: &'a dyn Memory,
    /// What was opened of each column.
    pieces: Once<Piece>,
    entries: Once<Entries>,
    /// How much memory these take.
    room: Mutex<usize>,
}

/// Something that only the first thread makes that needs it. If that fails, the next one tries it again. It's `None` if there's no fast way.
struct Once<T>(Mutex<HashMap<Place, Arc<OnceLock<Option<Arc<T>>>>>>);

/// The number of a column, and the address of a layout in the file, because it's the only one there.
type Place = (usize, usize);

/// How many rows a thread should take at once. Pieces of columns are of any size, but most have a multiple of 8,192 rows.
pub const PART: usize = 65_536;

impl<'a> Scan<'a> {
    pub(crate) fn new(file: &'a VortexFile, fetched: &'a Fetched, memory: &'a dyn Memory) -> Self {
        Scan { file, fetched, memory, pieces: Once::default(), entries: Once::default(), room: Mutex::default() }
    }

    /// Goes through some rows of these columns. Each one comes with its type from the schema. Only a decimal that [can be large](Type::can_be_large) can have a [`Type::LargeDecimal`] instead.
    /// Otherwise, it's an error if one of its values needs more than 64 bits.
    pub fn batches<'s>(&'s self, columns: &[(usize, Type)], rows: Range<usize>) -> Batches<'s> {
        let columns = columns.iter().map(|(number, ty)| Wanted { number: *number, ty: *ty, segments: Segments::new(self.fetched, self.file.encodings(), self.memory), piece: RefCell::default() }).collect();
        Batches { scan: self, columns, left: rows.start..rows.end.min(self.file.rows()), spaces: Spaces::default() }
    }

    /// The names of all encodings.
    pub(crate) fn encodings(&self) -> &[String] {
        self.file.encodings()
    }

    /// Opens a piece of a column, if nobody has done that yet.
    pub(crate) fn piece(&self, column: usize, layout: &Layout, open: impl FnOnce(&Room) -> Option<Piece>) -> Option<Arc<Piece>> {
        self.pieces.get((column, layout as *const Layout as usize), || self.keep(open))
    }

    /// The same for a dictionary that several pieces share.
    pub(crate) fn entries(&self, column: usize, layout: &Layout, open: impl FnOnce(&Room) -> Option<Entries>) -> Option<Arc<Entries>> {
        self.entries.get((column, layout as *const Layout as usize), || self.keep(open))
    }

    fn keep<T>(&self, open: impl FnOnce(&Room) -> Option<T>) -> Option<T> {
        let room = Room::new(self.memory);
        let opened = open(&room);
        if opened.is_some() {
            *self.room.lock().expect("nothing fails while it's locked") += room.keep();
        }
        opened
    }
}

impl Drop for Scan<'_> {
    fn drop(&mut self) {
        self.memory.give_back(*self.room.get_mut().expect("nothing fails while it's locked"));
    }
}

impl<T> Default for Once<T> {
    fn default() -> Self {
        Once(Mutex::default())
    }
}

impl<T> Once<T> {
    fn get(&self, place: Place, make: impl FnOnce() -> Option<T>) -> Option<Arc<T>> {
        // Others can look for something else while it's made.
        let once = self.0.lock().expect("nothing fails while it's locked").entry(place).or_default().clone();
        once.get_or_init(|| make().map(Arc::new)).clone()
    }
}

/// See [`Scan::batches`].
pub struct Batches<'s> {
    scan: &'s Scan<'s>,
    columns: Vec<Wanted<'s>>,
    left: Range<usize>,
    /// Room for the next batches.
    pub(crate) spaces: Spaces<'s>,
}

/// A column that somebody reads.
struct Wanted<'s> {
    number: usize,
    ty: Type,
    /// For what has no fast way.
    segments: Segments<'s>,
    /// The last piece of it, and the row that it starts with. Usually, the next batch belongs to it as well.
    piece: RefCell<Option<(usize, Arc<Piece>)>>,
}

impl<'s> Batches<'s> {
    /// The next rows, of which the last ones can be fewer.
    pub fn next(&mut self) -> Option<Batch<'_, 's>> {
        let rows = self.left.start..self.left.end.min(self.left.start + BATCH);
        self.left.start = rows.end;
        self.columns.iter().for_each(|column| column.segments.next_batch());
        (!rows.is_empty()).then(|| Batch::new(self, rows))
    }

    pub(crate) fn stored(&self, column: usize) -> ColumnType {
        self.columns[column].ty.stored()
    }

    pub(crate) fn memory(&self) -> &'s dyn Memory {
        self.scan.memory
    }

    pub(crate) fn segment(&self, segment: u32) -> &'s [u8] {
        self.scan.fetched.get(segment)
    }

    /// Goes through all pieces of a column with numbers that have some of the rows. Each one comes with its rows, counted from its first one, and how many rows there were before. Returns whether all
    /// of them have a fast way.
    pub(crate) fn pieces(&self, column: usize, rows: Range<usize>, mut then: impl FnMut(&Piece, Range<usize>, usize)) -> Result<bool> {
        let (Wanted { number, ty, piece: last, .. }, scan) = (&self.columns[column], self.scan);
        reading(|| scan.file.place(*number), || {
            let (mut row, mut last) = (rows.start, last.borrow_mut());
            while row < rows.end {
                let (start, piece) = match last.take() {
                    Some((start, piece)) if (start..start + piece.column.len).contains(&row) => (start, piece),
                    _ => {
                        let (of_file, path) = scan.file.ty_of(*number);
                        let Shape::Single(of) = of_file.shape(path) else { return Ok(false) };
                        let Some(found) = scan.file.layout().piece(row, of_file, path, Target::Batch(of, *ty), *number, scan) else { return Ok(false) };
                        found
                    }
                };
                let end = (start + piece.column.len).min(rows.end);
                then(&piece, row - start..end - start, row - rows.start);
                *last = Some((start, piece));
                row = end;
            }
            Ok(true)
        })
    }

    /// The values of a column in these rows, as somebody turns them into a batch.
    pub(crate) fn decode<T>(&self, column: usize, rows: &[usize], then: impl FnOnce(Values<'s>, &DType, &[Step], Type) -> T) -> Result<T> {
        let (Wanted { number, ty, segments, .. }, file) = (&self.columns[column], self.scan.file);
        let (of_file, path) = file.ty_of(*number);
        reading(|| file.place(*number), || Ok(then(file.layout().decode(rows, of_file, path, segments), of_file, path, *ty)))
    }
}
