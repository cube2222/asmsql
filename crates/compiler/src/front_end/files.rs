//! Files where a column has another type than in their table, or isn't there. By default, the first file says what the columns are, and each value of the others is cast to that when
//! it's read, which can fail. With `union_by_name`, all files say it together, as in a `UNION`:
//!
//! ```text
//!                                            by default               union_by_name
//! 2024.parquet    id INTEGER                 id                       CAST(id AS BIGINT), NULL
//! 2025.parquet    id BIGINT, name VARCHAR    CAST(id AS INTEGER)      id, name
//! ```
//!
//! Which types fit together, and what can be cast, is in the crate for extensions, because each format needs that when it puts files together.

use super::types::cast;
use crate::{Column, Expr, Facts, Origin, Side, Type};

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

#[cfg(test)]
mod tests {
    use super::*;
    use crate::{IntervalKind, SmallInt, StructFields, Zone, front_end::types::common};
    use extension::{can_convert, common_in_files, common_type};

    /// All kinds of types that a column can have. Those with a scale come with several, because some casts depend on that.
    fn all_types() -> Vec<Type> {
        let decimals = [(1, 0), (18, 0), (18, 18), (9, 2), (20, 0), (38, 0), (38, 38), (25, 19), (38, 10)].map(|(digits, scale)| Type::Decimal { digits, scale });
        let small = [SmallInt::Int8, SmallInt::Int16, SmallInt::UInt8, SmallInt::UInt16, SmallInt::UInt32].map(Type::Small);
        let zone = Zone::utc();
        let others = [
            Type::Boolean, Type::Int32, Type::Int64, Type::UInt64, Type::Float32, Type::Float64, Type::Date, Type::Timestamp, Type::TimestampNs, Type::TimestampTz(zone), Type::TimestampTzNs(zone), Type::Time, Type::TimeNs,
            Type::Interval(IntervalKind::Parts), Type::Interval(IntervalKind::Large), Type::Text, Type::Blob, Type::Uuid, Type::Json,
        ];
        let simple: Vec<Type> = others.into_iter().chain(small).chain(decimals).collect();
        let composite = [Type::of_fields(StructFields { fields: vec![("a".into(), Type::Int32)], unsupported: vec![] }), Type::map(Type::Text, Type::Int64)];
        let lists: Vec<Type> = simple.iter().filter(|ty| !matches!(ty, Type::Interval(_)) && !ty.can_be_large()).map(|ty| Type::list(*ty)).collect();
        let deeper: Vec<Type> = lists.iter().map(|ty| Type::list(*ty)).collect();
        let arrays = [Type::array(Type::Float32, 3), Type::array(Type::Float64, 3), Type::array(Type::Float32, 4)];
        let of_arrays = arrays.map(Type::list);
        [simple, composite.to_vec(), lists, deeper, arrays.to_vec(), of_arrays.to_vec()].concat()
    }

    /// What's in a list or an array.
    fn within(ty: Type) -> Option<Type> {
        match ty {
            Type::List(of) => Some(*of),
            Type::Array((of, _)) => Some(*of),
            _ => None,
        }
    }

    /// The rules only know the types, and here's what the casts really do.
    #[test]
    fn what_can_be_converted_has_a_cast() {
        let is_simple = |ty: Type| {
            let mut ty = ty;
            while let Some(of) = within(ty) {
                ty = of;
            }
            !matches!(ty, Type::Struct(_) | Type::Map(_) | Type::Interval(_)) && !ty.can_be_large()
        };
        let depth = |mut ty: Type| {
            let mut depth = 0;
            while let Some(of) = within(ty) {
                (ty, depth) = (of, depth + 1);
            }
            depth
        };
        let (all, mut possible) = (all_types(), 0);
        for from in &all {
            for to in &all {
                let has_cast = || cast(Expr::column(0, from.without_small()).with_small(*from), *to).is_ok();
                let expected = is_simple(*from) && is_simple(*to) && depth(*from) == depth(*to) && has_cast();
                assert_eq!(can_convert(*from, *to), expected, "{from} to {to}");
                possible += expected as usize;
                // What files have in common has a cast from both, unless they have the same type.
                if let Some(both) = common_in_files(*from, *to)
                    && is_simple(*from) && is_simple(*to) && depth(*from) == depth(*to)
                {
                    assert!([from, to].iter().all(|ty| **ty == both || can_convert(**ty, both)), "{from} and {to} are {both}");
                }
                assert_eq!(common_in_files(*from, *to), common_in_files(*to, *from), "{from} and {to}");
                // In a `UNION`, more is possible, because structs are matched there.
                if let Some(ty) = common_type(*from, *to) {
                    assert_eq!(common(*from, *to).unwrap(), ty);
                }
            }
        }
        assert!(possible > 1000, "{possible} are possible");
    }
}
