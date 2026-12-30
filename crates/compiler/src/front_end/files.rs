//! Files where a column has another type than in the first one of their table. Each value is cast to that when it's read, which can fail:
//!
//! ```text
//! 2024.parquet    id INTEGER
//! 2025.parquet    id BIGINT      read as CAST(id AS INTEGER)
//! ```

use super::types::cast;
use crate::{Column, Expr, Facts, Origin, Side, Type};
use std::iter::successors;

/// Whether that's possible, for those values that fit.
pub fn can_convert(from: Type, to: Type) -> bool {
    let within = |ty: Type| successors(Some(ty), |ty| if let Type::List(of) = ty { Some(**of) } else { None });
    let is_simple = |ty: Type| within(ty).last().is_some_and(|ty| !matches!(ty, Type::Struct(_) | Type::Map(_) | Type::Interval(_)) && !ty.can_be_large());
    within(from).count() == within(to).count() && is_simple(from) && is_simple(to) && cast(Expr::column(0, from.without_small()), to).is_ok()
}

impl Side {
    /// The rows of such a file. `facts` are those of its table, and `others` has the numbers of these columns, with their types in the file and in the table.
    pub fn of_file(facts: &Facts, others: &[(usize, Type, Type)]) -> Side {
        let mut facts = facts.clone();
        let mut columns: Vec<Expr> = facts.columns.iter().enumerate().map(|(number, column)| Expr::column(number, column.ty)).collect();
        for (number, from, to) in others {
            let stored = from.without_small();
            facts.columns[*number] = Column::any(stored, true);
            columns[*number] = cast(Expr::column(*number, stored), *to).expect("this was checked").without_small();
        }
        Side { origin: Origin::Table(0), facts, filter: None, columns }
    }
}
