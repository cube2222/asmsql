//! What's known about parts of a table without reading them.

use crate::{Bounds, Column, Condition, Facts, KeyCondition, TextCondition, TextKeyCondition, Type};

/// A part of a table that can be read on its own, such as a row group of a file. They are in the order of the table.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct Piece {
    pub rows: usize,
    /// The number of its file.
    pub file: usize,
}

/// What's known about the values of a column in a piece. Everything can be unknown, but nothing may be wrong: the engine leaves out pieces because of that, and also answers queries with it.
#[derive(Clone, Copy, Debug, Default, PartialEq)]
pub struct Statistics<'a> {
    /// No value is smaller or larger than these, apart from a NaN. Floats have the numbers of their [order](crate::float_order). Only for columns that are stored as numbers.
    pub min: Option<i64>,
    pub max: Option<i64>,
    /// The same for a column that's stored as texts. Decimals with more than 18 digits have both, because a query can also store them like that, see [`Type::LargeDecimal`].
    pub texts: [Option<&'a [u8]>; 2],
    /// At most as many as the piece has rows.
    pub nulls: Option<usize>,
    /// Whether the column really has the smallest and the largest value. If not, they are only limits, for example because a text was cut off.
    pub are_exact: bool,
    /// Whether there can be a NaN although nothing here says so. It's larger than everything else.
    pub can_have_nan: bool,
}

impl Statistics<'_> {
    /// Of a column that has no value in so many rows.
    pub fn only_nulls(rows: usize) -> Self {
        Statistics { nulls: Some(rows), ..Statistics::default() }
    }

    /// The same if all values have become those of another type, such as in [some files](crate::InFile::Converted) of a table.
    pub fn converted(self, from: Type, to: Type) -> Self {
        // Then it only changes how large they can be.
        let is_whole = |ty: Type| matches!(ty, Type::Int32 | Type::Int64 | Type::Small(_));
        let ends = self.min.zip(self.max).filter(|_| is_whole(from) && is_whole(to));
        let Bounds { min: least, max: most, .. } = to.limits();
        Statistics {
            min: ends.map(|(min, _)| min.clamp(least, most)),
            max: ends.map(|(_, max)| max.clamp(least, most)),
            texts: [None; 2],
            // If one of them doesn't fit, that has to be an error.
            are_exact: self.are_exact && ends.is_some_and(|(min, max)| min >= least && max <= most),
            can_have_nan: to.is_float(),
            nulls: self.nulls,
        }
    }

    #[inline]
    pub fn can_have_nulls(&self) -> bool {
        self.nulls != Some(0)
    }

    /// Whether a condition can be true for any of so many rows. It never is for nulls.
    ///
    /// It doesn't look for NaN, as in DuckDB and DataFusion.
    #[inline]
    pub fn can_hold(&self, rows: usize, condition: &Condition) -> bool {
        self.nulls != Some(rows) && condition.can_hold(self.min.unwrap_or(i64::MIN), self.max.unwrap_or(i64::MAX))
    }

    /// The same for the keys of another table.
    #[inline]
    pub fn can_hold_key(&self, rows: usize, condition: &KeyCondition) -> bool {
        self.nulls != Some(rows) && condition.can_hold(self.min.unwrap_or(i64::MIN), self.max.unwrap_or(i64::MAX))
    }

    #[inline]
    pub fn can_hold_text(&self, rows: usize, condition: &TextCondition) -> bool {
        self.nulls != Some(rows) && condition.can_hold(self.texts[0], self.texts[1])
    }

    #[inline]
    pub fn can_hold_text_key(&self, rows: usize, condition: &TextKeyCondition) -> bool {
        self.nulls != Some(rows) && condition.can_hold(self.texts[0], self.texts[1])
    }

    /// Whether a condition is certainly true for all rows. A NaN is on the other side of most conditions than the values that are known.
    #[inline]
    pub fn always_holds(&self, condition: &Condition) -> bool {
        self.nulls == Some(0) && !self.can_have_nan && self.min.zip(self.max).is_some_and(|(min, max)| condition.always_holds(min, max))
    }

    /// Bounds for all numbers that the column has in so many rows, also if it's NaN. `None` if there are only nulls.
    #[inline(always)]
    pub fn bounds(&self, rows: usize, ty: Type) -> Option<(i64, i64)> {
        match (self.min, self.max) {
            _ if self.nulls == Some(rows) => None,
            // That's nearly always the case, and then the type doesn't matter.
            (Some(min), Some(max)) if !self.can_have_nan => Some((min, max)),
            (min, max) => {
                let widest = Column::widest(ty);
                Some((min.unwrap_or(widest.0), max.filter(|_| !self.can_have_nan).unwrap_or(widest.1)))
            }
        }
    }
}

/// Puts together what's known about a column in several pieces.
#[derive(Clone, Copy, Debug, Default)]
pub struct InPieces {
    ends: Option<(i64, i64)>,
    nullable: bool,
}

impl InPieces {
    /// Another piece with so many rows.
    #[inline(always)]
    pub fn add(&mut self, rows: usize, ty: Type, known: &Statistics) {
        if let Some((min, max)) = known.bounds(rows, ty) {
            let (least, most) = self.ends.unwrap_or((min, max));
            self.ends = Some((min.min(least), max.max(most)));
        }
        self.nullable |= known.can_have_nulls();
    }

    pub fn column(self, ty: Type) -> Column {
        // Without any values, all bounds are right.
        let (min, max) = self.ends.unwrap_or((0, 0));
        Column::new(ty, Bounds { min, max, nullable: self.nullable })
    }
}

impl Facts {
    /// What's known about a table, given its pieces, the types of its columns, and what's known about each column in each piece: `statistics(piece, column)`.
    pub fn of_pieces<'s>(pieces: &[Piece], types: &[Type], statistics: impl Fn(usize, usize) -> Statistics<'s>) -> Facts {
        let mut all = vec![InPieces::default(); types.len()];
        for (number, piece) in pieces.iter().enumerate() {
            for (column, (known, ty)) in all.iter_mut().zip(types).enumerate() {
                known.add(piece.rows, *ty, &statistics(number, column));
            }
        }
        Facts::exact(pieces.iter().map(|piece| piece.rows).sum(), all.into_iter().zip(types).map(|(known, ty)| known.column(*ty)).collect())
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::{Comparison, TextEnd, TextRange};

    const LONG: Statistics = Statistics { min: Some(5), max: Some(9), texts: [None; 2], nulls: Some(1), are_exact: true, can_have_nan: false };

    #[test]
    fn everything_can_be_unknown() {
        let unknown = Statistics::default();
        for op in [Comparison::Eq, Comparison::Ne, Comparison::Lt, Comparison::Le, Comparison::Gt, Comparison::Ge] {
            let condition = Condition { column: 0, op, constant: 7 };
            assert!(unknown.can_hold(3, &condition) && !unknown.always_holds(&condition), "{op:?}");
            assert!(!Statistics::only_nulls(3).can_hold(3, &condition), "{op:?}");
        }
        assert!(unknown.can_hold_key(3, &KeyCondition { column: 0, numbers: [7].into() }));
        assert!(!unknown.can_hold_key(3, &KeyCondition { column: 0, numbers: [].into() }));
        let is_text = |negated| TextCondition { column: 0, range: TextRange { from: Some(TextEnd::new(b"a", true)), to: None }, negated };
        assert!([false, true].iter().all(|negated| unknown.can_hold_text(3, &is_text(*negated)) && !Statistics::only_nulls(3).can_hold_text(3, &is_text(*negated))));
        assert_eq!((unknown.bounds(3, Type::Int32), unknown.can_have_nulls()), (Some((i32::MIN as i64, i32::MAX as i64)), true));
    }

    #[test]
    fn true_for_all_rows() {
        let below_ten = Condition { column: 0, op: Comparison::Lt, constant: 10 };
        let known = Statistics { nulls: Some(0), ..LONG };
        assert!(known.always_holds(&below_ten));
        for other in [LONG, Statistics { nulls: None, ..known }, Statistics { max: None, ..known }, Statistics { can_have_nan: true, ..known }] {
            assert!(!other.always_holds(&below_ten), "{other:?}");
        }
    }

    #[test]
    fn whole_columns() {
        let pieces = [Piece { rows: 3, file: 0 }, Piece { rows: 2, file: 1 }, Piece { rows: 0, file: 1 }];
        let of = |second: Statistics<'static>| {
            let facts = Facts::of_pieces(&pieces, &[Type::Int64, Type::Float64], |piece, _| [LONG, second, Statistics::only_nulls(0)][piece]);
            assert_eq!((facts.most_rows, facts.estimated_rows.0), (5, 5));
            facts.columns.iter().map(|column| (column.bounds.min, column.bounds.max, column.bounds.nullable)).collect::<Vec<_>>()
        };
        assert_eq!(of(Statistics { min: Some(-1), max: Some(6), nulls: Some(0), ..LONG }), [(-1, 9, true); 2]);
        assert_eq!(of(Statistics::only_nulls(2)), [(5, 9, true); 2]);
        // One end isn't known, or there can be a NaN.
        assert_eq!(of(Statistics { max: None, ..LONG })[0], (5, i64::MAX, true));
        assert_eq!(of(Statistics { can_have_nan: true, ..LONG })[1], (5, Column::widest(Type::Float64).1, true));
        // Nobody has counted the nulls.
        let without_nulls = Statistics { nulls: Some(0), ..LONG };
        let nullable = |known: [Statistics<'static>; 2]| Facts::of_pieces(&pieces[..2], &[Type::Int64], |piece, _| known[piece]).columns[0].bounds.nullable;
        assert_eq!([nullable([without_nulls; 2]), nullable([without_nulls, Statistics { nulls: None, ..LONG }])], [false, true]);
    }
}
