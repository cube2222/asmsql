//! Files where a column has another type than in their table, or isn't there. By default, the first file says what the columns are, and each value of the others is cast to that when
//! it's read, which can fail. With `union_by_name`, all files say it together, as in a `UNION`:
//!
//! ```text
//!                                            by default               union_by_name
//! 2024.parquet    id INTEGER                 id                       CAST(id AS BIGINT), NULL
//! 2025.parquet    id BIGINT, name VARCHAR    CAST(id AS INTEGER)      id, name
//! ```

use super::types::{cast, common};
use crate::{Column, Expr, Facts, Origin, Side, Type};
use std::iter::successors;

/// Whether that's possible, for those values that fit.
pub fn can_convert(from: Type, to: Type) -> bool {
    let within = |ty: Type| successors(Some(ty), |ty| if let Type::List(of) = ty { Some(**of) } else { None });
    let is_simple = |ty: Type| within(ty).last().is_some_and(|ty| !matches!(ty, Type::Struct(_) | Type::Map(_) | Type::Interval(_)) && !ty.can_be_large());
    within(from).count() == within(to).count() && is_simple(from) && is_simple(to) && cast(Expr::column(0, from.without_small()), to).is_ok()
}

/// The type of a column that has these types in two files. `None` if they are too different. Mostly that's the one of a `UNION`, but there are more pairs that work: true and false can be
/// next to numbers, and what has nothing else in common becomes text.
pub fn common_in_files(left: Type, right: Type) -> Option<Type> {
    let is_number = |ty: Type| matches!(ty, Type::Int32 | Type::Int64 | Type::UInt64 | Type::Small(_) | Type::Float32 | Type::Float64 | Type::Decimal { .. });
    match (left, right) {
        (Type::List(left), Type::List(right)) => common_in_files(*left, *right).map(Type::list),
        (Type::Text, _) | (_, Type::Text) => Some(Type::Text),
        (Type::Boolean, number) | (number, Type::Boolean) if is_number(number) => Some(number),
        _ => match common(left, right) {
            // With all digits, we couldn't read it from both. Hardly any file has numbers that need them, and those are an error.
            Ok(Type::Decimal { digits: 19.., scale }) if !left.can_be_large() && !right.can_be_large() => Some(Type::Decimal { digits: 18, scale }),
            Ok(ty) => Some(ty),
            Err(_) => [left, right].iter().all(|ty| can_convert(*ty, Type::Text)).then_some(Type::Text),
        },
    }
}

impl Side {
    /// The rows of such a file. `facts` are those of its table, and `others` has the numbers of these columns, with their types in the file and in the table. Those that aren't in the file
    /// have none there.
    pub fn of_file(facts: &Facts, others: &[(usize, Option<Type>, Type)]) -> Side {
        let mut facts = facts.clone();
        let mut columns: Vec<Expr> = facts.columns.iter().enumerate().map(|(number, column)| Expr::column(number, column.ty)).collect();
        for (number, from, to) in others {
            let Some(from) = from else {
                columns[*number] = Expr::null(to.without_small());
                continue;
            };
            let stored = from.without_small();
            facts.columns[*number] = Column::any(stored, true);
            columns[*number] = cast(Expr::column(*number, stored), *to).expect("this was checked").without_small();
        }
        Side { origin: Origin::Table(0), facts, filter: None, columns }
    }
}
