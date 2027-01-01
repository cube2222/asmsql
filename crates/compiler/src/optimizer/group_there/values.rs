//! What a query needs of the groups of a table, and how it calculates everything else from that.

use super::{MakesGroups, average};
use crate::{Aggregate, Arithmetic, Bounds, Column, Comparison, Expr, ExprKind, Type, front_end::types};
use extension::{Key, Partial};
use std::ops::Range;

/// Columns of a join that come after those of the table have this much added to their number. How many columns its groups have is only known at the end.
const LATER: usize = 1 << 32;

/// The groups of a table while it's decided what they need.
pub struct Groups<'a> {
    table: &'a dyn MakesGroups,
    /// The columns of all tables of the query, and which ones are those of this table. All others are the same for a whole group, because they're those of a row that it's joined with.
    columns: &'a [Column],
    own: Range<usize>,
    /// Whether an outer join can have a row without any of this table.
    can_be_missing: bool,
    /// What the table groups by. In here, that's what is known, because it's the same for all rows of a group.
    pub keys: Vec<Key>,
    pub partial: Vec<Partial>,
    /// What's calculated from all of them. The columns of these start with this number.
    pub totals: Vec<Aggregate>,
    first_total: usize,
    /// Whether that includes something constant, as in `sum(5)`. Without any keys, there's also a group for no rows, and nothing may be added up for it then.
    has_constants: bool,
}

/// In how many rows of a group something counts.
#[derive(Clone, Copy)]
enum Times {
    Rows,
    /// Where this column isn't null.
    Values(usize),
}

/// The place of something in a list, where it's added if it isn't there.
fn place<T: PartialEq>(all: &mut Vec<T>, value: T) -> usize {
    all.iter().position(|other| *other == value).unwrap_or_else(|| {
        all.push(value);
        all.len() - 1
    })
}

/// Whether a sum of them is exact, whatever the order is.
fn can_be_added(ty: Type) -> bool {
    matches!(ty, Type::Int32 | Type::Int64 | Type::Small(_) | Type::Decimal { .. })
}

const fn decimal(scale: u8) -> Type {
    Type::Decimal { digits: types::MAX_DIGITS, scale }
}

/// The same number as a decimal, which can have more digits. That's what a sum needs for calculating with it.
fn as_decimal(number: Expr) -> Expr {
    let ty = decimal(number.ty.scale());
    if number.ty == ty { number } else { types::converted(number, ty) }
}

/// The number of a column, now that the groups have so many.
pub fn placed(column: usize, own: &Range<usize>, width: usize) -> usize {
    if column < LATER { column } else { column - LATER - own.len() + width }
}

impl<'a> Groups<'a> {
    pub fn new(table: &'a dyn MakesGroups, columns: &'a [Column], own: Range<usize>, can_be_missing: bool, first_total: usize) -> Self {
        Groups { table, columns, own, can_be_missing, keys: vec![], partial: vec![], totals: vec![], first_total, has_constants: false }
    }

    /// Starts again, because more is a key than before. So all others have another number, and some of them may not be needed anymore.
    pub fn start_again(&mut self) {
        self.partial.clear();
        self.totals.clear();
    }

    /// If there can be a group for no rows that would count: the condition that there are some.
    pub fn has_rows(&mut self) -> Option<Expr> {
        (self.keys.is_empty() && self.has_constants).then(|| Expr::compare(Comparison::Ne, self.partial(Partial::Rows, Type::Int64), Expr::constant(0, Type::Int64)))
    }

    /// Something that's calculated once for each group. All of its columns become keys.
    pub fn known(&mut self, value: &Expr) -> Option<Expr> {
        if !value.find(|part| matches!(part.kind, ExprKind::Place | ExprKind::Unknown)).is_empty() {
            return None;
        }
        let columns = value.column_numbers();
        self.has_constants |= columns.is_empty();
        for column in columns.into_iter().filter(|column| self.own.contains(column)) {
            let (number, rounding) = (column - self.own.start, value.rounding_of(column));
            match self.keys.iter_mut().find(|key| key.column == number) {
                // It may be needed in more detail than before.
                Some(key) => key.rounding = key.rounding.zip(rounding).map(|(before, needed)| before.and(needed)),
                None => self.keys.push(Key { column: number, rounding }),
            }
        }
        Some(self.moved(value))
    }

    /// Something that's known, about the groups.
    pub fn moved(&self, value: &Expr) -> Expr {
        value.map_columns(&|column| match column {
            _ if column < self.own.start => column,
            _ if column >= self.own.end => LATER + column,
            _ => self.own.start + self.keys.iter().position(|key| key.column == column - self.own.start).expect("it's one of them"),
        })
    }

    fn bounds(&self, column: usize) -> Bounds {
        self.columns[column].bounds
    }

    fn is_known(&self, value: &Expr) -> bool {
        self.unknown_columns(value).is_empty()
    }

    fn unknown_columns(&self, value: &Expr) -> Vec<usize> {
        let is_known = |column: &usize| {
            let Some(key) = self.keys.iter().find(|key| key.column + self.own.start == *column) else { return !self.own.contains(column) };
            let Some(has) = key.rounding else { return true };
            value.rounding_of(*column).is_some_and(|needed| has.and(needed) == has)
        };
        value.column_numbers().into_iter().filter(|column| !is_known(column)).collect()
    }

    /// How many different values its largest column has, among those that aren't known.
    fn different(&self, value: &Expr) -> f64 {
        self.unknown_columns(value).into_iter().map(|column| self.table.different(column - self.own.start).unwrap_or(f64::INFINITY)).fold(0.0, f64::max)
    }

    /// Whether it's only null where one of its columns is.
    fn is_strict(&self, value: &Expr) -> bool {
        value.is_strict_for(&|column| self.bounds(column))
    }

    fn partial(&mut self, wanted: Partial, ty: Type) -> Expr {
        Expr::column(self.own.start + self.keys.len() + place(&mut self.partial, wanted), ty)
    }

    fn total(&mut self, aggregate: Aggregate) -> Expr {
        let ty = aggregate.ty();
        Expr::column(self.first_total + place(&mut self.totals, aggregate), ty)
    }

    fn times(&mut self, times: Times) -> Expr {
        let wanted = match times {
            Times::Rows => Partial::Rows,
            Times::Values(column) => Partial::Count(column - self.own.start),
        };
        let partial = self.partial(wanted, Type::Int64);
        // Without a match, it's a single row of the others.
        if self.can_be_missing && wanted == Partial::Rows { Expr::case(partial.clone().is_null(), Expr::constant(1, Type::Int64), partial) } else { partial }
    }

    /// What an aggregate of the query becomes. `None` if it needs all of the rows. `can_be_empty` says whether there's also a result for no rows.
    pub fn aggregate(&mut self, aggregate: &Aggregate, can_be_empty: bool) -> Option<Expr> {
        let can_be_null = can_be_empty || self.can_be_missing;
        let or_zero = |sum: Expr| if can_be_null { Expr::case(sum.clone().is_null(), Expr::constant(0, Type::Int64), sum) } else { sum };
        Some(match aggregate {
            Aggregate::CountRows => {
                let rows = self.times(Times::Rows);
                or_zero(self.total(Aggregate::Sum(rows)))
            }
            Aggregate::Count(value) => {
                let count = self.count(value)?;
                or_zero(self.total(Aggregate::Sum(count)))
            }
            // A sum with 128 bits is one of [pieces](Expr::pieces) by now. Those of all partial sums also add up to the total.
            Aggregate::Sum(value) if let Some(Expr { ty, kind: ExprKind::Column(number) }) = value.whole() && !self.is_known(value) => {
                let sum = self.partial(Partial::Sum(*number - self.own.start), *ty);
                self.total(Aggregate::Sum(value.with_columns(&|_| sum.clone())))
            }
            Aggregate::Sum(value) => {
                let sum = self.sum(value, Times::Rows)?;
                let (total, ty) = (self.total(Aggregate::Sum(sum)), aggregate.ty());
                // Only the total has to fit.
                if total.ty == ty { total } else { total.cast(ty) }
            }
            Aggregate::Average(value) => {
                let (sum, count) = (as_decimal(self.sum(value, Times::Rows)?), self.count(value)?);
                average(self.total(Aggregate::Sum(sum)), self.total(Aggregate::Sum(count)))
            }
            Aggregate::Min(value) | Aggregate::Max(value) => {
                let value = self.extreme(value, matches!(aggregate, Aggregate::Min(_)))?;
                self.total(aggregate.map(&|_| value.clone()))
            }
            // How often a value comes makes no difference for these.
            aggregate if !aggregate.counts_rows() && !aggregate.depends_on_order() => {
                let known: Vec<(&Expr, Expr)> = aggregate.exprs().into_iter().map(|expr| Some((expr, self.known(expr)?))).collect::<Option<_>>()?;
                let of_groups = aggregate.map(&|expr| known.iter().find(|(before, _)| *before == expr).expect("it's one of these").1.clone());
                self.total(of_groups)
            }
            _ => return None,
        })
    }

    /// The sum of a value over all rows of a group, and null if it's null in all of them. What's the same in all rows counts so many times.
    fn sum(&mut self, value: &Expr, times: Times) -> Option<Expr> {
        if self.is_known(value) || !can_be_added(value.ty) {
            return self.sum_of_known(value, times);
        }
        match &value.kind {
            ExprKind::Column(number) => {
                // A sum of whole numbers with 64 bits can need more in between.
                let ty = match self.columns[*number].ty {
                    Type::Int64 => decimal(0),
                    Type::Decimal { scale, .. } => decimal(scale),
                    _ => Type::Int64,
                };
                Some(self.partial(Partial::Sum(*number - self.own.start), ty))
            }
            ExprKind::Cast(of) if of.ty.scale() == value.ty.scale() && can_be_added(of.ty) => self.sum(of, times),
            ExprKind::Case { condition, then, otherwise } => {
                let condition = self.known(condition)?;
                let [then, otherwise] = [as_decimal(self.sum(then, times)?), as_decimal(self.sum(otherwise, times)?)];
                Some(Expr::case(condition, then, otherwise))
            }
            // One side has to be the same in all rows.
            ExprKind::Arithmetic { op: Arithmetic::Multiply, left, right } => {
                let (unknown, factor) = if self.different(left) >= self.different(right) { (left, right) } else { (right, left) };
                let factor = self.known(factor)?;
                Some(types::calculation(Arithmetic::Multiply, as_decimal(self.sum(unknown, times)?), factor, decimal(value.ty.scale())))
            }
            ExprKind::Arithmetic { op: op @ (Arithmetic::Add | Arithmetic::Subtract), left, right } => {
                let Some(times) = self.times_of(value, times) else { return self.sum_of_known(value, times) };
                let [left, right] = [as_decimal(self.sum(left, times)?), as_decimal(self.sum(right, times)?)];
                Some(types::calculation(*op, left, right, decimal(value.ty.scale())))
            }
            _ => self.sum_of_known(value, times),
        }
    }

    fn sum_of_known(&mut self, value: &Expr, times: Times) -> Option<Expr> {
        // Of floats, a product has other last digits than a sum.
        if !can_be_added(value.ty) {
            return None;
        }
        let scale = value.ty.scale();
        let value = self.known(value)?;
        if value.kind == ExprKind::Constant(0) {
            return Some(Expr::constant(0, decimal(scale)));
        }
        let times = self.times(times);
        Some(if value.kind == ExprKind::Constant(1) && scale == 0 { times } else { types::calculation(Arithmetic::Multiply, as_decimal(value), times, decimal(scale)) })
    }

    /// In how many rows a sum of several things isn't null. `None` if that can't be said for all of them together, because each could be null in other rows.
    fn times_of(&self, value: &Expr, times: Times) -> Option<Times> {
        let unknown = self.unknown_columns(value);
        match (unknown.iter().any(|column| self.bounds(*column).nullable), &unknown[..]) {
            (false, _) => Some(times),
            (true, [column]) if self.is_strict(value) => Some(Times::Values(*column)),
            _ => None,
        }
    }

    /// In how many rows of a group a value isn't null.
    fn count(&mut self, value: &Expr) -> Option<Expr> {
        let zero = || Expr::constant(0, Type::Int64);
        match &value.kind {
            ExprKind::Null => return Some(zero()),
            _ if !value.bounds(&|column| self.bounds(column)).nullable => return Some(self.times(Times::Rows)),
            ExprKind::Case { condition, then, otherwise } if !self.is_known(value) => {
                let condition = self.known(condition)?;
                return Some(Expr::case(condition, self.count(then)?, self.count(otherwise)?));
            }
            _ => {}
        }
        // The known columns are null in all rows of a group, or in none.
        match self.times_of(value, Times::Rows) {
            Some(times) if self.is_strict(value) => {
                let unknown = self.unknown_columns(value);
                let columns = value.column_numbers().into_iter().filter(|column| !unknown.contains(column) && self.bounds(*column).nullable);
                let are_null: Vec<Expr> = columns.map(|column| Expr::column(column, self.columns[column].ty).is_null()).collect();
                let times = self.times(times);
                are_null.iter().try_fold(times, |times, is_null| Some(Expr::case(self.known(is_null)?, zero(), times)))
            }
            _ => {
                let value = self.known(value)?;
                Some(Expr::case(value.is_null(), zero(), self.times(Times::Rows)))
            }
        }
    }

    /// The smallest or the largest value of a group.
    fn extreme(&mut self, value: &Expr, is_min: bool) -> Option<Expr> {
        match &value.kind {
            _ if self.is_known(value) => self.known(value),
            ExprKind::Column(number) => {
                let number = *number - self.own.start;
                Some(self.partial(if is_min { Partial::Min(number) } else { Partial::Max(number) }, value.ty))
            }
            ExprKind::Case { condition, then, otherwise } => {
                let condition = self.known(condition)?;
                Some(Expr::case(condition, self.extreme(then, is_min)?, self.extreme(otherwise, is_min)?))
            }
            _ => self.known(value),
        }
    }
}
