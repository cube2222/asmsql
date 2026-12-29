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
//! These decimals have another [type](Type::LargeDecimal), and so has everything that passes them on, also in the queries that read this one. All other rules and the front end
//! only know the small ones, so whatever can be calculated from these has something here that does the same with large ones:
//!
//! ```text
//! round(sum(x), 1)    (sum(x) + CASE WHEN sum(x) < 0 THEN -5 ELSE 5 END) // 10    the same functions, but of large decimals
//! sum(large)          from_pieces(sum(piece_0(large)), ..., sum(piece_3(large)))    each of these sums fits in 64 bits, also in windows
//! ```
//!
//! If something isn't possible yet, nothing changes, and then it's an error if a number doesn't fit.

use super::Planner;
use crate::{Aggregate, Arithmetic, Bounds, Column, Comparison, Error, Expr, ExprKind, Facts, FrameEnd, Origin, Plan, Query, Result, RowFunction, Side, Type, WindowFunction, WindowValue, large::PIECES, plan::columns_of_keys, unsigned};
use std::{cell::Cell, collections::{BTreeMap, HashMap}};

/// What stands for some columns now: the same ones with another type, or something that's calculated from others.
type Changed = BTreeMap<usize, Expr>;

/// Columns of a table that have another type than before.
type Types = BTreeMap<usize, Type>;

/// How far from 0 something can be. For a `UBIGINT`, that's about the number, and not about what's stored for it.
#[derive(Clone, Copy)]
struct Size {
    /// A single value.
    value: u128,
    /// All values together, if none of them is negative. A sum of sums has the same total as a single sum, however many groups there are.
    total: u128,
    /// Whether it's calculated from the values of a single row. Then that's only what the statistics allow.
    is_of_row: bool,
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
    known: &'a [Column],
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
        let known = &exact.known_columns();
        // If something can't be calculated from the larger values, larger sums alone may still be enough.
        let enlarged = [false, true].into_iter().find_map(|only_sums| {
            let deciding = Deciding { known, rows: rows as u128, overflowed: self.states[number].overflowed, all: self.options.only_large_decimals, only_sums, is_changed: Cell::new(false) };
            let (source, changed) = plan.source_with_types_of(&HashMap::new(), Some(&deciding))?;
            plan.enlarged(source, changed, Some(&deciding)).map(|enlarged| (enlarged, deciding.is_changed.get()))
        });
        if let Some((_, false)) = enlarged {
            return false;
        }
        if !enlarged.is_some_and(|((plan, types), _)| self.set_plan_with_types(number, plan, types)) {
            self.note(|_| format!("query {number} could need decimals with 128 bits, but that isn't possible yet"));
            return false;
        }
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

    /// For a new program, before anything else looks at it: [constants](ExprKind::LargeConstant) and [other values](Expr::as_small) that need 128 bits, and the columns of files
    /// that can need them.
    pub(super) fn enlarge_inputs(&mut self) -> Result<()> {
        for number in self.order() {
            let mut plan = self.program.queries[number].plan.clone();
            let mut exprs = plan.exprs().into_iter().chain(plan.tables().into_iter().flat_map(|(origin, _)| origin.exprs()));
            let mut has_large = exprs.any(|expr| !expr.find(is_large_value).is_empty());
            let mut is_changed = has_large;
            plan.tables_mut().into_iter().for_each(|(origin, facts)| origin.for_each(facts, &mut |origin, facts| {
                if !matches!(origin, Origin::Table(table) if self.sources[*table].has_large_decimals) {
                    return;
                }
                for column in facts.columns.iter_mut().filter(|column| column.ty.can_be_large()) {
                    // That's what the statistics say, or there are none.
                    let is_large = column.bounds.min == i64::MIN || column.bounds.max == i64::MAX;
                    if is_large || self.options.only_large_decimals {
                        column.become_large();
                        (has_large, is_changed) = (has_large || is_large, true);
                    }
                }
            }));
            if !is_changed {
                continue;
            }
            let is_possible = plan.with_types_of(&HashMap::new()).is_some_and(|(plan, types)| self.set_plan_with_types(number, plan, types));
            if !is_possible && has_large {
                return Err(Error::Unsupported("calculating this with a decimal that needs more than 64 bits".into()));
            }
        }
        Ok(())
    }

    /// Changes a query, and all that read it. These have to know which columns of its result have another type than before. Returns whether that's possible: some of them could do
    /// something with a large decimal that isn't possible yet.
    fn set_plan_with_types(&mut self, number: usize, plan: Plan, types: Types) -> bool {
        let Some(readers) = self.readers_with_types(number, types) else { return false };
        self.set_plans([(number, plan)].into_iter().chain(readers).collect())
    }

    /// Whether that's possible for all of them.
    fn set_plans(&mut self, plans: Vec<(usize, Plan)>) -> bool {
        let split: Vec<(usize, Plan, Option<Plan>)> = plans.into_iter().map(|(number, plan)| { let rows = plan.rows_of_window(); (number, plan, rows) }).collect();
        // These only work for a single query.
        let is_single = |number: usize| self.program.queries[number].is_repeated || self.program.queries[number].first_of_each.is_some();
        if split.iter().any(|(number, _, rows)| rows.is_some() && is_single(*number)) {
            return false;
        }
        for (number, plan, rows) in split {
            let Some(rows) = rows else {
                self.set_plan(number, plan);
                continue;
            };
            let names = (0..Query::new(rows.clone(), vec![]).columns().len()).map(|number| number.to_string()).collect();
            let rows = Query::new(rows, names);
            let facts = Facts::unknown(rows.types());
            let rows = self.add(rows);
            // Otherwise, both would run together again.
            self.states[rows].is_separate = true;
            let above: Vec<&Plan> = plan.operators().into_iter().skip_while(|operator| !matches!(operator, Plan::Window { .. })).skip(1).collect();
            self.set_plan(number, Plan::Scan { origin: Origin::Query(rows), facts }.then(&above, &Expr::clone));
        }
        true
    }

    fn readers_with_types(&self, number: usize, types: Types) -> Option<Vec<(usize, Plan)>> {
        // The same columns by their number in the result of a query, which can also have others.
        let outputs = |number: usize, types: Types| -> Types { types.into_iter().map(|(position, ty)| (self.program.queries[number].outputs[position], ty)).collect() };
        let mut changed = HashMap::from([(number, outputs(number, types))]);
        let mut plans = vec![];
        for reader in self.order().into_iter().filter(|reader| *reader != number) {
            let plan = &self.program.queries[reader].plan;
            if !plan.queries().iter().any(|query| changed.get(query).is_some_and(|types| !types.is_empty())) {
                continue;
            }
            let (plan, types) = Some(plan).filter(|_| self.recursion(reader).is_none())?.with_types_of(&changed)?;
            changed.insert(reader, outputs(reader, types));
            plans.push((reader, plan));
        }
        Some(plans)
    }

    /// Before a result from another program takes the place of a query, whose decimals can have 64 bits here, and 128 there. Returns whether that's possible.
    pub(super) fn take_types_of(&mut self, number: usize, part: usize) -> bool {
        let (there, columns) = (&self.results[&part].stored.facts.columns, &self.results[&part].columns);
        let query = &self.program.queries[number];
        let different = |(position, (column, value)): (usize, (&usize, &Expr))| {
            let is_different = columns.contains(column) && there[*column].ty.is_large() && !value.ty.is_large();
            is_different.then(|| (position, there[*column].ty))
        };
        let types: Types = query.outputs.iter().zip(query.columns()).enumerate().filter_map(different).collect();
        if types.is_empty() {
            return true;
        }
        self.readers_with_types(number, types).is_some_and(|readers| self.set_plans(readers))
    }
}

impl Origin {
    /// Takes over the types of the queries that it reads. With `deciding`, what's calculated in it can also turn out to need 128 bits. Returns which columns have another type than
    /// before, or `None` if something in it isn't possible with large decimals yet.
    fn take_types_of(&mut self, facts: &mut Facts, queries: &HashMap<usize, Types>, deciding: Option<&Deciding>) -> Option<Types> {
        let types = match self {
            Origin::Query(query) => queries.get(query).cloned().unwrap_or_default(),
            Origin::Union { sides, .. } => {
                sides.iter_mut().try_for_each(|side| side.take_types_of(queries, &mut [], deciding))?;
                // If one of the sides has a large one, all of them do.
                let mut types = Types::new();
                for (number, column) in facts.columns.iter().enumerate() {
                    if sides.iter().any(|side| side.columns[number].ty.is_large()) {
                        sides.iter_mut().for_each(|side| side.columns[number] = side.columns[number].clone().enlarged());
                        types.extend((!column.ty.is_large()).then_some((number, Type::LargeDecimal { digits: 38, scale: column.ty.scale() })));
                    }
                }
                types
            }
            Origin::Unnested(of) => {
                of.side.take_types_of(queries, &mut of.lists, deciding)?;
                let own = of.side.columns.iter().zip(&facts.columns).enumerate();
                own.filter(|(_, (column, before))| column.ty.is_large() && !before.ty.is_large()).map(|(number, (column, _))| (number, column.ty)).collect()
            }
            // These are known from the start.
            Origin::Table(_) => facts.columns.iter().enumerate().filter(|(_, column)| column.ty.is_large()).map(|(number, column)| (number, column.ty)).collect(),
            _ if self.queries().iter().any(|query| queries.get(query).is_some_and(|types| !types.is_empty())) => return None,
            _ => Types::new(),
        };
        for (column, ty) in &types {
            let column = &mut facts.columns[*column];
            (column.ty, column.bounds) = (*ty, Bounds { nullable: column.bounds.nullable, ..Bounds::ANY });
        }
        Some(types)
    }
}

impl Column {
    fn become_large(&mut self) {
        self.ty = Type::LargeDecimal { digits: 38, scale: self.ty.scale() };
        self.bounds = Bounds { nullable: self.bounds.nullable, ..Bounds::ANY };
    }
}

impl Side {
    /// `others` are about the same table.
    fn take_types_of(&mut self, queries: &HashMap<usize, Types>, others: &mut [Expr], deciding: Option<&Deciding>) -> Option<()> {
        let changed = columns_with(self.origin.take_types_of(&mut self.facts, queries, deciding)?, 0);
        let rows = self.facts.most_rows as u128;
        let sizes = self.facts.columns.iter().map(|column| Some(Size::within(column.bounds, column.ty, rows))).collect();
        let enlarging = Enlarging { sizes, rows, deciding, ..Enlarging::new(&changed) };
        self.columns.iter_mut().chain(&mut self.filter).chain(others).for_each(|expr| *expr = enlarging.expression(expr));
        (!enlarging.failed.get()).then_some(())
    }
}

/// The columns themselves with these types, where the first one has this number.
fn columns_with(types: Types, first: usize) -> Changed {
    types.into_iter().map(|(column, ty)| (first + column, Expr::column(first + column, ty))).collect()
}

impl Plan {
    /// After window functions, nothing can be made anymore, such as functions of large decimals. If something above them needs that, these are their rows, so that the rest can read
    /// them like any table.
    fn rows_of_window(&self) -> Option<Plan> {
        let operators = self.operators();
        let at = operators.iter().position(|operator| matches!(operator, Plan::Window { .. }))?;
        if !operators[at + 1..].iter().flat_map(|operator| operator.own_exprs()).any(|expr| expr.needs_table()) {
            return None;
        }
        let columns = operators[at].own_types().into_iter().enumerate().map(|(number, ty)| Expr::column(number, ty)).collect();
        Some(Plan::Project { input: Box::new(self.source().clone().then(&operators[..=at], &Expr::clone)), columns })
    }

    fn has_long_decimals(&self) -> bool {
        let is_calculated = |expr: &Expr| !expr.find(can_overflow).is_empty();
        let is_sum = |aggregate: &Aggregate| small_sum(aggregate).is_some() || aggregate.pieces().is_some();
        let has_sum = |operator: &Plan| match operator {
            Plan::Aggregate { aggregates, .. } => aggregates.iter().any(is_sum),
            Plan::Window { functions, .. } => functions.iter().any(|function| matches!(&function.value, WindowValue::Aggregate(aggregate, _) if is_sum(aggregate))),
            _ => false,
        };
        let mut in_tables = self.tables().into_iter().flat_map(|(origin, _)| origin.exprs());
        self.operators().into_iter().any(has_sum) || self.exprs().into_iter().any(is_calculated) || in_tables.any(is_calculated)
    }

    /// The same if some columns of other queries have another type than before.
    fn with_types_of(&self, queries: &HashMap<usize, Types>) -> Option<(Plan, Types)> {
        let (source, changed) = self.source_with_types_of(queries, None)?;
        self.enlarged(source, changed, None)
    }

    /// Only its tables, and what stands for their columns now.
    fn source_with_types_of(&self, queries: &HashMap<usize, Types>, deciding: Option<&Deciding>) -> Option<(Plan, Changed)> {
        let (mut source, mut changed) = (self.source().clone(), Changed::new());
        for ((origin, facts), columns) in source.tables_mut().into_iter().zip(self.columns_of_tables()) {
            changed.extend(columns_with(origin.take_types_of(facts, queries, deciding)?, columns.start));
        }
        Some((source, changed))
    }

    /// Puts its operators over this source, some of whose columns are something else now. If something can need 128 bits, that's changed as well, and all types that depend on it.
    /// Also returns which columns of the result have another type. `None` if something isn't possible with 128 bits yet.
    fn enlarged(&self, source: Plan, mut changed: Changed, deciding: Option<&Deciding>) -> Option<(Plan, Types)> {
        let mut rows = deciding.map_or(0, |deciding| deciding.rows);
        let mut sizes: Sizes = deciding.map_or(vec![], |deciding| deciding.known.iter().map(|column| Some(Size::within(column.bounds, column.ty, rows))).collect());
        let mut plan = match source {
            Plan::Join { inputs, tree } => {
                let enlarging = Enlarging { sizes, rows, deciding, ..Enlarging::new(&changed) };
                let tree = tree.changed(&|input| input, &|expr| enlarging.expression(expr));
                if enlarging.failed.get() {
                    return None;
                }
                sizes = enlarging.sizes;
                Plan::Join { inputs, tree }
            }
            source => source,
        };
        for operator in self.operators() {
            let enlarging = Enlarging { sizes, rows, deciding, ..Enlarging::new(&changed) };
            plan = operator.again(plan, &|expr| enlarging.expression(expr));
            let (mut own, mut split, mut times) = (vec![], Changed::new(), 1);
            match (&mut plan, operator) {
                (Plan::Aggregate { keys, sets, aggregates, .. }, Plan::Aggregate { keys: old_keys, aggregates: old, .. }) => {
                    own = old_keys.iter().map(|key| enlarging.size(key)).chain((!sets.is_empty()).then_some(None)).chain(old.iter().map(|aggregate| enlarging.size_of(aggregate))).collect();
                    // Each of the sets has all rows once.
                    times = sets.len().max(1) as u128;
                    own.iter_mut().flatten().for_each(|size| size.total = size.total.saturating_mul(times));
                    aggregates.iter_mut().zip(old).for_each(|(aggregate, old)| enlarging.enlarge_sum(aggregate, old));
                    split = split_sums(aggregates, columns_of_keys(keys, sets), &|aggregate| Some(aggregate.clone()), &|_, aggregate| aggregate);
                }
                (Plan::Window { kept, functions, .. }, Plan::Window { kept: old_kept, functions: old, .. }) => {
                    own = old_kept.iter().map(|column| enlarging.size(column)).chain(old.iter().map(|function| enlarging.size_of_window(function))).collect();
                    functions.iter_mut().zip(old).for_each(|(function, old)| enlarging.enlarge_window(function, old));
                    let aggregate = |function: &WindowFunction| if let WindowValue::Aggregate(aggregate, _) = &function.value { Some(aggregate.clone()) } else { None };
                    let with = |function: &WindowFunction, aggregate: Aggregate| {
                        let WindowValue::Aggregate(_, frame) = &function.value else { unreachable!("it's an aggregate") };
                        WindowFunction { value: WindowValue::Aggregate(aggregate, frame.clone()), ..function.clone() }
                    };
                    split = split_sums(functions, kept.len(), &|function| aggregate(function), &with);
                }
                _ => {}
            }
            if enlarging.failed.get() {
                return None;
            }
            rows = rows.saturating_mul(times);
            sizes = if operator.has_own_columns() { own } else { enlarging.sizes };
            if operator.has_own_columns() {
                changed = columns_with(operator.types_that_differ(&plan), 0);
                changed.extend(split);
            }
        }
        let types = self.types_that_differ(&plan);
        Some((plan, types))
    }

    /// Of the columns that both of them make. The other one can have more of them at the end.
    fn types_that_differ(&self, other: &Plan) -> Types {
        let different = |(number, (old, new)): (usize, (Type, Type))| (old != new).then_some((number, new));
        self.own_types().into_iter().zip(other.own_types()).enumerate().filter_map(different).collect()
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

// ---- Aggregates ----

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

impl Aggregate {
    /// If it's the sum or the average of large values: the sums of all [pieces](Expr::pieces), and for an average, also how many values there are.
    fn pieces(&self) -> Option<Vec<Aggregate>> {
        let (value, count) = match self {
            Aggregate::Sum(value) | Aggregate::LargeSum(value) => (value, None),
            Aggregate::Average(value) => (value, Some(Aggregate::Count(value.clone()))),
            Aggregate::Distinct(of) => return Some(of.pieces()?.into_iter().map(|piece| Aggregate::Distinct(Box::new(piece))).collect()),
            _ => return None,
        };
        value.ty.is_large().then(|| value.pieces().map(Aggregate::Sum).into_iter().chain(count).collect())
    }

    /// Its value, given these.
    fn of_pieces(&self, columns: Vec<Expr>) -> Expr {
        let scale = self.value().expect("it adds up something").ty.scale();
        let count = columns.get(PIECES as usize).cloned();
        let sum = Expr::of_pieces(columns.into_iter().take(PIECES as usize).collect::<Vec<_>>().try_into().expect("there's one for each piece"), scale);
        match count {
            Some(count) => Expr::float_arithmetic(Arithmetic::Divide, sum.large_to_float(), count.convert(Type::Float64)),
            None => sum,
        }
    }
}

/// Puts the sums of pieces in place of all sums of large values, whose columns start with this number. The first piece takes the place of the sum, and all others come after the
/// columns that are there already. Returns what the value of each sum is now.
fn split_sums<T: PartialEq>(all: &mut Vec<T>, first: usize, aggregate: &dyn Fn(&T) -> Option<Aggregate>, with: &dyn Fn(&T, Aggregate) -> T) -> Changed {
    let (mut changed, count) = (Changed::new(), all.len());
    for number in 0..count {
        let Some(of) = aggregate(&all[number]) else { continue };
        let Some(pieces) = of.pieces() else { continue };
        let mut pieces = pieces.into_iter().map(|piece| (piece.ty(), with(&all[number], piece))).collect::<Vec<_>>().into_iter();
        let (ty, in_place) = pieces.next().expect("there are several");
        let mut columns = vec![Expr::column(first + number, ty)];
        for (ty, piece) in pieces {
            let position = all.iter().skip(count).position(|other| *other == piece).map_or(all.len(), |position| count + position);
            if position == all.len() {
                all.push(piece);
            }
            columns.push(Expr::column(first + position, ty));
        }
        all[number] = in_place;
        changed.insert(first + number, of.of_pieces(columns));
    }
    changed
}

// ---- Sizes ----

fn is_too_large(size: u128) -> bool {
    size > i64::MAX as u128
}

impl Size {
    /// Of a value in each of so many rows.
    fn of_row(value: u64, rows: u128) -> Size {
        Size { value: value as u128, total: (value as u128).saturating_mul(rows), is_of_row: true }
    }

    /// The same if it's within these bounds.
    fn within(Bounds { min, max, .. }: Bounds, ty: Type, rows: u128) -> Size {
        Size::of_row(if ty == Type::UInt64 { unsigned(max) } else { min.unsigned_abs().max(max.unsigned_abs()) }, rows)
    }

    /// If each of so many rows can have the same value.
    fn repeated(value: u128, rows: u128) -> Size {
        Size { value, total: value.saturating_mul(rows), is_of_row: false }
    }

    /// Of an expression, given those of the columns and how many rows there are.
    fn of(expr: &Expr, columns: &Sizes, rows: u128) -> Option<Size> {
        let of = |expr: &Expr| Size::of(expr, columns, rows);
        match &expr.kind {
            ExprKind::Column(number) => columns.get(*number).copied().flatten(),
            ExprKind::Constant(number) => Some(Size::within(Bounds::constant(*number), expr.ty, rows)),
            ExprKind::Null => Some(Size::of_row(0, rows)),
            // What's stored for a `UBIGINT` is 2^63 smaller. These two only go from one to the other.
            ExprKind::Arithmetic { op: Arithmetic::Subtract, left, right } if right.kind == ExprKind::Constant(i64::MIN) && let ExprKind::Cast(value) = &left.kind && value.ty == Type::UInt64 => of(value),
            ExprKind::Arithmetic { op: Arithmetic::Add, left, right } if right.kind == ExprKind::Constant(i64::MIN) && expr.ty == Type::UInt64 => of(left),
            ExprKind::Cast(value) if (value.ty == Type::UInt64) != (expr.ty == Type::UInt64) => Some(Size::within(Bounds::ANY, expr.ty, rows)),
            ExprKind::Cast(value) | ExprKind::Abs(value) => of(value),
            ExprKind::Case { then: left, otherwise: right, .. } | ExprKind::Extreme { left, right, .. } => {
                let (left, right) = (of(left)?, of(right)?);
                Some(Size { value: left.value.max(right.value), total: left.total.saturating_add(right.total), is_of_row: left.is_of_row && right.is_of_row })
            }
            ExprKind::Arithmetic { op: Arithmetic::Add | Arithmetic::Subtract, left, right } => {
                let (left, right) = (of(left)?, of(right)?);
                Some(Size { value: left.value.saturating_add(right.value), total: left.total.saturating_add(right.total), is_of_row: left.is_of_row && right.is_of_row })
            }
            ExprKind::Arithmetic { op: Arithmetic::Multiply, left, right } => {
                let (left, right) = (of(left)?, of(right)?);
                let total = left.value.saturating_mul(right.total).min(left.total.saturating_mul(right.value));
                Some(Size { value: left.value.saturating_mul(right.value), total, is_of_row: left.is_of_row && right.is_of_row })
            }
            // Never further away than the left side.
            ExprKind::Arithmetic { op: Arithmetic::Divide | Arithmetic::Remainder, left, .. } => of(left),
            _ => None,
        }
    }
}

// ---- Expressions ----

/// Whether it's a calculation with decimals that can need more than 64 bits. Before a division, the front end takes away their points, so the result can be a whole number.
fn can_overflow(expr: &Expr) -> bool {
    match &expr.kind {
        ExprKind::Arithmetic { op: Arithmetic::Add | Arithmetic::Subtract | Arithmetic::Multiply, left, right } => {
            expr.ty.can_be_large() || expr.ty == Type::Int64 && (left.ty.can_be_large() || right.ty.can_be_large())
        }
        // From a text or a float.
        ExprKind::Parsed { value, .. } => expr.ty.can_be_large() && value.unparsed().is_some(),
        ExprKind::Convert(value) => expr.ty.can_be_large() && value.ty.is_float(),
        _ => false,
    }
}

/// What [`Planner::enlarge_inputs`] looks for.
fn is_large_value(expr: &Expr) -> bool {
    matches!(expr.kind, ExprKind::LargeConstant(_)) || !expr.ty.is_large() && matches!(&expr.kind, ExprKind::Cast(value) if value.ty.is_large())
}

/// Changes the expressions of an operator.
struct Enlarging<'a> {
    changed: &'a Changed,
    sizes: Sizes,
    rows: u128,
    /// If it isn't there, only what's about something large becomes large itself.
    deciding: Option<&'a Deciding<'a>>,
    failed: Cell<bool>,
}

impl<'a> Enlarging<'a> {
    fn new(changed: &'a Changed) -> Self {
        Enlarging { changed, sizes: vec![], rows: 0, deciding: None, failed: Cell::new(false) }
    }

    fn size(&self, expr: &Expr) -> Option<Size> {
        Size::of(expr, &self.sizes, self.rows)
    }

    /// Of an aggregate as it was before.
    fn size_of(&self, aggregate: &Aggregate) -> Option<Size> {
        let of = aggregate.value().and_then(|value| self.size(value));
        // Different values are at most as many.
        match if let Aggregate::Distinct(of) = aggregate { of } else { aggregate } {
            Aggregate::Min(_) | Aggregate::Max(_) => of,
            Aggregate::CountRows | Aggregate::Count(_) => Some(Size { value: self.rows, total: self.rows, is_of_row: false }),
            _ => small_sum(aggregate).and(of).map(|of| Size { value: of.total, total: of.total, is_of_row: false }),
        }
    }

    /// The same for a window function, where each row can have the value of a whole partition.
    fn size_of_window(&self, function: &WindowFunction) -> Option<Size> {
        match &function.value {
            WindowValue::Aggregate(aggregate, _) => self.size_of(aggregate).map(|size| Size { is_of_row: size.is_of_row, ..Size::repeated(size.value, self.rows) }),
            WindowValue::Of { value, .. } => self.size(value).map(|size| Size { is_of_row: size.is_of_row, ..Size::repeated(size.value, self.rows) }),
            WindowValue::Before { .. } | WindowValue::PercentRank | WindowValue::CumeDist => None,
            _ => Some(Size::repeated(self.rows, self.rows)),
        }
    }

    fn changes(&self, is_changed: bool) {
        self.deciding.inspect(|deciding| deciding.is_changed.set(deciding.is_changed.get() || is_changed));
    }

    fn fails(&self, is_impossible: bool) {
        self.failed.set(self.failed.get() || is_impossible);
    }

    /// Gives a sum 128 bits if it can need more than 64. The old one is the same before anything in it has changed.
    fn enlarge_sum(&self, aggregate: &mut Aggregate, old: &Aggregate) {
        if let Aggregate::Spread { of, .. } = aggregate && of.ty.is_large() {
            *of = of.clone().large_to_float();
        }
        if aggregate.exprs().iter().any(|expr| expr.ty.is_large()) {
            self.changes(aggregate.pieces().is_some());
            // The others work with any text.
            let is_possible = |aggregate: &Aggregate| matches!(aggregate, Aggregate::Min(_) | Aggregate::Max(_) | Aggregate::Count(_) | Aggregate::ApproximateCount { .. } | Aggregate::Best(_)) || aggregate.pieces().is_some();
            self.fails(!match aggregate {
                Aggregate::Distinct(of) => matches!(**of, Aggregate::Count(_)) || of.pieces().is_some(),
                aggregate => is_possible(aggregate),
            });
            return;
        }
        let is_too_large = || self.size_of(old).is_some_and(|sum| is_too_large(sum.value));
        if small_sum(aggregate).is_some() && self.deciding.is_some_and(|deciding| deciding.all || deciding.overflowed != Overflowed::Nothing || is_too_large()) {
            self.changes(true);
            *aggregate = with_large_sum(aggregate);
        }
    }

    fn enlarge_window(&self, function: &mut WindowFunction, old: &WindowFunction) {
        let has_large_limit = |end: &FrameEnd| matches!(end, FrameEnd::Limit(limit) if limit.key.ty.is_large() || limit.limit.ty.is_large());
        match (&mut function.value, &old.value) {
            (WindowValue::Aggregate(aggregate, frame), WindowValue::Aggregate(old, _)) => {
                self.fails([&frame.start, &frame.end].into_iter().any(has_large_limit));
                self.enlarge_sum(aggregate, old);
            }
            (WindowValue::Of { frame, .. }, _) => self.fails([&frame.start, &frame.end].into_iter().any(has_large_limit)),
            (WindowValue::Before { value, otherwise, .. }, _) if value.ty.is_large() || otherwise.ty.is_large() => {
                (*value, *otherwise) = (value.clone().enlarged(), otherwise.clone().enlarged());
            }
            _ => {}
        }
    }

    /// The same expression with large decimals where they're needed. If it's a decimal, it can become a large one, and otherwise, it keeps its type.
    fn expression(&self, expr: &Expr) -> Expr {
        let value = self.number(expr);
        if value.ty.is_large() && !expr.ty.is_large() && !expr.ty.can_be_large() { value.large_cast(expr.ty) } else { value }
    }

    /// The same as a part of a calculation. There, a whole number can become a large decimal without digits after the point, because the front end uses some in between.
    fn number(&self, expr: &Expr) -> Expr {
        match &expr.kind {
            ExprKind::Column(number) => return self.changed.get(number).cloned().unwrap_or_else(|| expr.clone()),
            ExprKind::LargeConstant(number) => return Expr::of_large_constant(*number, expr.ty.scale()),
            ExprKind::Cast(value) if is_large_value(expr) => return self.number(value),
            _ => {}
        }
        let is_calculated = matches!(
            expr.kind,
            ExprKind::Arithmetic { .. } | ExprKind::Abs(_) | ExprKind::Cast(_) | ExprKind::Convert(_) | ExprKind::Compare { .. } | ExprKind::Case { .. } | ExprKind::Extreme { .. } | ExprKind::In { .. } | ExprKind::IsNull(_)
        );
        let before = expr.parts();
        let parts: Vec<Expr> = before.iter().map(|part| if is_calculated { self.number(part) } else { self.expression(part) }).collect();
        let needs_more = self.needs_more(expr);
        if !needs_more && parts.iter().eq(before.iter().copied()) {
            return expr.clone();
        }
        self.changes(needs_more);
        match &expr.kind {
            // The kernels for small ones say which text can't be converted, and they're faster. So that's only for a second try.
            ExprKind::Parsed { value, .. } if needs_more && let Some(text) = value.unparsed() => return Expr::text_to_large(text.clone(), expr.ty, false),
            ExprKind::Convert(_) if needs_more => return Expr::float_to_large(parts[0].clone().convert_to_double(), expr.ty, false),
            _ if let Some((value, divisor)) = expr.as_rounded() => {
                let value = self.number(value);
                if value.ty.is_large() {
                    return value.large_rounded(divisor, expr.ty.scale());
                }
            }
            _ => {}
        }
        let is_new = |part: &Expr, before: &Expr| part.ty.is_large() && !before.ty.is_large();
        let has_new = parts.iter().zip(&before).any(|(part, before)| is_new(part, before));
        let is_number = matches!(expr.ty, Type::Int32 | Type::Int64 | Type::Decimal { .. });
        match (&expr.kind, &parts[..]) {
            (ExprKind::Arithmetic { op, .. }, [left, right]) if has_new && is_number || needs_more => {
                let result = Expr::large_arithmetic(*op, left.clone(), right.clone(), expr.ty.scale());
                // This can be a part of a cast.
                return if matches!(expr.ty, Type::Decimal { digits: 19..38, .. }) { result.large_cast(expr.ty) } else { result };
            }
            _ if !has_new => {}
            (ExprKind::IsNull(_), _) => {}
            (ExprKind::Abs(_), [value]) => return value.clone().large_abs(),
            // Whole numbers with 64 bits don't have to fit in between.
            (ExprKind::Cast(_), [value]) if expr.ty == Type::Int64 => return value.clone().as_text(Type::LargeDecimal { digits: 38, scale: 0 }),
            (ExprKind::Cast(_), [value]) if is_number => return value.clone().large_cast(expr.ty),
            (ExprKind::Convert(_), [value]) if expr.ty.is_float() => {
                let float = value.clone().large_to_float();
                return if expr.ty == Type::Float64 { float } else { float.convert(expr.ty) };
            }
            (ExprKind::Compare { op, .. }, [left, right]) => return Expr::compare_large(*op, left.clone(), right.clone()),
            (ExprKind::In { list, .. }, [value]) => {
                let equal = |number: &i64| Expr::compare_large(Comparison::Eq, value.clone(), Expr::constant(*number, before[0].ty));
                let never = Expr::case(value.clone().is_null(), Expr::null(Type::Boolean), Expr::constant(0, Type::Boolean));
                return list.iter().map(equal).reduce(Expr::or).unwrap_or(never);
            }
            (ExprKind::Case { .. }, [condition, then, otherwise]) => return Expr::case(condition.clone(), then.clone().enlarged(), otherwise.clone().enlarged()),
            (ExprKind::Extreme { largest, .. }, [left, right]) => return Expr::extreme(*largest, left.clone().enlarged(), right.clone().enlarged()),
            (ExprKind::Parsed { .. }, [value, error]) => return Expr { ty: value.ty, kind: ExprKind::Parsed { value: Box::new(value.clone()), error: Box::new(error.clone()) } },
            (ExprKind::Concat(_), _) => return Expr::concat(parts.into_iter().map(|part| if part.ty.is_large() { part.large_to_text() } else { part }).collect()),
            (ExprKind::OfRow { function: RowFunction::Large(function), .. }, _) => {
                let value = function.of_larger(parts);
                // To find out whether there's a result, it's read as a text.
                return if expr.ty == Type::Text { value.as_text(expr.ty) } else { value };
            }
            // What was large before can stay as it is.
            _ => self.fails(true),
        }
        let mut parts = parts.into_iter();
        expr.map_parts(|_| parts.next().expect("there are as many as before"))
    }

    /// Whether a calculation can need more than 64 bits, although all that it's about doesn't.
    fn needs_more(&self, expr: &Expr) -> bool {
        let Some(deciding) = self.deciding.filter(|deciding| !deciding.only_sums) else { return false };
        if !can_overflow(expr) {
            return false;
        }
        match self.size(expr) {
            Some(size) if size.is_of_row => deciding.overflowed == Overflowed::Value && is_too_large(size.value),
            size => deciding.all || deciding.overflowed != Overflowed::Nothing || size.is_some_and(|size| is_too_large(size.value)),
        }
    }
}
