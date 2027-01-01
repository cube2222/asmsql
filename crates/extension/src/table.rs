//! What the engine asks a table.

use crate::{BoxFuture, FirstRows, Grouping, Hints, Memory, NeededFiles, Piece, ReadWith, Reading, Result, Schema, Statistics, Storage, Type};
use std::{any::Any, collections::BTreeSet, future::ready, pin::Pin, sync::Arc};

/// How many keys of a join a table wants to know, unless it says [something else](Table::most_keys).
pub const FEW_KEYS: usize = 10_000;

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

    /// Reads what it still needs to know for a scan with these hints, such as the statistics of its pieces for columns with conditions. The engine waits for this right before each scan. By then,
    /// everything is known, also the keys from other tables of a join. The pieces themselves have to be the same before and after it.
    ///
    /// What was read should stay with the table, because the next scan asks for it again. So it has to be [counted](crate::Taken::keep) before there's memory for it, and is a part of what the table
    /// [holds](Self::held) from then on.
    fn prepare<'s>(self: Arc<Self>, _hints: &'s Hints, _memory: &'s dyn Memory) -> Preparing<'s> {
        Box::pin(ready(Ok(())))
    }

    /// How much memory it takes for as long as it's open, apart from its files. Each statement that uses it counts that when it starts.
    fn held(&self) -> usize {
        0
    }

    /// Which of these columns have another type in a file, or aren't there. The engine casts them, and the reader is asked for the type of the file.
    fn other_types(&self, _file: usize, _columns: &mut dyn Iterator<Item = usize>) -> Vec<Other> {
        vec![]
    }

    /// Whether it returns the same rows if it's read again. If not, the engine stores them once it needs them twice. Files answer that [themselves](crate::Storage::is_repeatable).
    fn is_repeatable(&self) -> bool {
        true
    }

    /// Whether it can read decimals of 38 digits as numbers of 128 bits.
    fn has_large_decimals(&self) -> bool {
        false
    }

    /// If it's joined with a table that has no more rows than this, its [hints](Hints::key_conditions) have a list of all keys there. With more, they only have the smallest and the largest one. Making
    /// a list takes about as long as sorting it, so a table should only ask for a long one if that saves it much more.
    fn most_keys(&self) -> usize {
        FEW_KEYS
    }

    /// About how many different values a column has, if anybody knows. That's an estimate, and can be wrong.
    fn different(&self, _column: usize) -> Option<f64> {
        None
    }

    /// Whether the table can check these conditions exactly as the engine would, so that it returns no other rows.
    fn is_exact(&self, _conditions: &Hints) -> bool {
        false
    }

    /// A table with groups of these rows, if it can make them where the rows are, such as on a server. It's `None` unless all of it means exactly the same there as in the engine, or if it isn't worth it, for
    /// example because there are about as many groups as rows. It never has to calculate anything, because the engine asks for groups by all columns that it needs for that. It only has
    /// to round timestamps down.
    ///
    /// The same group can come any number of times, and the engine puts them together. The columns are the keys, with the types that they have here, and then one for each partial result: counts are a
    /// [`Type::Int64`] and never null, a sum is a decimal with up to 38 digits for that type and for decimals, and a [`Type::Int64`] for smaller ones, and everything else has the type of its column.
    fn grouped(self: Arc<Self>, _wanted: &Grouping) -> Option<Arc<dyn Table>> {
        None
    }

    /// The same table with only the first rows in some order, if it can find them faster than by returning all of them, such as with an index. It can also have others, in any order, because the engine still
    /// sorts them.
    fn first_rows(self: Arc<Self>, _wanted: &FirstRows) -> Option<Arc<dyn Table>> {
        None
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

/// See [`Table::prepare`].
pub type Preparing<'s> = Pin<Box<dyn Future<Output = Result<()>> + Send + 's>>;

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
