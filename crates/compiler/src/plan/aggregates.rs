//! What's calculated for each group.

use super::{Expr, ExprKind, KeySet, Rank, SortKey, Type};
use crate::{ConstantText, RowFunction, lists::ListRow};

/// Something about the distances from the average. With `of_sample`, the values are only some of those that it should be about. Then it's corrected a bit, and there have
/// to be more of them.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash)]
pub enum Spread {
    /// The average of their squares, or the square root of that, which is the standard deviation.
    Variance { of_sample: bool, is_root: bool },
    /// The average of their third powers in standard deviations, always for a sample. It's above 0 if there are a few values that are far above the others. Null if all values are
    /// the same.
    Skewness,
    /// The same with fourth powers, minus the 3 of a normal distribution. It's larger if there are values far away in any direction.
    Kurtosis { of_sample: bool },
}

impl Spread {
    /// How many values there have to be, or the result is null.
    pub fn least(self) -> i64 {
        match self {
            Spread::Variance { of_sample, .. } => 1 + of_sample as i64,
            Spread::Skewness => 3,
            Spread::Kurtosis { of_sample } => if of_sample { 4 } else { 2 },
        }
    }
}

/// What's asked about pairs of numbers, `x` and `y`. All of these are floats with 64 bits, and null without any pairs.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash)]
pub enum OfPairs {
    /// The sum of the products of their distances from the averages: of `x` with itself, of both, or of `y` with itself.
    Products(usize),
    /// The second one of these for each pair. If they are only some of those that it should be about, it's a bit larger, and there have to be two of them.
    Covariance { of_sample: bool },
    /// From -1 to 1. Null if one of them is always the same.
    Correlation,
    /// The line that's closest to all pairs, in the direction of `y`: how steep it is, and where `x` is 0. Null if `x` is always the same.
    Slope,
    Intercept,
    /// The square of the correlation. It's 1 if only `y` is always the same.
    Determination,
}

/// What's asked about the different values of a group and how often each of them comes.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash)]
pub enum OfCounts {
    /// The value that comes most often. Of several ones, it's the smallest or the largest one. Null doesn't count.
    MostOften { largest: bool },
    /// The values as a list, in any order, where null is one of them. What it's about is an [item](ListRow::Item) of that already, as for `array_agg`.
    Values,
    /// How often each one comes, as a list in the same order as the one of the values.
    Counts,
    /// The sum of `count * log2(count)`, without null. That's a float with 64 bits.
    Logarithms,
}

/// Whether an aggregate has to look at all values at once.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash)]
pub enum Precision {
    /// It does, and that needs groups.
    Exact,
    /// It's the same, unless there are so many rows that something [smaller](Precision::Sketched) is better.
    Approximate,
    /// It's only the same if something else needs groups.
    Rough,
    /// Each thread only keeps something small about the values, without any groups: a [`Sketch`](crate::Sketch), or a random sample.
    Sketched,
    /// It's exact, and about a [frame](super::Frame) that slides over the rows. The runtime knows which values are in there, without any groups.
    InFrame,
}

impl Precision {
    /// Whether it may become smaller.
    pub fn is_open(self) -> bool {
        matches!(self, Precision::Approximate | Precision::Rough)
    }
}

#[derive(Clone, Debug, PartialEq, Eq, Hash)]
pub enum Aggregate {
    CountRows,
    /// How many values aren't null.
    Count(Expr),
    /// How many different values there are, or about how many. That depends on the precision.
    ApproximateCount { of: Expr, precision: Precision },
    /// The others are null if there are no values. If this and the average are about floats, they have 64 bits.
    Sum(Expr),
    /// The same for decimals whose sum can need more than 64 bits. The result is a [large decimal](crate::large).
    LargeSum(Expr),
    Average(Expr),
    Min(Expr),
    Max(Expr),
    /// How far the values are from their average. That's a float with 64 bits, and null if there are too few values.
    Spread { of: Expr, kind: Spread },
    /// Something about `x` and `y`, which are floats with 64 bits. Either both of them are null or none.
    Pairs { of: Box<[Expr; 2]>, kind: OfPairs },
    /// The product of floats with 64 bits, and null if there are no values.
    Product(Expr),
    /// All numbers, combined bit by bit: a bit is set if it is in any of them, or in an odd number of them. Null if there are none.
    Bits { of: Expr, is_xor: bool },
    /// What's at this place if all values are sorted, for medians and other quantiles.
    Ranked { of: Expr, rank: Rank, precision: Precision },
    /// Something about the different values and their counts. Null if there's nothing that counts.
    OfCounts { of: Expr, kind: OfCounts },
    /// A count, a sum, an average, a spread, a quantile or a list where each value only counts once. The values of the list are in any order.
    Distinct(Box<Aggregate>),
    /// Puts the text of all rows together, see [`TextOfRows`].
    Concat(Box<TextOfRows>),
    /// Something of the row that comes first in some order.
    Best(Box<BestRow>),
}

/// The value of the best row, also if it's null. Null if there's none.
#[derive(Clone, Debug, PartialEq, Eq, Hash)]
pub struct BestRow {
    pub value: Expr,
    /// The first one is the best. The last key is the place in the table, so it's never up to chance which row that is.
    pub order: Vec<SortKey>,
    /// If it's set, only rows count for which this is true.
    pub when: Option<Expr>,
}

/// The texts of all rows where it isn't null, one after the other. Null if there are none.
#[derive(Clone, Debug, PartialEq, Eq, Hash)]
pub struct TextOfRows {
    pub text: Expr,
    /// Comes between any two of them.
    pub separator: ConstantText,
    /// Whether the same text only counts once, where it comes first.
    pub is_distinct: bool,
    /// Where that doesn't decide, they come in the order of the table. If each text only counts once, all of these are the same for the same text.
    pub order: Vec<SortKey>,
    /// If it's set, only this many of the first ones are needed. There can still be more of them.
    pub needed: Option<usize>,
    /// Whether the query joins several tables for it. Then there's no such order, and any other will do.
    pub is_of_join: bool,
}

/// The value itself, if a text is what `array_agg` collects for one. Then it never has to be made on its own.
pub fn collected(text: &Expr) -> (&Expr, bool) {
    match &text.kind {
        ExprKind::OfRow { function: RowFunction::List { kind: ListRow::Item, .. }, values } => (&values[0], true),
        _ => (text, false),
    }
}

impl TextOfRows {
    /// Whether the rows have to be sorted for it. Otherwise, all that matters is the order of the table.
    fn needs_sorting(&self) -> bool {
        self.is_distinct || !self.order.is_empty() || self.needed.is_some()
    }
}

/// Decides how texts get into the order of the table. That's easy if the rows of a group come one after the other. But if there are first parts of it that are about
/// different values, or more keys, then the rows of several of them alternate, so that these texts have to be sorted as well.
pub fn with_sorted_texts(aggregates: &[Aggregate], sets: &[KeySet]) -> Vec<Aggregate> {
    let has_parts = !sets.is_empty() || aggregates.iter().any(|aggregate| aggregate.distinct_value().is_some() || aggregate.sorts_values());
    let sorted = |aggregate: &Aggregate| match aggregate {
        Aggregate::Concat(of) if has_parts && !of.needs_sorting() => {
            let order = vec![SortKey { expr: Expr::place(), descending: false, nulls_first: false }];
            Aggregate::Concat(Box::new(TextOfRows { order, ..(**of).clone() }))
        }
        _ => aggregate.clone(),
    };
    aggregates.iter().map(sorted).collect()
}

impl Aggregate {
    /// Sorts the rows of each group for a text that only needs the order of the table, or none. That takes longer, but such rows can go to disk. Returns whether that changes anything.
    pub(super) fn sort_by_place(&mut self) -> bool {
        let Aggregate::Concat(of) = self else { return false };
        let changes = !of.needs_sorting();
        if changes {
            of.order.push(SortKey { expr: Expr::place(), descending: false, nulls_first: false });
        }
        changes
    }

    pub fn ty(&self) -> Type {
        match self {
            Aggregate::Distinct(of) => of.ty(),
            Aggregate::Concat(_) | Aggregate::OfCounts { kind: OfCounts::Values | OfCounts::Counts, .. } => Type::Text,
            Aggregate::OfCounts { kind: OfCounts::Logarithms, .. } => Type::Float64,
            Aggregate::Best(of) => of.value.ty,
            Aggregate::Sum(Expr { ty: Type::Decimal { scale, .. }, .. }) => Type::Decimal { digits: 38, scale: *scale },
            Aggregate::LargeSum(Expr { ty: Type::Decimal { scale, .. }, .. }) => Type::LargeDecimal { digits: 38, scale: *scale },
            Aggregate::LargeSum(_) => unreachable!("it's only for decimals"),
            Aggregate::Sum(Expr { ty: ty @ (Type::Float64 | Type::Interval(_)), .. }) => *ty,
            Aggregate::CountRows | Aggregate::Count(_) | Aggregate::ApproximateCount { .. } | Aggregate::Sum(_) => Type::Int64,
            Aggregate::Average(_) | Aggregate::Spread { .. } | Aggregate::Pairs { .. } | Aggregate::Product(_) | Aggregate::Ranked { rank: Rank::Between(_), .. } => Type::Float64,
            Aggregate::Min(value) | Aggregate::Max(value) | Aggregate::Bits { of: value, .. } | Aggregate::Ranked { of: value, .. } | Aggregate::OfCounts { of: value, .. } => value.ty,
        }
    }

    /// What it's about, unless it only counts rows. If it's about pairs, that's the first one of them.
    pub fn value(&self) -> Option<&Expr> {
        match self {
            Aggregate::CountRows => None,
            Aggregate::Count(value) | Aggregate::Sum(value) | Aggregate::LargeSum(value) | Aggregate::Average(value) | Aggregate::Min(value) | Aggregate::Max(value) | Aggregate::Product(value) => Some(value),
            Aggregate::Pairs { of, .. } => Some(&of[0]),
            Aggregate::ApproximateCount { of, .. } | Aggregate::Spread { of, .. } | Aggregate::Bits { of, .. } | Aggregate::Ranked { of, .. } | Aggregate::OfCounts { of, .. } => Some(of),
            Aggregate::Distinct(of) => of.value(),
            Aggregate::Concat(of) => Some(&of.text),
            Aggregate::Best(of) => Some(&of.value),
        }
    }

    /// What it's calculated from.
    pub fn exprs(&self) -> Vec<&Expr> {
        let (order, when) = match self {
            Aggregate::Concat(of) => (&of.order[..], None),
            Aggregate::Best(of) => (&of.order[..], of.when.as_ref()),
            _ => (&[][..], None),
        };
        let second = if let Aggregate::Pairs { of, .. } = self { Some(&of[1]) } else { None };
        self.value().into_iter().chain(second).chain(order.iter().map(|key| &key.expr)).chain(when).collect()
    }

    /// The same about something else.
    pub fn map(&self, change: &dyn Fn(&Expr) -> Expr) -> Aggregate {
        match self {
            Aggregate::CountRows => Aggregate::CountRows,
            Aggregate::Count(value) => Aggregate::Count(change(value)),
            Aggregate::ApproximateCount { of, precision } => Aggregate::ApproximateCount { of: change(of), precision: *precision },
            Aggregate::Sum(value) => Aggregate::Sum(change(value)),
            Aggregate::LargeSum(value) => Aggregate::LargeSum(change(value)),
            Aggregate::Average(value) => Aggregate::Average(change(value)),
            Aggregate::Spread { of, kind } => Aggregate::Spread { of: change(of), kind: *kind },
            Aggregate::Pairs { of, kind } => Aggregate::Pairs { of: Box::new([change(&of[0]), change(&of[1])]), kind: *kind },
            Aggregate::Product(value) => Aggregate::Product(change(value)),
            Aggregate::Bits { of, is_xor } => Aggregate::Bits { of: change(of), is_xor: *is_xor },
            Aggregate::Ranked { of, rank, precision } => Aggregate::Ranked { of: change(of), rank: *rank, precision: *precision },
            Aggregate::OfCounts { of, kind } => Aggregate::OfCounts { of: change(of), kind: *kind },
            Aggregate::Min(value) => Aggregate::Min(change(value)),
            Aggregate::Max(value) => Aggregate::Max(change(value)),
            Aggregate::Distinct(of) => Aggregate::Distinct(Box::new(of.map(change))),
            Aggregate::Concat(of) => {
                let order = of.order.iter().map(|key| key.map(change)).collect();
                Aggregate::Concat(Box::new(TextOfRows { text: change(&of.text), order, ..(**of).clone() }))
            }
            Aggregate::Best(of) => {
                let order = of.order.iter().map(|key| key.map(change)).collect();
                Aggregate::Best(Box::new(BestRow { value: change(&of.value), order, when: of.when.as_ref().map(change) }))
            }
        }
    }

    /// Whether a value can be taken out again, and the result is exactly as if it had never been there.
    pub fn can_be_subtracted(&self) -> bool {
        match self {
            Aggregate::CountRows | Aggregate::Count(_) => true,
            Aggregate::Sum(value) | Aggregate::Average(value) => !value.ty.is_float(),
            _ => false,
        }
    }

    pub fn is_count(&self) -> bool {
        match self {
            Aggregate::CountRows | Aggregate::Count(_) | Aggregate::ApproximateCount { .. } => true,
            Aggregate::Distinct(of) => of.is_count(),
            _ => false,
        }
    }

    /// The value of which only the one with this rank matters, and whether each one only counts once.
    pub fn ranked(&self) -> Option<(&Expr, Rank, bool)> {
        match self {
            Aggregate::Ranked { of, rank, .. } if self.needs_groups() => Some((of, *rank, false)),
            Aggregate::Distinct(aggregate) => aggregate.ranked().map(|(of, rank, _)| (of, rank, true)),
            _ => None,
        }
    }

    /// The same for the rows of a join, see [`TextOfRows::is_of_join`].
    pub fn of_join(self) -> Aggregate {
        if let Aggregate::Concat(of) = self { Aggregate::Concat(Box::new(TextOfRows { is_of_join: true, ..*of })) } else { self }
    }

    /// The same without anything that's only approximate.
    pub fn exact(self) -> Aggregate {
        if let Aggregate::ApproximateCount { of, .. } = self { Aggregate::Distinct(Box::new(Aggregate::Count(of))) } else { self }
    }

    /// The same for a frame that slides over the rows. Those that are only possible for groups stay as they are.
    pub fn in_frame(self) -> Aggregate {
        let precision = Precision::InFrame;
        match self {
            Aggregate::Distinct(of) => match *of {
                Aggregate::Count(of) => Aggregate::ApproximateCount { of, precision },
                of => Aggregate::Distinct(Box::new(of)),
            },
            Aggregate::ApproximateCount { of, .. } => Aggregate::ApproximateCount { of, precision },
            Aggregate::Ranked { of, rank, .. } if !of.ty.is_text() => Aggregate::Ranked { of, rank, precision },
            other => other,
        }
    }

    /// Whether it's only possible for groups. That goes for everything that needs all values at once: to sort them, or to find out which ones are the same. And for
    /// what keeps more of a row than a few numbers. For all others, it's enough to go through the rows in any order.
    pub fn needs_groups(&self) -> bool {
        match self {
            Aggregate::ApproximateCount { precision, .. } | Aggregate::Ranked { precision, .. } => !matches!(precision, Precision::Sketched | Precision::InFrame),
            _ => matches!(self, Aggregate::OfCounts { .. } | Aggregate::Distinct(_) | Aggregate::Concat(_) | Aggregate::Best(_)),
        }
    }

    /// Whether the order of the rows of its table is all that decides about the result.
    pub fn needs_order_of_table(&self) -> bool {
        match self {
            Aggregate::Concat(of) => of.order.is_empty(),
            Aggregate::Best(of) => matches!(&of.order[..], [key] if key.expr.kind == ExprKind::Place),
            _ => false,
        }
    }

    /// Whether the values have to be sorted.
    pub fn sorts_values(&self) -> bool {
        self.ranked().is_some() || matches!(self, Aggregate::Concat(of) if of.needs_sorting())
    }

    /// The value of which each one only counts once, because the rows are grouped by it first.
    pub fn distinct_value(&self) -> Option<&Expr> {
        let of = match self {
            Aggregate::Distinct(of) => of,
            Aggregate::OfCounts { of, .. } => return Some(collected(of).0),
            Aggregate::ApproximateCount { of, .. } if self.needs_groups() => return Some(of),
            _ => return None,
        };
        // Numbers are easier to compare than the texts that they become in a list. And different numbers can have some of the same pieces.
        of.value().filter(|_| of.ranked().is_none()).map(|value| if let Aggregate::Concat(_) = **of { collected(value).0 } else { value.whole().unwrap_or(value) })
    }
}
