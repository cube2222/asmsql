//! Reading the rows of a file, from several threads.
//!
//! ```text
//! Scan       one for all threads: the bytes, and each piece of a column that somebody has opened
//! Batches    one for each thread and part of the rows
//! Batch      2,048 rows, of which any column can be read
//! ```

use crate::{
    batch::{Batch, Spaces},
    conditions::Conditions,
    file::{Fetched, VortexFile},
    layout::{For, Layout, Piece, Segments, SharedEntries},
    numbers::{Column, Target},
    types::{DType, Kind, Shape, Step},
    values::{Room, Values},
};
use extension::{BATCH, ColumnType, Memory, Result, Statistics, Type, float_order, reading};
use std::{
    cell::RefCell,
    collections::HashMap,
    ops::Range,
    sync::{
        Arc, Mutex, OnceLock,
        atomic::{AtomicUsize, Ordering::Relaxed},
    },
};

/// What all threads share that read a file.
pub struct Scan<'a> {
    file: &'a VortexFile,
    pub(crate) fetched: &'a Fetched<'a>,
    pub(crate) memory: &'a dyn Memory,
    /// What was opened of each column.
    pieces: Once<Piece>,
    /// Unless others use the same ones.
    own: Dictionaries,
    shared: Option<&'a Dictionaries>,
    /// Only for leaving out rows that can't match.
    conditions: Conditions<'a>,
    /// How much memory these take.
    room: Mutex<usize>,
}

/// Dictionaries that several pieces of a column share, and maybe several scans of the same file, each with other rows. The last few of each column are kept, also if nobody uses them at the moment,
/// because whoever comes next probably needs one of these. Whoever has made this gives back [their memory](Self::held).
#[derive(Default)]
pub struct Dictionaries {
    /// The oldest ones come first.
    all: Mutex<Vec<(Place, Arc<OnceLock<Option<Kept>>>)>>,
    /// How much memory all of them take.
    held: AtomicUsize,
}

struct Kept {
    entries: SharedEntries,
    bytes: usize,
}

/// How many that nobody uses are kept for each column.
const IDLE: usize = 4;

impl Dictionaries {
    pub fn held(&self) -> usize {
        self.held.load(Relaxed)
    }

    /// The first thread that needs a dictionary makes it, and others can look for something else meanwhile. `None` if there's no fast way.
    fn get(&self, place: Place, memory: &dyn Memory, make: impl FnOnce(&Room) -> Option<SharedEntries>) -> Option<SharedEntries> {
        let once = {
            let mut all = self.all.lock().expect("nothing fails while it's locked");
            if let Some((_, once)) = all.iter().find(|(other, _)| *other == place) {
                once.clone()
            } else {
                let is_idle = |(of, once): &(Place, Arc<OnceLock<Option<Kept>>>)| of.0 == place.0 && Arc::strong_count(once) == 1 && once.get().is_some_and(|kept| kept.as_ref().is_none_or(|kept| kept.entries.is_idle()));
                let mut too_many = (all.iter().filter(|kept| is_idle(kept)).count() + 1).saturating_sub(IDLE);
                all.retain(|kept| {
                    let is_removed = too_many > 0 && is_idle(kept);
                    if is_removed {
                        too_many -= 1;
                        let bytes = kept.1.get().and_then(|kept| kept.as_ref()).map_or(0, |kept| kept.bytes);
                        self.held.fetch_sub(bytes, Relaxed);
                        memory.give_back(bytes);
                    }
                    !is_removed
                });
                all.push((place, Arc::default()));
                all[all.len() - 1].1.clone()
            }
        };
        let make = || {
            let room = Room::new(memory);
            make(&room).map(|entries| {
                let bytes = room.keep();
                self.held.fetch_add(bytes, Relaxed);
                Kept { entries, bytes }
            })
        };
        once.get_or_init(make).as_ref().map(|kept| kept.entries.clone())
    }
}

/// Something that only the first thread makes that needs it. If that fails, the next one tries it again. It's `None` if there's no fast way.
struct Once<T>(Mutex<HashMap<Place, Arc<OnceLock<Option<Arc<T>>>>>>);

/// The number of a column, and the address of a layout in the file, because it's the only one there.
type Place = (usize, usize);

/// How many rows a thread should take at once. Pieces of columns are of any size, but most have a multiple of 8,192 rows.
pub const PART: usize = 65_536;

impl<'a> Scan<'a> {
    pub(crate) fn new(file: &'a VortexFile, fetched: &'a Fetched<'a>, memory: &'a dyn Memory) -> Self {
        Scan { file, fetched, memory, pieces: Once::default(), own: Dictionaries::default(), shared: None, conditions: Conditions::default(), room: Mutex::default() }
    }

    /// Uses dictionaries together with other scans of the same file, which have the same [conditions](Self::only).
    pub fn sharing(mut self, dictionaries: &'a Dictionaries) -> Self {
        self.shared = Some(dictionaries);
        self
    }

    /// Leaves out batches where no row can match, because all values of a piece are known without unpacking them. All others come, whether their rows match or not.
    pub fn only(mut self, conditions: Conditions<'a>) -> Self {
        self.conditions = conditions;
        self
    }

    /// Goes through some rows of these columns. Each one comes with its type from the schema. Only a decimal that [can be large](Type::can_be_large) can have a [`Type::LargeDecimal`] instead.
    /// Otherwise, it's an error if one of its values needs more than 64 bits.
    pub fn batches<'s>(&'s self, columns: &[(usize, Type)], rows: Range<usize>) -> Batches<'s> {
        self.batches_in(columns, vec![rows])
    }

    /// The same for several ranges of rows, one after the other.
    pub fn batches_in<'s>(&'s self, columns: &[(usize, Type)], rows: Vec<Range<usize>>) -> Batches<'s> {
        let columns = columns.iter().map(|(number, ty)| Wanted { number: *number, ty: *ty, segments: Segments::new(self.fetched, self.file.encodings(), self.memory), has_condition: self.conditions.columns().contains(number), piece: RefCell::default() }).collect();
        Batches { scan: self, columns, left: 0..0, later: rows.into_iter(), spaces: Spaces::default(), room: Room::new(self.memory) }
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
    pub(crate) fn entries(&self, column: usize, layout: &Layout, open: impl FnOnce(&Room) -> Option<SharedEntries>) -> Option<SharedEntries> {
        self.shared.unwrap_or(&self.own).get((column, layout as *const Layout as usize), self.memory, open)
    }

    /// Whether any number of a piece can match.
    pub(crate) fn can_match_number(&self, number: usize, column: &Column) -> bool {
        let ty = self.file.type_of(number);
        let between = |least: i64, most: i64| self.conditions.can_match(number, 1, &Statistics { min: Some(least), max: Some(most), nulls: Some(0), ..Statistics::default() });
        if !ty.is_float() {
            return column.can_match(&between, &|values| self.conditions.any_matches(number, values.iter().copied()));
        }
        // These are compared by their order.
        let order = |value: i64| float_order(value, ty.stored());
        column.can_match(&|least, most| between(order(least), order(most)), &|values| self.conditions.any_matches(number, values.iter().map(|value| order(*value))))
    }

    pub(crate) fn can_match_text(&self, number: usize, text: &[u8]) -> bool {
        self.conditions.can_match(number, 1, &Statistics { texts: [Some(text); 2], nulls: Some(0), ..Statistics::default() })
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
        self.memory.give_back(self.own.held() + *self.room.get_mut().expect("nothing fails while it's locked"));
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
    later: std::vec::IntoIter<Range<usize>>,
    /// Room for the next batches.
    pub(crate) spaces: Spaces<'s>,
    /// How much memory these take.
    pub(crate) room: Room<'s>,
}

/// A column that somebody reads.
struct Wanted<'s> {
    number: usize,
    ty: Type,
    has_condition: bool,
    /// For what has no fast way.
    segments: Segments<'s>,
    /// The last piece of it, and the row that it starts with. Usually, the next batch belongs to it as well.
    piece: RefCell<Option<(usize, Arc<Piece>)>>,
}

impl<'s> Batches<'s> {
    /// The next rows, of which the last ones can be fewer. Some rows before them can be missing, because they can't match the conditions of the query.
    pub fn next(&mut self) -> Option<Batch<'_, 's>> {
        let rows = loop {
            if self.left.is_empty() {
                let Some(next) = self.later.next() else { break 0..0 };
                self.left = next.start..next.end.min(self.scan.file.rows());
                continue;
            }
            let rows = self.left.start..self.left.end.min(self.left.start + BATCH);
            // If something is broken there, that's an error once somebody reads the column.
            let without_match = self.columns.iter().filter(|column| column.has_condition).find_map(|column| self.without_match(column, rows.clone()).ok().flatten());
            let Some(end) = without_match else { break rows };
            // Blocks start at whole batches.
            self.left.start = if end >= self.left.end { self.left.end } else { (end / BATCH * BATCH).max(rows.end) };
        };
        self.left.start = self.left.start.max(rows.end);
        self.columns.iter().for_each(|column| column.segments.next_batch());
        (!rows.is_empty()).then(|| Batch::new(self, rows))
    }

    /// Where the next rows are that can match, if none of these do.
    fn without_match(&self, column: &Wanted<'s>, rows: Range<usize>) -> Result<Option<usize>> {
        let file = self.scan.file;
        reading(|| file.place(column.number), || {
            let Some((start, piece)) = self.piece_at(column, rows.start) else { return Ok(None) };
            let end = start + piece.len();
            Ok((!piece.can_match && rows.end <= end).then_some(end))
        })
    }

    /// The piece of a column with a certain row, and the first row of that. `None` if there's no fast way.
    fn piece_at(&self, column: &Wanted<'s>, row: usize) -> Option<(usize, Arc<Piece>)> {
        let mut last = column.piece.borrow_mut();
        if !last.as_ref().is_some_and(|(start, piece)| (*start..start + piece.len()).contains(&row)) {
            let (ty, path) = self.scan.file.ty_of(column.number);
            let Shape::Single(of) = ty.shape(path) else { return None };
            let target = match column.ty.stored() {
                ColumnType::Text if !matches!(of.kind, Kind::Text | Kind::Binary) => return None,
                ColumnType::Text => For::Texts,
                _ => For::Numbers(Target::Batch(of, column.ty)),
            };
            *last = Some(self.scan.file.layout().piece(row, ty, path, target, column.number, self.scan)?);
        }
        last.clone()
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

    /// Goes through all pieces of a column that have some of the rows. Each one comes with its rows, counted from its first one, and how many rows there were before. Returns whether all
    /// of them have a fast way.
    pub(crate) fn pieces(&self, column: usize, rows: Range<usize>, mut then: impl FnMut(&Piece, Range<usize>, usize)) -> Result<bool> {
        let column = &self.columns[column];
        reading(|| self.scan.file.place(column.number), || {
            let mut row = rows.start;
            while row < rows.end {
                let Some((start, piece)) = self.piece_at(column, row) else { return Ok(false) };
                let end = (start + piece.len()).min(rows.end);
                then(&piece, row - start..end - start, row - rows.start);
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
