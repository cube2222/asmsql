//! What's calculated for each group.

use super::{Expr, ExprKind, KeySet, Rank, SortKey, Type};
use crate::{ConstantText, RowFunction, lists::ListRow};

/// The variance, or its square root, which is the standard deviation.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash)]
pub struct Spread {
    /// Whether the values are only some of those that it should be about. Then it's a bit larger, and there have to be two of them.
    pub of_sample: bool,
    pub is_root: bool,
}

#[derive(Clone, Debug, PartialEq, Eq, Hash)]
pub enum Aggregate {
    CountRows,
    /// How many values aren't null.
    Count(Expr),
    /// The others are null if there are no values. If this and the average are about floats, they have 64 bits.
    Sum(Expr),
    Average(Expr),
    Min(Expr),
    Max(Expr),
    /// How far the values are from their average. That's a float with 64 bits, and null if there are too few values.
    Spread { of: Expr, kind: Spread },
    /// What's at this place if all values are sorted, for medians and other quantiles.
    Ranked { of: Expr, rank: Rank },
    /// The value that comes most often. Of several ones, it's the smallest or the largest one.
    MostOften { of: Expr, largest: bool },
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
        self.is_distinct || !self.order.is_empty()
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
    pub fn ty(&self) -> Type {
        match self {
            Aggregate::Distinct(of) => of.ty(),
            Aggregate::Concat(_) => Type::Text,
            Aggregate::Best(of) => of.value.ty,
            Aggregate::Sum(Expr { ty: Type::Decimal { scale, .. }, .. }) => Type::Decimal { digits: 38, scale: *scale },
            Aggregate::Sum(Expr { ty: ty @ (Type::Float64 | Type::Interval), .. }) => *ty,
            Aggregate::CountRows | Aggregate::Count(_) | Aggregate::Sum(_) => Type::Int64,
            Aggregate::Average(_) | Aggregate::Spread { .. } | Aggregate::Ranked { rank: Rank::Between(_), .. } => Type::Float64,
            Aggregate::Min(value) | Aggregate::Max(value) | Aggregate::Ranked { of: value, .. } | Aggregate::MostOften { of: value, .. } => value.ty,
        }
    }

    /// What it's about, unless it only counts rows.
    pub fn value(&self) -> Option<&Expr> {
        match self {
            Aggregate::CountRows => None,
            Aggregate::Count(value) | Aggregate::Sum(value) | Aggregate::Average(value) | Aggregate::Min(value) | Aggregate::Max(value) => Some(value),
            Aggregate::Spread { of, .. } | Aggregate::Ranked { of, .. } | Aggregate::MostOften { of, .. } => Some(of),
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
        self.value().into_iter().chain(order.iter().map(|key| &key.expr)).chain(when).collect()
    }

    /// The same about something else.
    pub fn map(&self, change: &dyn Fn(&Expr) -> Expr) -> Aggregate {
        match self {
            Aggregate::CountRows => Aggregate::CountRows,
            Aggregate::Count(value) => Aggregate::Count(change(value)),
            Aggregate::Sum(value) => Aggregate::Sum(change(value)),
            Aggregate::Average(value) => Aggregate::Average(change(value)),
            Aggregate::Spread { of, kind } => Aggregate::Spread { of: change(of), kind: *kind },
            Aggregate::Ranked { of, rank } => Aggregate::Ranked { of: change(of), rank: *rank },
            Aggregate::MostOften { of, largest } => Aggregate::MostOften { of: change(of), largest: *largest },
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

    pub fn is_count(&self) -> bool {
        match self {
            Aggregate::CountRows | Aggregate::Count(_) => true,
            Aggregate::Distinct(of) => of.is_count(),
            _ => false,
        }
    }

    /// The value of which only the one with this rank matters, and whether each one only counts once.
    pub fn ranked(&self) -> Option<(&Expr, Rank, bool)> {
        match self {
            Aggregate::Ranked { of, rank } => Some((of, *rank, false)),
            Aggregate::Distinct(aggregate) => aggregate.ranked().map(|(of, rank, _)| (of, rank, true)),
            _ => None,
        }
    }

    /// Whether it's only possible for groups. That goes for everything that needs all values at once: to sort them, or to find out which ones are the same. And for
    /// what keeps more of a row than a few numbers. For all others, it's enough to go through the rows in any order.
    pub fn needs_groups(&self) -> bool {
        matches!(self, Aggregate::Ranked { .. } | Aggregate::MostOften { .. } | Aggregate::Distinct(_) | Aggregate::Concat(_) | Aggregate::Best(_))
    }

    /// Whether the values have to be sorted.
    pub fn sorts_values(&self) -> bool {
        self.ranked().is_some() || matches!(self, Aggregate::Concat(of) if of.needs_sorting())
    }

    /// The value of which each one only counts once, because the rows are grouped by it first.
    pub fn distinct_value(&self) -> Option<&Expr> {
        let of = match self {
            Aggregate::Distinct(of) => of,
            Aggregate::MostOften { of, .. } => return Some(of),
            _ => return None,
        };
        // Numbers are easier to compare than the texts that they become in a list.
        of.value().filter(|_| of.ranked().is_none()).map(|value| if let Aggregate::Concat(_) = **of { collected(value).0 } else { value })
    }
}
