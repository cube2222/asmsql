//! Which pieces of a table a scan needs, such as the row groups of Parquet files. That goes by what's [known](Statistics) about them, and by the names of their files.

use crate::{
    bound::{Bound, Start},
    extremes::Extremes,
    file_columns::FileColumns,
    reader::BestPieces,
};
use compiler::{BestFirst, Condition, ExtremeColumn, FirstKey, Scan, Type};
use extension::{BestKey, BestRows, KeyOrder, Piece, Statistics};
use std::{
    collections::{BTreeSet, HashSet},
    sync::Arc,
};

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

/// Everything that's known about the pieces of a table.
#[derive(Clone, Copy)]
pub struct Known<'t> {
    pub table: &'t dyn Pieces,
    pub of_files: &'t FileColumns,
    /// Pieces that no scan reads, because everything about them is known.
    pub left_out: &'t HashSet<usize>,
}

impl<'t> Known<'t> {
    fn statistics(&self, piece: usize, column: usize) -> Statistics<'t> {
        self.table.statistics(piece, column)
    }

    /// The numbers of the pieces where rows can pass the filter, in the order of the table. If so many rows are enough, it's only the first ones, whether their rows pass or not.
    pub fn needed(self, scan: &Scan, enough: Option<usize>) -> impl Iterator<Item = usize> + use<'t, '_> {
        let pieces = self.table.pieces();
        let needed_files = self.of_files.needed_files(scan);
        let mut rows = 0;
        let has_enough = move |piece: &Piece| {
            let has_enough = enough.is_some_and(|enough| rows >= enough);
            rows += piece.rows;
            has_enough
        };
        let Scan { conditions, text_conditions, key_conditions, text_key_conditions, .. } = scan;
        let can_pass = move |number: usize, rows: usize| {
            // The others are about whole files.
            let in_pieces = |column: usize| !self.of_files.has(column);
            conditions.iter().filter(|c| in_pieces(c.column)).all(|c| self.statistics(number, c.column).can_hold(rows, c))
                && key_conditions.iter().filter(|c| in_pieces(c.column)).all(|c| self.statistics(number, c.column).can_hold_key(rows, c))
                && text_conditions.iter().filter(|c| in_pieces(c.column)).all(|c| self.statistics(number, c.column).can_hold_text(rows, c))
                && text_key_conditions.iter().filter(|c| in_pieces(c.column)).all(|c| self.statistics(number, c.column).can_hold_text_key(rows, c))
        };
        let mut has_enough = has_enough;
        let first = pieces.iter().enumerate().take_while(move |(_, piece)| !has_enough(piece));
        first.filter(move |(number, piece)| needed_files[piece.file] && can_pass(*number, piece.rows) && !self.left_out.contains(number)).map(|(number, _)| number)
    }

    /// Whether the smallest and largest value of a column are known, at least for some pieces.
    pub fn has_extremes(&self, column: usize) -> bool {
        if self.of_files.has(column) {
            return !self.of_files.type_of(column).is_text();
        }
        (0..self.table.pieces().len()).any(|piece| extremes_of(&self.statistics(piece, column)).is_some())
    }

    /// What's known about some columns, for each piece where these conditions are true for all rows. Then how many rows that are, and how many have to be read for the others, and the numbers of
    /// the first ones.
    pub fn extremes(&self, columns: &[ExtremeColumn], conditions: &[Condition]) -> (Vec<Extremes>, [usize; 2], HashSet<usize>) {
        let (mut all, mut rows, mut left, mut known) = (vec![], 0, 0, HashSet::new());
        for (number, piece) in self.table.pieces().iter().enumerate() {
            let of_file = |column: usize| self.of_files.has(column);
            let always_holds = |condition: &Condition| match of_file(condition.column) {
                true => !self.of_files.numbers_rows(condition.column) && self.of_files.can_match(piece.file, condition),
                false => self.statistics(number, condition.column).always_holds(condition),
            };
            let can_hold = |condition: &Condition| match of_file(condition.column) {
                true => self.of_files.can_match(piece.file, condition),
                false => self.statistics(number, condition.column).can_hold(piece.rows, condition),
            };
            let extremes = |column: &ExtremeColumn| {
                let count = |rows: usize| [Some(rows as i64), Some(0)];
                match *column {
                    ExtremeColumn::Rows => Some(count(piece.rows)),
                    ExtremeColumn::Present(of) | ExtremeColumn::Values(of) if of_file(of) => self.of_files.extremes(piece.file, column, piece.rows),
                    // If a format says that there are more nulls than rows, it knows nothing.
                    ExtremeColumn::Present(of) => self.statistics(number, of).nulls.and_then(|nulls| piece.rows.checked_sub(nulls)).map(count),
                    ExtremeColumn::Values(of) => {
                        let known = self.statistics(number, of);
                        if known.nulls == Some(piece.rows) { Some([None; 2]) } else { extremes_of(&known) }
                    }
                }
            };
            if conditions.iter().all(always_holds)
                && let Some(extremes) = columns.iter().map(extremes).collect()
            {
                all.push(extremes);
                rows += piece.rows;
                known.insert(number);
            } else if conditions.iter().all(can_hold) {
                left += piece.rows;
            }
        }
        (all, [rows, left], known)
    }

    /// Puts the pieces first that can have the best rows by any of the keys. For groups, the bounds are only a guess, as if the first piece had enough of them.
    /// Also returns for each key a bound for the best rows, if there are as many as needed and all of them pass the filter.
    pub fn best_first(&self, pieces: &[usize], BestFirst { keys, needed, are_groups }: &BestFirst) -> (BestPieces, Vec<Bound>) {
        let mut least: Vec<Vec<Start>> = pieces.iter().map(|_| vec![]).collect();
        // Where each piece comes by any of the keys.
        let mut places = vec![usize::MAX; pieces.len()];
        let mut order: Vec<usize> = (0..pieces.len()).collect();
        let bounds = keys.iter().map(|key| {
            let descending = is_descending(key);
            let mut most = vec![];
            for (number, least) in pieces.iter().zip(&mut least) {
                let [first, last] = self.ends_by(*number, key);
                least.push(first);
                most.push((last, self.table.pieces()[*number].rows));
            }
            order.sort_by_cached_key(|place| least[*place].last().map(|least| (least.word, least.text_in_order(descending))));
            order.iter().enumerate().for_each(|(at, place)| places[*place] = places[*place].min(at));
            Bound::of_enough(most, if *are_groups { 1 } else { *needed }, descending)
        });
        let bounds: Vec<Bound> = bounds.collect();
        order.sort_by_key(|place| places[*place]);
        let can_be_good = |least: &&Vec<Start>| least.iter().zip(&bounds).any(|(least, bound)| bound.admits(least));
        let probably = least.iter().filter(can_be_good).count();
        (BestPieces { order, least, probably }, bounds)
    }

    fn ends_by(&self, number: usize, key: &FirstKey) -> [Start; 2] {
        let piece = &self.table.pieces()[number];
        if self.of_files.has(key.column) {
            return self.of_files.first_by(piece.file, key).map(Start::from);
        }
        ends_by(key, &self.statistics(number, key.column), piece.rows, self.table.type_of(key.column))
    }
}

/// If they are certain. A NaN could be the largest one.
fn extremes_of(known: &Statistics) -> Option<[Option<i64>; 2]> {
    let ends = known.min.zip(known.max).filter(|_| known.are_exact && !known.can_have_nan);
    ends.map(|(min, max)| [Some(min), Some(max)])
}

/// The same for formats, which look at smaller pieces such as pages.
pub fn best_rows(BestFirst { keys, needed, are_groups }: &BestFirst, is_filtered: bool) -> BestRows {
    let key = |key: &FirstKey| BestKey { column: key.column, descending: is_descending(key), order: Arc::new(ByKey(key.clone())) };
    BestRows { keys: keys.iter().map(key).collect(), needed: *needed, is_certain: !is_filtered && !are_groups }
}

fn is_descending(key: &FirstKey) -> bool {
    key.text.is_some_and(|text| text.descending)
}

#[derive(Debug)]
struct ByKey(FirstKey);

impl KeyOrder for ByKey {
    fn ends(&self, known: &Statistics, rows: usize, ty: Type) -> [Start; 2] {
        ends_by(&self.0, known, rows, ty)
    }
}

/// The first and the last start that rows can have by a key, given what's known about its column.
fn ends_by(key: &FirstKey, known: &Statistics, rows: usize, ty: Type) -> [Start; 2] {
    if key.text.is_some() {
        let texts = (known.nulls != Some(rows)).then_some(known.texts);
        return key.first_texts(texts, known.can_have_nulls()).map(Start::from);
    }
    let (least, most) = key.first_words(known.bounds(rows, ty), known.can_have_nulls()).unwrap_or((u64::MAX, u64::MAX));
    [least, most].map(|word| Start { word, text: None })
}

#[cfg(test)]
mod tests {
    use super::*;

    /// A table with a single column of whole numbers, in one piece.
    struct OnePiece(Piece, Statistics<'static>);

    impl Pieces for OnePiece {
        fn pieces(&self) -> &[Piece] {
            std::slice::from_ref(&self.0)
        }

        fn statistics(&self, _: usize, _: usize) -> Statistics<'_> {
            self.1
        }

        fn type_of(&self, _: usize) -> Type {
            Type::Int64
        }
    }

    /// Files can come from anybody.
    #[test]
    fn more_nulls_than_rows() {
        let of_files = FileColumns::new(1, ["x"].into_iter(), &[], None, &["t".into()]);
        for (nulls, present) in [(Some(1), Some(2)), (Some(3), Some(0)), (Some(4), None), (None, None)] {
            let table = OnePiece(Piece { rows: 3, file: 0 }, Statistics { nulls, ..Default::default() });
            let known = Known { table: &table, of_files: &of_files, left_out: &HashSet::new() };
            let expected: Vec<Extremes> = present.map(|present| vec![[Some(present), Some(0)]]).into_iter().collect();
            let left = if present.is_some() { [3, 0] } else { [0, 3] };
            let (found, rows, _) = known.extremes(&[ExtremeColumn::Present(0)], &[]);
            assert_eq!((found, rows), (expected, left), "{nulls:?}");
        }
    }
}
