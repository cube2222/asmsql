//! Decides which decimals have [128 bits](crate::large).
//!
//! That's when a query would run next, because all of its inputs are there by then. So it's known exactly how many rows they have, and how large their values are:
//!
//! - **A sum has 128 bits if it can need more than 64,** going by the largest value and the number of rows in the largest table. The same goes for everything that's calculated
//!   from sums.
//! - **It could still need more,** because a join can return more rows than each of its tables has. That's rare. Then the query stops with an error, and runs once more with 128
//!   bits. The same goes for calculations with the values of a table, because statistics often allow numbers that no row has.
//!
//! So nobody pays for what could only happen in theory. In TPC-H with 100 GB, a single sum of Q1 needs it.
//!
//! These decimals have another [type](Type::LargeDecimal), and so has everything that passes them on, also in the queries that read this one. If something is calculated from
//! them that isn't possible yet, nothing changes, and then it's an error if a number doesn't fit.

use super::Planner;
use crate::{Aggregate, Arithmetic, Bounds, Comparison, Exact, Expr, ExprKind, Origin, Plan, RowFunction, Type};
use std::{cell::Cell, collections::{BTreeMap, HashMap}};

/// Columns that have another type than before.
type Changed = BTreeMap<usize, Type>;

/// How far from 0 something can be.
#[derive(Clone, Copy)]
struct Size {
    /// A single value.
    value: u128,
    /// All values together, if none of them is negative. A sum of sums has the same total as a single sum, however many groups there are.
    total: u128,
}

/// Of each column, if that's known.
type Sizes = Vec<Option<Size>>;

/// What didn't fit in 64 bits when a query ran.
#[derive(Clone, Copy, PartialEq, PartialOrd)]
pub enum Overflowed {
    Nothing,
    Sum,
    /// Something else that was calculated, which can also be about a single row.
    Value,
}

/// What has 128 bits.
struct Deciding<'a> {
    /// What's known about the columns of the tables, and how many rows the largest of these has.
    known: &'a [Bounds],
    rows: u128,
    /// What didn't fit already.
    overflowed: Overflowed,
    /// Whether all of them have 128 bits.
    all: bool,
    /// Whether calculations keep their 64 bits, unless they're about something larger.
    only_sums: bool,
    /// Whether anything has more bits than before.
    is_changed: Cell<bool>,
}

impl Planner<'_> {
    /// For a query that would run next. Returns whether some of its decimals have 128 bits now.
    pub(super) fn enlarge_decimals(&mut self, number: usize) -> bool {
        let plan = &self.program.queries[number].plan;
        if !plan.has_long_decimals() {
            return false;
        }
        // A union doesn't know yet what its sides turned out to be.
        let mut exact = plan.clone();
        for (origin, facts) in exact.tables_mut() {
            if let Origin::Union { sides, .. } = origin {
                *facts = facts.of_sides(sides);
            }
        }
        let rows = exact.tables().into_iter().map(|(_, facts)| facts.most_rows).max().unwrap_or(0);
        let known = &exact.bounds_of_tables();
        // If something can't be calculated from the larger values, larger sums alone may still be enough.
        let enlarged = [false, true].into_iter().find_map(|only_sums| {
            let deciding = Deciding { known, rows: rows as u128, overflowed: self.states[number].overflowed, all: self.options.only_large_decimals, only_sums, is_changed: Cell::new(false) };
            plan.enlarged(plan.source().clone(), Changed::new(), Some(&deciding)).map(|enlarged| (enlarged, deciding.is_changed.get()))
        });
        if let Some((_, false)) = enlarged {
            return false;
        }
        let with_readers = |((plan, changed), _)| Some((plan, self.readers_with_types(number, self.outputs_of(number, changed))?));
        let Some((plan, readers)) = enlarged.and_then(with_readers) else {
            self.note(|_| format!("query {number} could need decimals with 128 bits, but that isn't possible yet"));
            return false;
        };
        self.set_plan(number, plan);
        readers.into_iter().for_each(|(number, plan)| self.set_plan(number, plan));
        self.note(|planner| format!("query {number} has decimals with 128 bits: {}", planner.describe(&planner.program.queries[number].plan)));
        true
    }

    /// Whether it's worth it to run a query again after a number didn't fit in 64 bits, because some have 128 bits now.
    pub(super) fn overflowed(&mut self, number: usize, what: Overflowed) -> bool {
        let is_new = what > self.states[number].overflowed;
        if is_new {
            self.states[number].overflowed = what;
        }
        is_new && self.enlarge_decimals(number)
    }

    /// Whoever reads a query has to know which columns of its result have another type than before. Returns their new plans, or `None` if one of them does something with a large
    /// decimal that isn't possible yet.
    fn readers_with_types(&self, number: usize, changed: Changed) -> Option<Vec<(usize, Plan)>> {
        let mut types = HashMap::from([(number, changed)]);
        let mut plans = vec![];
        for reader in self.order().into_iter().filter(|reader| *reader != number) {
            let plan = &self.program.queries[reader].plan;
            if !plan.queries().iter().any(|query| types.get(query).is_some_and(|changed| !changed.is_empty())) {
                continue;
            }
            let (plan, changed) = Some(plan).filter(|_| self.recursion(reader).is_none())?.with_types_of(&types)?;
            types.insert(reader, self.outputs_of(reader, changed));
            plans.push((reader, plan));
        }
        Some(plans)
    }

    /// Before a result from another program takes the place of a query, whose decimals can have 64 bits here, and 128 there. Returns whether that's possible.
    pub(super) fn take_types_of(&mut self, number: usize, part: usize) -> bool {
        let there = &self.results[&part].stored.facts.columns;
        let query = &self.program.queries[number];
        let different = |(column, value): (&usize, &Expr)| (there[*column].ty.is_large() && !value.ty.is_large()).then_some((*column, there[*column].ty));
        let changed: Changed = query.outputs.iter().zip(query.columns()).filter(|(column, _)| self.results[&part].columns.contains(column)).filter_map(different).collect();
        if changed.is_empty() {
            return true;
        }
        let Some(readers) = self.readers_with_types(number, changed) else { return false };
        readers.into_iter().for_each(|(number, plan)| self.set_plan(number, plan));
        true
    }

    /// The same columns by their number in the result of a query, which can also have others.
    fn outputs_of(&self, number: usize, changed: Changed) -> Changed {
        changed.into_iter().map(|(position, ty)| (self.program.queries[number].outputs[position], ty)).collect()
    }
}

/// Only these can need more than 64 bits.
fn is_long(ty: Type) -> bool {
    matches!(ty, Type::Decimal { digits: 19.., .. })
}

impl Plan {
    fn has_long_decimals(&self) -> bool {
        let is_calculated = |expr: &Expr| !expr.find(|part| is_long(part.ty) && matches!(part.kind, ExprKind::Arithmetic { .. })).is_empty();
        let has_sum = |operator: &Plan| matches!(operator, Plan::Aggregate { aggregates, .. } if aggregates.iter().any(|aggregate| small_sum(aggregate).is_some()));
        self.operators().into_iter().any(|operator| has_sum(operator) || operator.own_exprs().into_iter().any(is_calculated))
    }

    /// The same if some columns of other queries have another type than before.
    fn with_types_of(&self, queries: &HashMap<usize, Changed>) -> Option<(Plan, Changed)> {
        let (mut source, mut changed) = (self.source().clone(), Changed::new());
        let columns = self.columns_of_tables();
        for ((origin, facts), columns) in source.tables_mut().into_iter().zip(columns) {
            match origin {
                Origin::Query(query) => {
                    for (column, ty) in queries.get(query).into_iter().flatten() {
                        facts.columns[*column].ty = *ty;
                        facts.columns[*column].bounds = Bounds { nullable: facts.columns[*column].bounds.nullable, ..Bounds::ANY };
                        changed.insert(columns.start + column, *ty);
                    }
                }
                // The sides of a union, for example.
                _ if origin.queries().iter().any(|query| queries.get(query).is_some_and(|changed| !changed.is_empty())) => return None,
                _ => {}
            }
        }
        self.enlarged(source, changed, None)
    }

    /// Puts its operators over this source, some of whose columns have another type than before. If something can need 128 bits, that's changed as well, and all types that depend
    /// on it. Also returns which columns of the result have another type. `None` if something isn't possible with 128 bits yet.
    fn enlarged(&self, source: Plan, mut changed: Changed, deciding: Option<&Deciding>) -> Option<(Plan, Changed)> {
        let mut rows = deciding.map_or(0, |deciding| deciding.rows);
        let sizes = deciding.map(|deciding| deciding.known.iter().map(|bounds| Some(Size::new(bounds.min.unsigned_abs().max(bounds.max.unsigned_abs()), rows))).collect());
        let mut enlarging = Enlarging { changed: &changed, sizes, rows, deciding, is_of_table: true, failed: Cell::new(false) };
        let mut plan = match source {
            Plan::Join { inputs, tree } => {
                let tree = tree.changed(&|input| input, &|expr| enlarging.expression(expr));
                Plan::Join { inputs, tree }
            }
            source => source,
        };
        let mut sizes = enlarging.sizes.take();
        if enlarging.failed.get() {
            return None;
        }
        let mut is_of_table = true;
        for operator in self.operators() {
            let enlarging = Enlarging { changed: &changed, sizes, rows, deciding, is_of_table, failed: Cell::new(false) };
            let size = |expr: &Expr| enlarging.sizes.as_ref().and_then(|sizes| Size::of(expr, sizes, enlarging.rows));
            plan = operator.again(plan, &|expr| enlarging.expression(expr));
            let (mut own, mut times) = (None, 1);
            if let (Plan::Aggregate { input, keys, sets, aggregates }, Plan::Aggregate { keys: old_keys, aggregates: old, .. }) = (&plan, operator) {
                let (mut enlarged, mut own_sizes) = (vec![], old_keys.iter().map(size).chain((!sets.is_empty()).then_some(None)).collect::<Sizes>());
                for (aggregate, old) in aggregates.iter().zip(old) {
                    let of = old.value().and_then(size);
                    let sum = of.map(|of| of.total);
                    own_sizes.push(match old {
                        Aggregate::Min(_) | Aggregate::Max(_) => of,
                        Aggregate::CountRows | Aggregate::Count(_) => Some(Size { value: rows, total: rows }),
                        _ => small_sum(old).and(sum).map(|sum| Size { value: sum, total: sum }),
                    });
                    let is_too_large = small_sum(old).is_some() && deciding.is_some_and(|deciding| deciding.all || deciding.overflowed != Overflowed::Nothing || sum.is_some_and(is_too_large));
                    // A sum of these isn't possible yet, and neither is anything else but the largest one.
                    let is_of_large = aggregate.exprs().iter().any(|expr| expr.ty.is_large());
                    enlarging.failed.set(enlarging.failed.get() || is_of_large && !matches!(aggregate, Aggregate::Min(_) | Aggregate::Max(_) | Aggregate::Count(_)));
                    let is_enlarged = is_too_large && !is_of_large;
                    enlarging.changes(is_enlarged);
                    enlarged.push(if is_enlarged { with_large_sum(aggregate) } else { aggregate.clone() });
                }
                // Each of the sets has all rows once.
                times = sets.len().max(1) as u128;
                own_sizes.iter_mut().flatten().for_each(|size| size.total = size.total.saturating_mul(times));
                plan = Plan::Aggregate { input: input.clone(), keys: keys.clone(), sets: sets.clone(), aggregates: enlarged };
                (own, is_of_table) = (Some(own_sizes), false);
            }
            if let Plan::Window { kept, functions, .. } = operator {
                own = Some(kept.iter().map(size).chain(functions.iter().map(|_| None)).collect());
                let Plan::Window { functions, .. } = &plan else { unreachable!("it's the same operator") };
                enlarging.failed.set(enlarging.failed.get() || functions.iter().any(|function| function.exprs().iter().any(|expr| expr.ty.is_large())));
            }
            if enlarging.failed.get() {
                return None;
            }
            sizes = if operator.has_own_columns() { deciding.map(|_| own.unwrap_or_default()) } else { enlarging.sizes };
            rows = rows.saturating_mul(times);
            if operator.has_own_columns() {
                let different = |(number, (old, new)): (usize, (Type, Type))| (old != new).then_some((number, new));
                changed = operator.own_types().into_iter().zip(plan.own_types()).enumerate().filter_map(different).collect();
            }
        }
        Some((plan, changed))
    }

    /// Of the columns that it makes.
    fn own_types(&self) -> Vec<Type> {
        match self {
            Plan::Aggregate { keys, sets, aggregates, .. } => {
                let missing = (!sets.is_empty()).then(|| crate::plan::type_of_missing_keys(keys.len()));
                keys.iter().map(|key| key.ty).chain(missing).chain(aggregates.iter().map(Aggregate::ty)).collect()
            }
            Plan::Window { kept, functions, .. } => kept.iter().map(|expr| expr.ty).chain(functions.iter().map(|function| function.ty())).collect(),
            Plan::Project { columns, .. } => columns.iter().map(|column| column.ty).collect(),
            _ => unreachable!("the others only have those of their input"),
        }
    }
}

/// What it adds up, if that's a decimal and the sum has 64 bits.
fn small_sum(aggregate: &Aggregate) -> Option<&Expr> {
    match aggregate {
        Aggregate::Sum(value) if matches!(value.ty, Type::Decimal { .. }) => Some(value),
        Aggregate::Distinct(of) => small_sum(of),
        _ => None,
    }
}

fn with_large_sum(aggregate: &Aggregate) -> Aggregate {
    match aggregate {
        Aggregate::Sum(value) => Aggregate::LargeSum(value.clone()),
        Aggregate::Distinct(of) => Aggregate::Distinct(Box::new(with_large_sum(of))),
        _ => unreachable!("it's a sum"),
    }
}

fn is_too_large(size: u128) -> bool {
    size > i64::MAX as u128
}

impl Size {
    /// If there are this many values.
    fn new(value: u64, rows: u128) -> Size {
        Size { value: value as u128, total: (value as u128).saturating_mul(rows) }
    }

    /// Of an expression, given those of the columns and how many rows there are.
    fn of(expr: &Expr, columns: &Sizes, rows: u128) -> Option<Size> {
        let of = |expr: &Expr| Size::of(expr, columns, rows);
        match &expr.kind {
            ExprKind::Column(number) => columns[*number],
            ExprKind::Constant(number) => Some(Size::new(number.unsigned_abs(), rows)),
            ExprKind::Null => Some(Size { value: 0, total: 0 }),
            ExprKind::Cast(value) | ExprKind::Abs(value) => of(value),
            ExprKind::Case { then: left, otherwise: right, .. } | ExprKind::Extreme { left, right, .. } => {
                let (left, right) = (of(left)?, of(right)?);
                Some(Size { value: left.value.max(right.value), total: left.total.saturating_add(right.total) })
            }
            ExprKind::Arithmetic { op: Arithmetic::Add | Arithmetic::Subtract, left, right } => {
                let (left, right) = (of(left)?, of(right)?);
                Some(Size { value: left.value.saturating_add(right.value), total: left.total.saturating_add(right.total) })
            }
            ExprKind::Arithmetic { op: Arithmetic::Multiply, left, right } => {
                let (left, right) = (of(left)?, of(right)?);
                Some(Size { value: left.value.saturating_mul(right.value), total: left.value.saturating_mul(right.total).min(left.total.saturating_mul(right.value)) })
            }
            _ => None,
        }
    }
}

/// Changes the expressions of an operator.
struct Enlarging<'a> {
    changed: &'a Changed,
    sizes: Option<Sizes>,
    rows: u128,
    deciding: Option<&'a Deciding<'a>>,
    /// Whether the columns are those of tables, and not of groups.
    is_of_table: bool,
    failed: Cell<bool>,
}

impl Enlarging<'_> {
    fn changes(&self, is_changed: bool) {
        self.deciding.inspect(|deciding| deciding.is_changed.set(deciding.is_changed.get() || is_changed));
    }

    fn expression(&self, expr: &Expr) -> Expr {
        if let ExprKind::Column(number) = expr.kind {
            return self.changed.get(&number).map_or_else(|| expr.clone(), |ty| Expr::column(number, *ty));
        }
        // A division moves the point as well, so it takes the number without it.
        if let ExprKind::Convert(digits) = &expr.kind
            && let ExprKind::Cast(value) = &digits.kind
            && let value = self.expression(value)
            && value.ty.is_large()
        {
            let float = value.as_text(Type::LargeDecimal { digits: 38, scale: digits.ty.scale() }).large_to_float();
            return if expr.ty == Type::Float64 { float } else { float.convert(expr.ty) };
        }
        let parts: Vec<Expr> = expr.parts().into_iter().map(|part| self.expression(part)).collect();
        let (is_any_large, needs_more) = (parts.iter().any(|part| part.ty.is_large()), self.needs_more(expr));
        if !needs_more && parts.iter().eq(expr.parts()) {
            return expr.clone();
        }
        self.changes(needs_more);
        match (&expr.kind, &parts[..]) {
            (ExprKind::Arithmetic { op: op @ (Arithmetic::Add | Arithmetic::Subtract | Arithmetic::Multiply), .. }, [left, right]) if is_any_large && matches!(expr.ty, Type::Decimal { .. }) || needs_more => {
                return Expr::large_arithmetic(*op, left.clone(), right.clone(), expr.ty.scale());
            }
            _ if !is_any_large => {}
            (ExprKind::IsNull(_) | ExprKind::Not(_) | ExprKind::And(_) | ExprKind::Or(_), _) => {}
            (ExprKind::Compare { op, .. }, [left, right]) => return Expr::compare_large(*op, left.clone(), right.clone()),
            (ExprKind::Convert(_), [value]) => {
                let float = value.clone().large_to_float();
                return if expr.ty == Type::Float64 { float } else { float.convert(expr.ty) };
            }
            // The number stays the same, and always fits.
            (ExprKind::Cast(_), [value]) if let Type::Decimal { digits: digits @ 38, scale } = expr.ty => return value.clone().as_text(Type::LargeDecimal { digits, scale }),
            (ExprKind::OfRow { function: RowFunction::Large(function), .. }, _) => return function.of_larger(parts),
            (ExprKind::Case { .. }, [condition, then, otherwise]) => {
                let ty = Type::LargeDecimal { digits: 38, scale: expr.ty.scale() };
                let [then, otherwise] = [then, otherwise].map(|value| if value.kind == ExprKind::Null { Expr::null(ty) } else { value.clone().enlarged() });
                return Expr::case(condition.clone(), then, otherwise);
            }
            (ExprKind::In { list, .. }, [value]) => {
                let equal = |number: &i64| Expr::compare_large(Comparison::Eq, value.clone(), Expr::constant(*number, expr.parts()[0].ty));
                let never = Expr::case(value.clone().is_null(), Expr::null(Type::Boolean), Expr::constant(0, Type::Boolean));
                return list.iter().map(equal).reduce(Expr::or).unwrap_or(never);
            }
            // What was large before can stay as it is.
            _ => self.failed.set(self.failed.get() || parts.iter().zip(expr.parts()).any(|(part, before)| part.ty.is_large() && !before.ty.is_large())),
        }
        let mut parts = parts.into_iter();
        expr.map_parts(|_| parts.next().expect("there are as many as before"))
    }

    /// Whether a calculation can need more than 64 bits, although all that it's about doesn't.
    fn needs_more(&self, expr: &Expr) -> bool {
        let (Some(deciding), Some(sizes), ExprKind::Arithmetic { op, left, right }) = (self.deciding, &self.sizes, &expr.kind) else { return false };
        if deciding.only_sums || !is_long(expr.ty) || !matches!(op, Arithmetic::Add | Arithmetic::Subtract | Arithmetic::Multiply) {
            return false;
        }
        if self.is_of_table {
            let bounds = |expr: &Expr| expr.bounds(&|number| deciding.known[number]);
            let exact: Exact = op.range(bounds(left), bounds(right));
            return deciding.overflowed == Overflowed::Value && !exact.fits(Bounds::ANY);
        }
        deciding.all || deciding.overflowed != Overflowed::Nothing || Size::of(expr, sizes, self.rows).is_some_and(|size| is_too_large(size.value))
    }
}
