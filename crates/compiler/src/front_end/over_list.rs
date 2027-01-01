//! Subqueries over the values of a list from the query around them. Most of them are the same as a function of that list:
//!
//! ```text
//! ARRAY(SELECT x + 1 FROM unnest(a) AS u (x))                     list_transform(a, lambda x: x + 1)
//! (SELECT sum(x) FROM unnest(a) AS u (x) WHERE x > 3)             list_sum(list_filter(a, lambda x: x > 3))
//! EXISTS (SELECT * FROM unnest(a) AS u (x) WHERE x = 'b')         list_contains(a, 'b')
//! EXISTS (SELECT * FROM unnest(a) AS u (x) WHERE f(x))            len(list_filter(a, lambda x: f(x))) > 0
//! (SELECT p.value FROM unnest(a) AS u (p) WHERE p.key = 'b')      a[[i for p, i in a if p.key = 'b'][1]].value, and an error if there are several
//! ```
//!
//! For a single value, its place is found first. So something like `x::INTEGER` is only calculated for that one, and the others can't fail.
//!
//! Otherwise, each different list gets a [number](super::numbers), and the rows are joined with what the subquery returns for it. With short lists, that takes many times as long. It's still
//! what happens for everything that isn't possible here: other tables or several lists in `FROM`, groups, window functions, and aggregates that no function of a list is the same as.
//!
//! Nothing here is ever an error. If something isn't possible, the subquery is joined.

use super::{
    Clauses,
    expression::{GroupScope, Scope, expression, passes},
    grouping::Keys,
    intervals,
    lambda::Items,
    list_functions,
    lists::{self, values_of},
    random,
    subqueries::{Around, compare_all, comparison},
    tables::Tables,
    types::{self, long},
};
use crate::{
    Aggregate, Comparison, Error, Expr, ExprKind, ListFunction, Result, RowFunction, SortKey, Spread, TextFunction, TextOfRows, Type,
    lists::{ListKind, ListOrder, ListRow},
};
use sqlparser::ast;
use std::{cell::Cell, collections::HashMap};

/// The rows of such a subquery after its `WHERE`. The columns of [`Items`] stand for a value and its place.
pub struct Rows<'s, 'a> {
    clauses: &'s Clauses<'a>,
    tables: Tables,
    items: Items,
    filter: Option<Expr>,
    /// Whether any row passes the filter, if that only compares the values with something else. That's faster than making a list of those that do.
    is_any: Option<Expr>,
}

/// What an aggregate returns for the values of a list.
enum Part {
    Value(Expr),
    /// The list itself, in place of what was [collected](lists::as_collected) for it.
    Items(Expr),
}

/// Whether that's what a subquery can be about. There are more reasons against it, but they only show on the way.
pub fn is_possible(clauses: &Clauses) -> bool {
    let has_groups = clauses.is_grouped() && !clauses.has_only_total();
    !has_groups && clauses.from.has_only_lists() && !clauses.has_windows() && !clauses.has_unnests() && !random::needs_rows(clauses.select)
}

/// Whether these can be looked for in a list right as they are.
fn is_simple(value: Type, of: Type) -> bool {
    value == of && !of.is_float() && !of.is_composite() && values_of(of).is_none() && !intervals::is_interval(of)
}

/// Whether a condition such as `x = y` is true for any of the values, if it compares these with something that's the same for all of them.
fn is_any(condition: &ast::Expr, items: &Items, scope: &mut dyn Scope) -> Option<Expr> {
    let ast::Expr::BinaryOp { left, op, right } = condition else { return None };
    let op = comparison(op)?;
    [(left, right, op.swapped()), (right, left, op)].into_iter().find_map(|(item, value, op)| {
        let item = expression(item, scope).ok()?;
        let (list, value) = (items.list_of(&item)?, lists::value_for(value, item.ty, scope).ok()?);
        (is_simple(value.ty, item.ty) && !items.are_in(&value) && !value.is_fallible()).then(|| lists::is_true_for_any(value, op, list))
    })
}

impl<'s, 'a> Rows<'s, 'a> {
    pub fn new(clauses: &'s Clauses<'a>, around: Around) -> Result<Option<Self>> {
        let Some((items, tables)) = clauses.from.values_of_list(around)? else { return Ok(None) };
        let conditions = clauses.conditions().into_iter().map(|condition| passes(condition, &mut clauses.scope(&tables, around))).collect::<Result<Vec<Expr>>>()?;
        let filter = conditions.into_iter().reduce(types::and);
        let is_any = if let [condition] = clauses.conditions()[..] { is_any(condition, &items, &mut clauses.scope(&tables, around)) } else { None };
        Ok(Some(Rows { clauses, tables, items, filter, is_any }))
    }

    /// A list with something for each row, or only for those where a condition is true. `None` if that needs decimals with more than 64 bits, which aren't possible in there.
    fn list(&self, value: Expr, when: Option<Expr>) -> Option<Expr> {
        let when = when.filter(|when| types::constant(when) != Some(1));
        let filter = self.filter.iter().cloned().chain(when).reduce(Expr::and_if_needed);
        let is_large = |part: &Expr| part.ty.is_large() || matches!(part.kind, ExprKind::LargeConstant(_));
        let is_possible = filter.iter().chain([&value]).all(|expr| expr.find(is_large).is_empty());
        is_possible.then(|| self.items.each(value, filter))
    }

    /// How many rows there are, or for how many of them a condition is true. Null if the list is.
    fn count(&self, when: Option<Expr>) -> Option<Expr> {
        if self.filter.is_none() && when.is_none() {
            return Some(lists::length(self.items.list().clone()));
        }
        self.list(Expr::constant(1, Type::Int32), when).map(lists::length)
    }

    /// Whether there are any.
    fn has(&self, when: Option<Expr>) -> Option<Expr> {
        let has_some = Expr::compare(Comparison::Gt, self.count(when)?, long(0));
        Some(types::first_present(vec![has_some, Expr::constant(0, Type::Boolean)]))
    }

    /// The same as [`Self::list`] in some order. Where that doesn't decide, rows are in the order of the list.
    fn sorted(&self, value: &Expr, order: &[SortKey], when: Option<Expr>) -> Option<Expr> {
        let list = self.list(value.clone(), when.clone())?;
        let [SortKey { expr: key, descending, nulls_first }] = order else { return order.is_empty().then_some(list) };
        if key.is_composite() || values_of(key.ty).is_some() || intervals::has_parts(key.ty) {
            return None;
        }
        let order = ListOrder { descending: *descending, nulls_first: *nulls_first, is_distinct: false, of_places: false };
        if key == value {
            return Some(lists::sorted(list, order));
        }
        Some(lists::at_places(list, lists::places_in_order(self.list(key.clone(), when)?, order)))
    }

    /// Where the first of the rows is in the list, or the one with another number, which counts from the end if it's below 0. Null if there are fewer.
    fn place(&self, number: i64, order: &[SortKey], when: Option<Expr>) -> Option<Expr> {
        if self.filter.is_some() || when.is_some() || !order.is_empty() {
            return self.sorted(&self.items.place(), order, when).map(|places| lists::item(places, long(number)));
        }
        let count = lists::length(self.items.list().clone());
        let has = Expr::compare(Comparison::Ge, count.clone(), long(number.abs()));
        Some(Expr::case(has, if number > 0 { long(number) } else { count }, Expr::null(Type::Int64)))
    }

    /// Something about the row with this place. It's only calculated there. Null if there's none.
    fn at(&self, place: Expr, value: &Expr) -> Expr {
        Expr::case_if_needed(place.clone().is_present(), self.items.at(&place, value), Expr::null(value.ty))
    }

    // ---- Without aggregates ----

    pub fn exists(&self, around: Around) -> Result<Option<Expr>> {
        let (0, None | Some(1..)) = self.clauses.numbers_of_rows(around)? else { return Ok(None) };
        Ok(self.is_any.clone().or_else(|| self.has(None)))
    }

    /// Whether `value op column` holds for any of the rows, for each of these values. If that's not known for some, and it isn't true for the others, it's null.
    pub fn any(&self, around: Around, values: &[Expr], op: Comparison) -> Result<Option<Expr>> {
        let (0, None) = self.clauses.numbers_of_rows(around)? else { return Ok(None) };
        let columns: Vec<Expr> = self.clauses.columns(&mut self.clauses.scope(&self.tables, around))?.supported.into_iter().map(|column| column.expr).collect();
        if let ([value], [column], None) = (values, &columns[..], &self.filter)
            && is_simple(value.ty, column.ty)
            && let Some(list) = self.items.list_of(column)
        {
            let is_null = list.clone().is_null();
            return Ok(Some(Expr::case(is_null, Expr::constant(0, Type::Boolean), lists::any_of(value.clone(), op, list)?)));
        }
        let holds = compare_all(values.to_vec(), op, columns)?;
        let (Some(is_true), Some(is_unknown)) = (self.has(Some(holds.clone())), self.has(Some(holds.is_null()))) else { return Ok(None) };
        Ok(Some(is_true.or(Expr::case(is_unknown, Expr::null(Type::Boolean), Expr::constant(0, Type::Boolean)))))
    }

    /// The only column of the only row, or of the first one with `LIMIT 1`.
    pub fn value(&self, around: Around) -> Result<Option<Expr>> {
        let (offset, rows) = self.clauses.numbers_of_rows(around)?;
        let (columns, order) = self.clauses.outputs(&mut self.clauses.scope(&self.tables, around))?;
        let value = &columns[0].expr;
        Ok(match rows {
            _ if self.clauses.select.distinct.is_some() => None,
            Some(0) => Some(Expr::null(value.ty)),
            Some(1) => self.place(offset as i64 + 1, &order, None).map(|place| self.at(place, value)),
            _ if offset > 0 => None,
            _ => {
                let Some(place) = self.place(1, &[], None) else { return Ok(None) };
                // The list with the places is there anyway.
                let count = if self.filter.is_some() { self.list(self.items.place(), None).map(lists::length) } else { self.count(None) };
                let Some(count) = count else { return Ok(None) };
                let has_several = Expr::compare(Comparison::Gt, count, long(1));
                Some(types::fails_if(has_several, &Error::SeveralRows.to_string(), self.at(place, value)))
            }
        })
    }

    // ---- Aggregates ----

    /// What these aggregates return for all rows as a single group.
    pub fn aggregates(&self, of: &[ast::Expr], around: Around) -> Result<Option<Vec<Expr>>> {
        let keys = Keys::new(&self.clauses.group_by, vec![], |_| unreachable!("there are no keys"))?;
        let mut group = GroupScope { table: self.clauses.scope(&self.tables, around), keys, aggregates: vec![], known: HashMap::new(), level: None };
        let values = of.iter().map(|aggregate| expression(aggregate, &mut group)).collect::<Result<Vec<Expr>>>()?;
        let mut parts = vec![];
        for aggregate in &group.aggregates {
            let Some(part) = self.part(aggregate, &of[0])? else { return Ok(None) };
            parts.push(part);
        }
        // Each column is one of the parts. What was collected for a list becomes the list itself, which has the numbers after these.
        let (count, is_possible) = (parts.len(), Cell::new(true));
        let as_list = |expr: &Expr| match &expr.kind {
            ExprKind::OfText { function: TextFunction::List(ListFunction { kind: ListKind::OfItems, .. }), value }
                if let ExprKind::Column(number) = value.kind
                    && let Part::Items(list) = &parts[number] =>
            {
                is_possible.set(is_possible.get() && list.ty == expr.ty);
                Some(Expr::column(count + number, list.ty))
            }
            _ => None,
        };
        let values: Vec<Expr> = values.iter().map(|value| value.replaced(&as_list)).collect();
        let is_collected = |column: &Expr| parts.get(column.column_number()).is_some_and(|part| matches!(part, Part::Items(_)));
        if values.iter().flat_map(Expr::columns).any(is_collected) {
            return Ok(None);
        }
        let values = values.iter().map(|value| value.with_columns(&|number| match &parts[number % count] {
            Part::Value(value) | Part::Items(value) => value.clone(),
        })).collect();
        Ok(is_possible.get().then_some(values))
    }

    /// `written` is only for errors, which nobody sees.
    fn part(&self, aggregate: &Aggregate, written: &ast::Expr) -> Result<Option<Part>> {
        /// A sum of decimals with more digits could need more than 64 bits, because a list can have a few hundred million values.
        const MOST_DIGITS: u8 = 9;
        let of_list = |name: &str, list: Option<Expr>| list.map_or(Ok(None), |list| list_functions::aggregate(written, name, list, &[]));
        let of = |name: &str, value: &Expr| of_list(name, self.list(value.clone(), None));
        let distinct = |value: &Expr| self.list(value.clone(), None).map(list_functions::distinct).transpose();
        let fits = |value: &Expr| !matches!(value.ty, Type::Decimal { digits, .. } if digits > MOST_DIGITS);
        let value = match aggregate {
            Aggregate::CountRows => self.count(None),
            // Nobody needs the value itself, so it's fine if it can't be calculated.
            Aggregate::Count(value) if value.is_fallible() => self.count(Some(value.clone().is_present())),
            Aggregate::Count(value) => of("count", value)?,
            Aggregate::Sum(value) if fits(value) => of("sum", value)?,
            Aggregate::Average(value) => of("avg", value)?,
            Aggregate::Min(value) => of("min", value)?,
            Aggregate::Max(value) => of("max", value)?,
            Aggregate::Product(value) => of("product", value)?,
            Aggregate::Spread { of: value, kind: Spread::Variance { of_sample, is_root } } => {
                let name = match (of_sample, is_root) {
                    (true, false) => "var_samp",
                    (false, false) => "var_pop",
                    (true, true) => "stddev_samp",
                    (false, true) => "stddev_pop",
                };
                of(name, value)?
            }
            // These are exact for groups.
            Aggregate::ApproximateCount { of: value, .. } => distinct(value)?.map(lists::length),
            Aggregate::Distinct(of_different) => match &**of_different {
                Aggregate::Count(value) => distinct(value)?.map(lists::length),
                Aggregate::Sum(value) if fits(value) => of_list("sum", distinct(value)?)?,
                Aggregate::Average(value) => of_list("avg", distinct(value)?)?,
                _ => None,
            },
            Aggregate::Best(best) => match &best.order[..] {
                [SortKey { expr, descending, .. }] if *expr == Expr::place() => self.place(if *descending { -1 } else { 1 }, &[], best.when.clone()).map(|place| self.at(place, &best.value)),
                [key, SortKey { expr, descending: false, .. }] if *expr == Expr::place() => self.place(1, std::slice::from_ref(key), best.when.clone()).map(|place| self.at(place, &best.value)),
                _ => None,
            },
            Aggregate::Concat(of) => return self.together(of),
            _ => None,
        };
        Ok(value.filter(|value| value.ty == aggregate.ty()).map(Part::Value))
    }

    /// `array_agg` and `string_agg`.
    fn together(&self, TextOfRows { text, separator, is_distinct, order, .. }: &TextOfRows) -> Result<Option<Part>> {
        let item = |text: &Expr| match &text.kind {
            ExprKind::OfRow { function: RowFunction::List { kind: ListRow::Item, .. }, values } => Some(values[0].clone()),
            _ => None,
        };
        // With a filter, nothing is collected for the other rows, which isn't the same as a null in the list.
        let collected = match &text.kind {
            ExprKind::Case { condition, then, otherwise } if otherwise.kind == ExprKind::Null => item(then).map(|value| (value, Some((**condition).clone()))),
            _ => item(text).map(|value| (value, None)),
        };
        if *is_distinct {
            return Ok(None);
        }
        if let Some((value, when)) = collected {
            return Ok(self.sorted(&value, order, when).map(|list| Part::Items(lists::null_if_empty(list))));
        }
        let Some(list) = self.sorted(text, order, None) else { return Ok(None) };
        let separator = std::str::from_utf8(separator.bytes()).expect("it's a text");
        Ok(Some(Part::Value(list_functions::string_agg(list, separator)?)))
    }
}

#[cfg(test)]
mod tests {
    use crate::{Error, Plan, Schema, Type, parse};

    /// Whether a value is calculated right from the columns of the table, without a join.
    fn is_function(value: &str) -> bool {
        let params = Type::with_fields(vec![("key".into(), Type::Text), ("value".into(), Type::Int64)]);
        let columns = [("a", Type::list(Type::Int32)), ("s", Type::list(Type::Text)), ("p", Type::list(params)), ("d", Type::list(Type::Decimal { digits: 15, scale: 2 })), ("y", Type::Int32)];
        let schema = Schema::unknown(columns.map(|(name, ty)| (name.to_string(), ty)));
        let query = parse(&format!("SELECT {value} FROM t"), |_| Ok::<_, Error>(schema.clone()));
        matches!(query, Ok(query) if matches!(&query.plan, Plan::Project { input, .. } if matches!(**input, Plan::Scan { .. })))
    }

    #[test]
    fn what_becomes_a_function() {
        for value in [
            "ARRAY(SELECT x + 1 FROM unnest(a) AS u (x))",
            "ARRAY(SELECT x FROM unnest(s) AS u (x) WHERE x <> '' ORDER BY length(x) DESC)",
            "(SELECT sum(x * y) FROM unnest(a) AS u (x) WHERE x > 3)",
            "(SELECT avg(x) - min(x) FROM unnest(a) AS u (x) HAVING count(*) > 1)",
            "(SELECT count(DISTINCT x) FROM unnest(s) AS u (x))",
            "(SELECT string_agg(x, ', ' ORDER BY i DESC) FROM unnest(s) WITH ORDINALITY AS u (x, i))",
            "(SELECT array_agg(x) FILTER (WHERE x IS NOT NULL) FROM unnest(a) AS u (x))",
            "(SELECT p.value FROM unnest(p) AS u (p) WHERE p.key = 'page')",
            "(SELECT x FROM unnest(a) AS u (x) ORDER BY x LIMIT 1)",
            "EXISTS (SELECT 1 FROM unnest(s) AS u (x) WHERE x = 'b')",
            "y NOT IN (SELECT x FROM unnest(a) AS u (x))",
            "ARRAY(SELECT (SELECT max(z) FROM unnest(a) AS v (z) WHERE z < x) FROM unnest(a) AS u (x))",
        ] {
            assert!(is_function(value), "{value}");
        }
        for value in [
            "(SELECT median(x) FROM unnest(a) AS u (x))",
            "(SELECT sum(x) FROM unnest(d) AS u (x))",
            "(SELECT count(*) FROM unnest(a) AS u (x), unnest(s) AS v (z))",
            "(SELECT count(*) FROM unnest([1, 2, 3]) AS u (x) WHERE x < y)",
            "(SELECT max(n) FROM (SELECT count(*) AS n FROM unnest(a) AS u (x) GROUP BY x) AS g)",
        ] {
            assert!(!is_function(value), "{value}");
        }
    }
}
