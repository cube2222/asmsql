//! What the engine asks a table.

use crate::{BoxFuture, NeededFiles, Piece, ReadWith, Reading, Result, Schema, Statistics, Storage, Type};
use std::{any::Any, collections::BTreeSet, future::ready, sync::Arc};

/// How many [places](crate::ReadBatch::places) for rows a file can have.
pub const MOST_PLACES: usize = 1 << 40;

/// A table, such as what a format has made of one or more files. Columns that come from the names of files aren't a part of it.
///
/// Only the first two functions are needed. The others save work, or allow more.
pub trait Table: Any + Send + Sync {
    /// The names and types of its columns, and what's known about them.
    fn schema(&self) -> Schema;

    /// Starts to read what's needed of the files.
    fn read<'s>(self: Arc<Self>, needed: NeededFiles, with: ReadWith<'s>) -> Reading<'s>;

    /// Its pieces, such as row groups. Then the engine finds out which ones a scan needs, answers questions without reading anything, and can read single rows again.
    fn pieces(&self) -> Option<&dyn Pieces> {
        None
    }

    /// Which of these columns have another type in a file, or aren't there. The engine casts them, and the reader is asked for the type of the file.
    fn other_types(&self, _file: usize, _columns: &mut dyn Iterator<Item = usize>) -> Vec<Other> {
        vec![]
    }

    /// Whether it can read decimals of 38 digits as numbers of 128 bits.
    fn has_large_decimals(&self) -> bool {
        false
    }

    /// How many [places](crate::ReadBatch::places) for rows the last file has at most.
    fn places_in_last(&self) -> usize {
        MOST_PLACES
    }

    /// Without pieces: whether these files are so small that several threads couldn't share the work.
    fn is_for_one_thread(&self, _needed: &[bool]) -> bool {
        false
    }

    /// Without pieces: a small table with some of the rows, from many places, and its files.
    fn sample(self: Arc<Self>) -> BoxFuture<Result<Option<Sample>>> {
        Box::pin(ready(Ok(None)))
    }

    /// The names of columns where only other files can say what they are.
    fn uncertain(&self) -> &[String] {
        &[]
    }
}

pub type Sample = (Arc<dyn Table>, Arc<[Arc<dyn Storage>]>);

/// A column that a file has in another way: its number, with its types in the file, if it's there, and in the table.
pub type Other = (usize, Option<Type>, Type);

/// A table that knows something about its pieces.
pub trait Pieces {
    fn pieces(&self) -> &[Piece];

    /// Of one of its own columns, and not of those that come from the names of files. The same goes for its type.
    fn statistics(&self, piece: usize, column: usize) -> Statistics<'_>;

    fn type_of(&self, column: usize) -> Type;

    /// How many bytes some of its columns have in a piece, or 0 if nobody knows.
    fn bytes(&self, _piece: usize, _columns: &BTreeSet<usize>) -> u64 {
        0
    }

    /// How many rows each part of the table has, in order. If single rows are read again, a reader leaves out the parts without any of them. A piece can have several.
    fn parts(&self) -> Box<dyn Iterator<Item = usize> + '_> {
        Box::new(self.pieces().iter().map(|piece| piece.rows))
    }
}
