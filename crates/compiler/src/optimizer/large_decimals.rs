//! Decides which decimals have [128 bits](crate::large).
//!
//! That's when a query would run next, because all of its inputs are there by then. So it's known how many rows they have at most, and how large their values can be:
//!
//! - **A sum has 128 bits unless it's proven that 64 are enough,** going by the largest value and the number of rows. The same goes for everything that's calculated from sums, and from
//!   the values of a row. If nothing is known about a column, its type is a limit as well: 900 million values with 10 digits always fit.
//! - **A join only knows how many rows it can return once all other tables are stored:** those of the last table, times the most matches that a key has in each of them. If more would
//!   be possible in theory, there are two [plans](LargePlan), and it chooses one of them before its last step.
//!
//! So nothing has to run a second time because a number didn't fit, and hardly anybody pays for what can only happen in theory. In TPC-H with 100 GB, a single sum of Q1 needs 128 bits.
//!
//! These decimals have another [type](Type::LargeDecimal), and so has everything that passes them on, also in the queries that read this one. All other rules and the front end
//! only know the small ones, so whatever can be calculated from these has something here that does the same with large ones:
//!
//! ```text
//! round(sum(x), 1)    (sum(x) + CASE WHEN sum(x) < 0 THEN -5 ELSE 5 END) // 10    the same functions, but of large decimals
//! sum(large)          from_pieces(sum(piece_0(large)), ..., sum(piece_3(large)))    each of these sums fits in 64 bits, also in windows
//! sum(a * b)          sum(a * (b >> 20)) * 2^20 + sum(a * (b & (2^20 - 1)))         no value needs more than 64 bits, only the sums do. With many digits, there are three
//! ```
//!
//! If something isn't possible yet, nothing changes, and then it's an error if a number doesn't fit.

use super::{Planner, Then, group_first::average};
use crate::{Aggregate, Arithmetic, Bounds, Column, ColumnType, Comparison, Error, Expr, ExprKind, Facts, FrameEnd, Origin, Plan, Query, Result, RowFunction, Side, Type, WindowFunction, WindowValue, large::PIECES, plan::{MOST_PARTS, columns_of_keys, if_not_true, if_true}, unsigned, facts_of_sides};
use std::{cell::{Cell, RefCell}, collections::{BTreeMap, HashMap}};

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
    /// Whether it's calculated from the values of a single row. Then the number of rows makes no difference.
    is_of_row: bool,
}

/// The sizes of all columns after a part of a plan, and how many rows there can be. Nothing's in here if it isn't up to that what has 128 bits.
#[derive(Clone, Default)]
struct Sizes {
    columns: Vec<Size>,
    rows: u128,
}

/// What has 128 bits.
struct Deciding<'a> {
    /// What's known about the columns of the tables, and how many rows there can be after joining them.
    known: &'a [Column],
    rows: u128,
    /// Whether all of them have 128 bits.
    all: bool,
    /// Whether calculations keep their 64 bits, unless they're about something larger.
    only_sums: bool,
    /// Whether anything has more bits than before, and whether that's something about the values of a row.
    is_changed: Cell<bool>,
    changes_rows: Cell<bool>,
}

/// What becomes of a plan if there can be this many rows.
struct Enlarged {
    plan: Plan,
    types: Types,
    is_changed: bool,
    changes_rows: bool,
}

/// How a query with joins runs if 64 bits aren't enough for its sums, which only the joins find out.
#[derive(Clone, Debug)]
pub struct LargePlan {
    pub plan: Plan,
    /// The names and types of its columns, see [`Then::Return`], and the types in [`Then::Store`].
    pub result: Vec<(String, Type)>,
    pub types: Vec<Type>,
}

/// The same together with the others that read its result, for its new types.
#[derive(Clone)]
pub(super) struct Large {
    pub(super) query: LargePlan,
    readers: Vec<(usize, Plan)>,
}

impl Planner<'_> {
    /// For a query that would run next. Returns whether some of its decimals have 128 bits now.
    pub(super) fn enlarge_decimals(&mut self, number: usize) -> bool {
        self.states[number].large = None;
        let plan = &self.program.queries[number].plan;
        if !plan.has_long_decimals() {
            return false;
        }
        let (is_join, all) = (matches!(plan.source(), Plan::Join { .. }), self.options.only_large_decimals);
        let rows = plan.tables().into_iter().map(|(origin, facts)| if let Origin::Union { sides, .. } = origin { facts_of_sides(facts, sides).most_rows } else { facts.most_rows });
        let rows = rows.fold(1u128, |all, rows| all.saturating_mul(rows as u128));
        if !all && !plan.may_need_large(rows) {
            return false;
        }
        let mut enlarged = plan.enlarged_for(rows, all);
        if let Some(Enlarged { is_changed: false, .. }) = enlarged {
            return false;
        }
        if is_join && !all && let Some(large) = &enlarged {
            if !large.changes_rows && let Some(large) = self.large_plan(number, large) {
                self.states[number].large = Some(large);
                return false;
            }
            // Conditions of the joins can be about these, so that can't wait.
            enlarged = plan.enlarged_for(1, all).filter(|few| few.is_changed).or(enlarged);
        }
        if !enlarged.is_some_and(|Enlarged { plan, types, .. }| self.set_plan_with_types(number, plan, types)) {
            self.note(|_| format!("query {number} could need decimals with 128 bits, but that isn't possible yet"));
            return false;
        }
        self.note(|planner| format!("query {number} has decimals with 128 bits: {}", planner.describe(&planner.program.queries[number].plan)));
        true
    }

    /// If it can run in either way.
    fn large_plan(&self, number: usize, Enlarged { plan, types, .. }: &Enlarged) -> Option<Large> {
        let readers = self.readers_with_types(number, types.clone())?;
        if plan.rows_of_window().is_some() || !self.are_possible(&readers) {
            return None;
        }
        let query = Query { plan: plan.clone(), ..self.program.queries[number].clone() };
        let types = query.all_columns().iter().map(|column| column.ty).collect();
        Some(Large { query: LargePlan { result: query.result(), types, plan: query.plan }, readers })
    }

    /// Has to be told if a part has run with its [large plan](Part::large), before anything else about it. Returns what happens with its rows then.
    pub fn has_large_decimals(&mut self, part: usize, then: &Then) -> Then {
        let of = &self.running[&part].of;
        let query = self.query_of(of).expect("the program hasn't changed");
        let Large { query: LargePlan { plan, result, .. }, readers } = self.states[query].large.take().expect("it had one");
        self.set_plan(query, plan);
        assert!(self.set_plans(readers), "it was possible before");
        match then {
            Then::Return(_) => Then::Return(result),
            Then::Constant(wanted, _) => Then::Constant(*wanted, result[0].1),
            Then::Store { unless, adds_to, grows, .. } => {
                let Then::Store { types, columns, .. } = self.store(query) else { unreachable!("that's what it returns") };
                Then::Store { types, columns, unless: *unless, adds_to: *adds_to, grows: *grows }
            }
            Then::Repeat { .. } => unreachable!("recursions have no groups"),
        }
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
                if matches!(origin, Origin::Table(table) if self.sources[*table].has_large_decimals) {
                    let (is_large, has_changed) = self.enlarge_columns(facts, &|_| false);
                    (has_large, is_changed) = (has_large || is_large, is_changed || has_changed);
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

    /// Those columns of a table that can need 128 bits, and `others` that have them already. Returns whether there are any, and whether something has changed.
    fn enlarge_columns(&self, facts: &mut Facts, others: &dyn Fn(usize) -> bool) -> (bool, bool) {
        let (mut has_large, mut is_changed) = (false, false);
        for (number, column) in facts.columns.iter_mut().enumerate().filter(|(_, column)| column.ty.can_be_large()) {
            // That's what the statistics say, or there are none.
            let is_large = column.bounds.min == i64::MIN || column.bounds.max == i64::MAX || others(number);
            if is_large || self.options.only_large_decimals {
                *column = enlarged(column);
                (has_large, is_changed) = (has_large || is_large, true);
            }
        }
        (has_large, is_changed)
    }

    /// Gives a query a plan that reads another table than before, some of whose columns can need 128 bits, and `others` of it certainly do. Returns whether that's possible.
    pub(super) fn set_plan_with_table(&mut self, number: usize, mut plan: Plan, table: usize, others: &dyn Fn(usize) -> bool) -> bool {
        plan.tables_mut().into_iter().filter(|(origin, _)| **origin == Origin::Table(table)).for_each(|(_, facts)| {
            self.enlarge_columns(facts, others);
        });
        plan.with_types_of(&HashMap::new()).is_some_and(|(plan, types)| self.set_plan_with_types(number, plan, types))
    }

    /// Changes a query, and all that read it. These have to know which columns of its result have another type than before. Returns whether that's possible: some of them could do
    /// something with a large decimal that isn't possible yet.
    fn set_plan_with_types(&mut self, number: usize, plan: Plan, types: Types) -> bool {
        let Some(readers) = self.readers_with_types(number, types) else { return false };
        self.set_plans([(number, plan)].into_iter().chain(readers).collect())
    }

    /// Whether all of them can have these plans.
    fn are_possible(&self, plans: &[(usize, Plan)]) -> bool {
        // These only work for a single query.
        let is_single = |number: usize| self.program.queries[number].is_repeated || self.program.queries[number].first_of_each.is_some();
        !plans.iter().any(|(number, plan)| is_single(*number) && plan.rows_of_window().is_some())
    }

    /// Returns whether that's possible.
    fn set_plans(&mut self, plans: Vec<(usize, Plan)>) -> bool {
        if !self.are_possible(&plans) {
            return false;
        }
        for (number, plan) in plans {
            let Some(rows) = plan.rows_of_window() else {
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

/// The same column with large decimals, about which nothing is known.
fn enlarged(column: &Column) -> Column {
    Column { ty: Type::LargeDecimal { digits: 38, scale: column.ty.scale() }, bounds: Bounds { nullable: column.bounds.nullable, ..Bounds::ANY } }
}

impl Side {
    /// `others` are about the same table.
    fn take_types_of(&mut self, queries: &HashMap<usize, Types>, others: &mut [Expr], deciding: Option<&Deciding>) -> Option<()> {
        let changed = columns_with(self.origin.take_types_of(&mut self.facts, queries, deciding)?, 0);
        let rows = self.facts.most_rows as u128;
        let enlarging = Enlarging { sizes: Sizes::of_columns(&self.facts.columns, rows), deciding, ..Enlarging::new(&changed) };
        self.columns.iter_mut().chain(others).for_each(|expr| *expr = enlarging.expression(expr));
        self.filter.iter_mut().for_each(|filter| *filter = enlarging.condition(filter));
        (!enlarging.failed.get()).then_some(())
    }
}

/// The columns themselves with these types, where the first one has this number.
fn columns_with(types: Types, first: usize) -> Changed {
    types.into_iter().map(|(column, ty)| (first + column, Expr::column(first + column, ty))).collect()
}

impl LargePlan {
    /// Whether a query with this plan needs it, if there can be so many rows after its joins.
    pub fn is_needed(&self, plan: &Plan, rows: usize) -> bool {
        plan.may_need_large(rows as u128) && plan.enlarged_for(rows as u128, false).is_none_or(|enlarged| enlarged.is_changed)
    }
}

impl Plan {
    /// The same plan, but with 128 bits for all columns of its result that have them in the other one. So whoever reads one of these results can also read the other one.
    pub(super) fn with_large_columns_of(&self, other: &Plan) -> Plan {
        let (Plan::Project { input, columns }, Plan::Project { columns: others, .. }) = (self, other) else { unreachable!("every plan picks columns at the end") };
        let columns = columns.iter().zip(others).map(|(column, other)| if other.ty.is_large() { column.clone().enlarged() } else { column.clone() });
        Plan::Project { input: input.clone(), columns: columns.collect() }
    }

    /// What's known about the columns of its tables.
    fn known_exactly(&self) -> Vec<Column> {
        if self.tables().iter().all(|(origin, _)| !matches!(origin, Origin::Union { .. })) {
            return self.known_columns();
        }
        // A union doesn't know yet what its sides turned out to be.
        let mut exact = self.clone();
        for (origin, facts) in exact.tables_mut() {
            if let Origin::Union { sides, .. } = origin {
                *facts = facts_of_sides(facts, sides);
            }
        }
        exact.known_columns()
    }

    /// Whether [`Self::enlarged_for`] could change something, which takes longer. For nearly all queries, that's not the case.
    fn may_need_large(&self, rows: u128) -> bool {
        if self.tables().into_iter().any(|(origin, _)| origin.exprs().into_iter().any(|expr| !expr.find(can_overflow).is_empty())) {
            return true;
        }
        fn is_large_in(expr: &Expr, sizes: &Sizes) -> bool {
            can_overflow(expr) && is_too_large(sizes.of(expr).value) || expr.parts().into_iter().any(|part| is_large_in(part, sizes))
        }
        let mut sizes = Sizes::of_columns(&self.known_exactly(), rows);
        if self.source().own_exprs().into_iter().any(|expr| is_large_in(expr, &sizes)) {
            return true;
        }
        let is_sum = |aggregate: &Aggregate, sizes: &Sizes| aggregate.pieces().is_some() || small_sum(aggregate).is_some() && is_too_large(sizes.of_aggregate(aggregate).value);
        for operator in self.operators() {
            let has_sum = match operator {
                Plan::Aggregate { aggregates, .. } => aggregates.iter().any(|aggregate| is_sum(aggregate, &sizes)),
                Plan::Window { functions, .. } => functions.iter().any(|function| matches!(&function.value, WindowValue::Aggregate(aggregate, _) if is_sum(aggregate, &sizes))),
                _ => false,
            };
            if has_sum || operator.own_exprs().into_iter().any(|expr| is_large_in(expr, &sizes)) {
                return true;
            }
            sizes = sizes.after(operator);
        }
        false
    }

    /// Gives 128 bits to everything that can need them if its tables have so many rows after joining them. `None` if that isn't possible.
    fn enlarged_for(&self, rows: u128, all: bool) -> Option<Enlarged> {
        let known = &self.known_exactly();
        // If something can't be calculated from the larger values, larger sums alone may still be enough.
        [false, true].into_iter().find_map(|only_sums| {
            let deciding = Deciding { known, rows, all, only_sums, is_changed: Cell::new(false), changes_rows: Cell::new(false) };
            let (source, changed) = self.source_with_types_of(&HashMap::new(), Some(&deciding))?;
            let (plan, types) = self.enlarged(source, changed, Some(&deciding))?;
            Some(Enlarged { plan, types, is_changed: deciding.is_changed.get(), changes_rows: deciding.changes_rows.get() })
        })
    }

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
        let mut sizes = deciding.map_or(Sizes::default(), |deciding| Sizes::of_columns(deciding.known, deciding.rows));
        let mut plan = match source {
            Plan::Join { inputs, tree } => {
                let enlarging = Enlarging { sizes, deciding, ..Enlarging::new(&changed) };
                let tree = tree.with_conditions(&|input| input, &|on| enlarging.condition(on), &|expr| enlarging.expression(expr));
                if enlarging.failed.get() {
                    return None;
                }
                sizes = enlarging.sizes;
                Plan::Join { inputs, tree }
            }
            source => source,
        };
        for operator in self.operators() {
            let enlarging = Enlarging { sizes, deciding, ..Enlarging::new(&changed) };
            let is_filter = matches!(operator, Plan::Filter { .. });
            plan = operator.again(plan, &|expr| if is_filter { enlarging.condition(expr) } else { enlarging.expression(expr) });
            let mut split = Changed::new();
            match (&mut plan, operator) {
                (Plan::Aggregate { keys, sets, aggregates, .. }, Plan::Aggregate { aggregates: old, .. }) => {
                    aggregates.iter_mut().zip(old).for_each(|(aggregate, old)| enlarging.enlarge_sum(aggregate, old));
                    split = split_sums(aggregates, columns_of_keys(keys, sets), &|aggregate| Some(aggregate.clone()), &|_, aggregate| aggregate);
                }
                (Plan::Window { kept, functions, .. }, Plan::Window { functions: old, .. }) => {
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
            sizes = if deciding.is_some() { enlarging.sizes.after(operator) } else { enlarging.sizes };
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
        if let Some((parts, _)) = value.parts_with_64_bits() {
            let count = count.map(|_| Aggregate::Count(parts[0].clone()));
            return Some(parts.into_iter().cloned().map(Aggregate::LargeSum).chain(count).collect());
        }
        value.ty.is_large().then(|| value.pieces().map(Aggregate::Sum).into_iter().chain(count).collect())
    }

    /// Its value, given these.
    fn of_pieces(&self, columns: Vec<Expr>) -> Expr {
        let value = self.value().expect("it adds up something");
        let scale = value.ty.scale();
        let mut columns = columns.into_iter();
        let mut next = || columns.next().expect("there's one for each piece");
        let sum = match value.parts_with_64_bits() {
            Some((parts, unit)) => {
                let sums: Vec<Expr> = parts.iter().map(|_| next()).collect();
                let times = |sum| Expr::large_arithmetic(Arithmetic::Multiply, sum, Expr::constant(unit, Type::Int64), scale);
                sums.into_iter().reduce(|all, sum| Expr::large_arithmetic(Arithmetic::Add, times(all), sum, scale)).expect("there are several")
            }
            None => Expr::of_pieces([(); PIECES as usize].map(|()| next()), scale),
        };
        match columns.next() {
            Some(count) => average(sum, count),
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
        // Without statistics, its digits still say something.
        let Bounds { min: least, max: most, .. } = if let Type::Decimal { .. } = ty { ty.limits() } else { Bounds::ANY };
        let (min, max) = (min.max(least), max.min(most));
        Size::of_row(if ty == Type::UInt64 { unsigned(max) } else { min.unsigned_abs().max(max.unsigned_abs()) }, rows)
    }

    /// If nothing else is known about it than its type.
    fn of_type(ty: Type, rows: u128, is_of_row: bool) -> Size {
        if ty.is_large() { Size { value: u128::MAX, total: u128::MAX, is_of_row } } else { Size { is_of_row, ..Size::within(ty.limits(), ty, rows) } }
    }

    /// If each of so many rows can have the same value.
    fn repeated(value: u128, rows: u128) -> Size {
        Size { value, total: value.saturating_mul(rows), is_of_row: false }
    }

}

impl Sizes {
    fn of_columns(columns: &[Column], rows: u128) -> Sizes {
        Sizes { columns: columns.iter().map(|column| Size::within(column.bounds, column.ty, rows)).collect(), rows }
    }

    /// Those of the columns that an operator makes.
    fn after(self, operator: &Plan) -> Sizes {
        match operator {
            Plan::Aggregate { keys, sets, aggregates, .. } => {
                // Each of the sets has all rows once.
                let times = sets.len().max(1) as u128;
                let missing = (!sets.is_empty()).then(|| Size::of_type(crate::plan::type_of_missing_keys(keys.len()), self.rows, true));
                let columns = keys.iter().map(|key| self.of(key)).chain(missing).chain(aggregates.iter().map(|aggregate| self.of_aggregate(aggregate)));
                Sizes { columns: columns.map(|size| Size { total: size.total.saturating_mul(times), ..size }).collect(), rows: self.rows.saturating_mul(times) }
            }
            Plan::Window { kept, functions, .. } => {
                let columns = kept.iter().map(|column| self.of(column)).chain(functions.iter().map(|function| self.of_window(function))).collect();
                Sizes { columns, rows: self.rows }
            }
            Plan::Project { columns, .. } => Sizes { columns: columns.iter().map(|column| self.of(column)).collect(), rows: self.rows },
            _ => self,
        }
    }

    fn of(&self, expr: &Expr) -> Size {
        let (of, rows) = (|expr: &Expr| self.of(expr), self.rows);
        let is_of_row = |sides: [Size; 2]| sides.iter().all(|side| side.is_of_row);
        match &expr.kind {
            ExprKind::Column(number) => self.columns[*number],
            ExprKind::Constant(number) => Size::within(Bounds::constant(*number), expr.ty, rows),
            ExprKind::Null => Size::of_row(0, rows),
            // What's stored for a `UBIGINT` is 2^63 smaller. These two only go from one to the other.
            ExprKind::Arithmetic { op: Arithmetic::Subtract, left, right } if right.kind == ExprKind::Constant(i64::MIN) && let ExprKind::Cast(value) = &left.kind && value.ty == Type::UInt64 => of(value),
            ExprKind::Arithmetic { op: Arithmetic::Add, left, right } if right.kind == ExprKind::Constant(i64::MIN) && expr.ty == Type::UInt64 => of(left),
            ExprKind::Cast(value) if (value.ty == Type::UInt64) != (expr.ty == Type::UInt64) => Size::within(Bounds::ANY, expr.ty, rows),
            ExprKind::Cast(value) | ExprKind::Abs(value) => of(value),
            ExprKind::Case { then: left, otherwise: right, .. } | ExprKind::Extreme { left, right, .. } => {
                let (left, right) = (of(left), of(right));
                Size { value: left.value.max(right.value), total: left.total.saturating_add(right.total), is_of_row: is_of_row([left, right]) }
            }
            ExprKind::Arithmetic { op: Arithmetic::Add | Arithmetic::Subtract, left, right } => {
                let (left, right) = (of(left), of(right));
                Size { value: left.value.saturating_add(right.value), total: left.total.saturating_add(right.total), is_of_row: is_of_row([left, right]) }
            }
            ExprKind::Arithmetic { op: Arithmetic::Multiply, left, right } => {
                let (left, right) = (of(left), of(right));
                let total = left.value.saturating_mul(right.total).min(left.total.saturating_mul(right.value));
                Size { value: left.value.saturating_mul(right.value), total, is_of_row: is_of_row([left, right]) }
            }
            // Rounded down, so it can be one more below 0.
            ExprKind::Arithmetic { op: Arithmetic::ShiftRight, left, right } if let ExprKind::Constant(by @ 0..=62) = right.kind => {
                let left = of(left);
                Size { value: (left.value >> by) + 1, total: (left.total >> by).saturating_add(rows), is_of_row: left.is_of_row }
            }
            ExprKind::Arithmetic { op: Arithmetic::And, left, right } if let ExprKind::Constant(mask @ 0..) = right.kind => {
                Size { is_of_row: of(left).is_of_row, ..Size::repeated(mask as u128, rows) }
            }
            // Never further away than the left side.
            ExprKind::Arithmetic { op: Arithmetic::Divide | Arithmetic::Remainder, left, .. } => of(left),
            _ => Size::of_type(expr.ty, rows, expr.column_numbers().into_iter().all(|column| self.columns[column].is_of_row)),
        }
    }

    fn of_aggregate(&self, aggregate: &Aggregate) -> Size {
        // Different values are at most as many.
        let size = match if let Aggregate::Distinct(of) = aggregate { of } else { aggregate } {
            Aggregate::Min(value) | Aggregate::Max(value) => return self.of(value),
            Aggregate::CountRows | Aggregate::Count(_) => self.rows,
            // If it doesn't fit, it's an error anyway.
            Aggregate::Sum(value) if aggregate.ty() == Type::Int64 => self.of(value).total.min(i64::MAX as u128),
            _ => match small_sum(aggregate) {
                Some(value) => self.of(value).total,
                None => return Size::of_type(aggregate.ty(), self.rows, false),
            },
        };
        Size { value: size, total: size, is_of_row: false }
    }

    /// The same for a window function, where each row can have the value of a whole partition.
    fn of_window(&self, function: &WindowFunction) -> Size {
        let repeated = |size: Size| Size { is_of_row: size.is_of_row, ..Size::repeated(size.value, self.rows) };
        match &function.value {
            WindowValue::Aggregate(aggregate, _) => repeated(self.of_aggregate(aggregate)),
            WindowValue::Of { value, .. } => repeated(self.of(value)),
            WindowValue::Before { .. } | WindowValue::PercentRank | WindowValue::CumeDist => Size::of_type(function.ty(), self.rows, false),
            _ => Size::repeated(self.rows, self.rows),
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
    /// Of its input, as it was before.
    sizes: Sizes,
    /// If it isn't there, only what's about something large becomes large itself.
    deciding: Option<&'a Deciding<'a>>,
    failed: Cell<bool>,
    /// The conditions around what it's changing right now, from the outermost one on.
    around: RefCell<Vec<Around>>,
    /// How many parts all [copies](Self::if_needed) of these have so far.
    copied: Cell<usize>,
}

/// A condition that says for which rows something is needed.
struct Around {
    before: Expr,
    now: Expr,
    /// Whether it has to be true, or mustn't be.
    is_true: bool,
    size: usize,
}

impl Around {
    fn new(before: Expr, now: Expr, is_true: bool) -> Self {
        Around { size: now.count_parts(MOST_PARTS), before, now, is_true }
    }
}

impl<'a> Enlarging<'a> {
    fn new(changed: &'a Changed) -> Self {
        Enlarging { changed, sizes: Sizes::default(), deciding: None, failed: Cell::new(false), around: RefCell::default(), copied: Cell::new(0) }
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
        if let Aggregate::Sum(value) | Aggregate::Average(value) = aggregate && value.ty.is_large() && let Some(parts) = old.value().and_then(|old| self.product_in_parts(old)) {
            *value = parts;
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
        if small_sum(aggregate).is_some() && self.deciding.is_some_and(|deciding| deciding.all || is_too_large(self.sizes.of_aggregate(old).value)) {
            self.changes(true);
            *aggregate = with_large_sum(aggregate);
        }
    }

    /// A product of two numbers in parts with 64 bits. If it's only added up, nobody has to make it then.
    fn product_in_parts(&self, product: &Expr) -> Option<Expr> {
        if self.deciding.is_none_or(|deciding| deciding.all) {
            return None;
        }
        let ty = Type::Decimal { digits: 38, scale: product.ty.scale() };
        let (parts, bits) = self.split_product(product, ty)?;
        Some(Expr::of_parts(parts, 1 << bits, ty.scale()))
    }

    /// Each part is multiplied with a power of two to get to the next one.
    fn split_product(&self, product: &Expr, ty: Type) -> Option<(Vec<Expr>, u32)> {
        /// So many bits always fit. If both factors have two parts, two products are added up, so they need one bit more.
        const FITS: u32 = 62;
        const IN_TWO_PARTS: u32 = 60;
        let is_same = |expr: &Expr| self.number(expr) == *expr;
        let calculated = |op: Arithmetic, left: &Expr, right: Expr, ty: Type| Expr::arithmetic(op, left.clone(), right, ty);
        // Rounded down, so the rest is never negative.
        let high = |number: &Expr, bits: u32| calculated(Arithmetic::ShiftRight, number, Expr::constant(bits as i64, Type::Int64), Type::Int64);
        let low = |number: &Expr, bits: u32| calculated(Arithmetic::And, number, Expr::constant((1 << bits) - 1, Type::Int64), Type::Int64);
        match &product.kind {
            // With a `FILTER`, there's nothing to add up in the other case.
            ExprKind::Case { condition, then, otherwise } if otherwise.kind == ExprKind::Null && is_same(condition) => {
                let (parts, bits) = self.split_product(then, ty)?;
                Some((parts.into_iter().map(|part| Expr::case((**condition).clone(), part, Expr::null(ty))).collect(), bits))
            }
            // What's stored for a `UBIGINT` is another number.
            ExprKind::Arithmetic { op: Arithmetic::Multiply, left, right } if [left, right].into_iter().all(|side| side.ty != Type::UInt64 && is_same(side)) => {
                let bits = |side: &Expr| u128::BITS - self.sizes.of(side).value.leading_zeros();
                let (small, large) = if bits(left) <= bits(right) { (left, right) } else { (right, left) };
                let (of_small, of_large) = (bits(small), bits(large));
                let [small, large] = [small, large].map(|side| if side.ty.stored() == ColumnType::Int64 { (**side).clone() } else { (**side).clone().cast(Type::Int64) });
                let times = |left: &Expr, right: Expr| calculated(Arithmetic::Multiply, left, right, ty);
                // The low part of the larger one has as many bits as fit together with the smaller one. Often, that's enough for the rest of it as well.
                if of_large > IN_TWO_PARTS || of_small == 0 {
                    return None;
                }
                let bits = (FITS - of_small).min(of_large);
                if bits > 0 && of_small + of_large - bits <= FITS {
                    return Some((vec![times(&small, high(&large, bits)), times(&small, low(&large, bits))], bits));
                }
                let bits = FITS / 2;
                let across = calculated(Arithmetic::Add, &times(&high(&small, bits), low(&large, bits)), times(&high(&large, bits), low(&small, bits)), ty);
                Some((vec![times(&high(&small, bits), high(&large, bits)), across, times(&low(&small, bits), low(&large, bits))], bits))
            }
            _ => None,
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

    /// The same for a condition that rules out rows. Its parts run one after the other, so none of them fails for what the ones before it have ruled out.
    fn condition(&self, condition: &Expr) -> Expr {
        condition.conjuncts().into_iter().map(|part| self.decided(part, Some(true))).reduce(Expr::and).expect("there's at least one")
    }

    /// The same for something that decides what else is needed. If only one result of a condition matters, that's `wanted`, and null is as good as the other one.
    fn decided(&self, expr: &Expr, wanted: Option<bool>) -> Expr {
        let (is_and, parts) = match &expr.kind {
            ExprKind::Not(_) => return expr.map_parts(|inner| self.decided(inner, wanted.map(|wanted| !wanted))),
            ExprKind::And(parts) => (true, parts),
            ExprKind::Or(parts) => (false, parts),
            ExprKind::Case { condition, then, otherwise } => return self.picked(expr, [condition, then, otherwise], wanted),
            _ => return self.number(expr),
        };
        let depth = self.around.borrow().len();
        let mut new = vec![];
        for part in parts {
            let now = self.decided(part, wanted);
            // For the ones after it, this has to be true, or it mustn't be.
            let around = |before: &Expr, now: &Expr| match (is_and, wanted) {
                (true, Some(true)) => Around::new(before.clone(), now.clone(), true),
                (true, _) => Around::new(before.clone().negated(), now.clone().negated(), false),
                (false, Some(false)) => Around::new(before.clone().negated(), now.clone().negated(), true),
                (false, _) => Around::new(before.clone(), now.clone(), false),
            };
            self.around.borrow_mut().push(around(part, &now));
            new.push(now);
        }
        self.around.borrow_mut().truncate(depth);
        if new == *parts { expr.clone() } else { new.into_iter().reduce(if is_and { Expr::and } else { Expr::or }).expect("there are at least two") }
    }

    /// The same for a `CASE`.
    fn picked(&self, expr: &Expr, [condition, then, otherwise]: [&Expr; 3], wanted: Option<bool>) -> Expr {
        // The front end repeats conditions in texts. Changing them again in there would only make them larger.
        let known = self.around.borrow().iter().find(|around| around.before == *condition).map(|around| (around.now.clone(), around.is_true));
        let now = known.as_ref().map_or_else(|| self.decided(condition, Some(true)), |(now, _)| now.clone());
        let for_branch = |is_true: bool, change: &dyn Fn() -> Expr| {
            let is_new = known.as_ref().is_none_or(|(_, known)| *known != is_true);
            if is_new {
                self.around.borrow_mut().push(Around::new(condition.clone(), now.clone(), is_true));
            }
            let value = change();
            if is_new {
                self.around.borrow_mut().pop();
            }
            value
        };
        let value = |value: &Expr| if expr.ty == Type::Boolean { self.decided(value, wanted) } else { self.number(value) };
        let mut values = [for_branch(true, &|| value(then)), for_branch(false, &|| value(otherwise))];
        if now == *condition && values[0] == *then && values[1] == *otherwise {
            return expr.clone();
        }
        let is_large = values.iter().any(|value| value.ty.is_large());
        if is_large {
            let enlarged = |is_true: bool, value: &Expr| for_branch(is_true, &|| if value.ty.is_large() { value.clone() } else { self.if_needed(value.clone()).enlarged() });
            values = [enlarged(true, &values[0]), enlarged(false, &values[1])];
        }
        let [then, otherwise] = values;
        let value = Expr::case(now, then, otherwise);
        if is_large { value } else { Expr { ty: expr.ty, ..value } }
    }

    /// A calculation with 64 bits knows which rows need it. But if it's a part of something with 128 bits, that's [made](Expr::is_made) for all rows. So where a `CASE`, `AND` or `OR` around it
    /// doesn't need it, it's null there instead of failing.
    fn if_needed(&self, value: Expr) -> Expr {
        // What's made knows that already about everything that it's made from.
        fn can_fail(value: &Expr) -> bool {
            value.can_fail_for_any() || !value.is_made() && value.parts().into_iter().any(can_fail)
        }
        let around = self.around.borrow();
        if around.is_empty() || !can_fail(&value) || self.copied.get() > MOST_PARTS {
            return value;
        }
        self.copied.set(self.copied.get() + around.iter().map(|around| around.size).sum::<usize>());
        // The closest one comes first, so that it can't fail either where the others already say that it isn't needed.
        around.iter().rev().fold(value, |value, Around { now, is_true, .. }| if *is_true { if_true(now, value) } else { if_not_true(now, value) })
    }

    /// The same as a part of a calculation. There, a whole number can become a large decimal without digits after the point, because the front end uses some in between.
    fn number(&self, expr: &Expr) -> Expr {
        match &expr.kind {
            ExprKind::Column(number) => return self.changed.get(number).cloned().unwrap_or_else(|| expr.clone()),
            ExprKind::LargeConstant(number) => return Expr::of_large_constant(*number, expr.ty.scale()),
            ExprKind::Cast(value) if is_large_value(expr) => return self.number(value),
            ExprKind::Not(_) | ExprKind::And(_) | ExprKind::Or(_) | ExprKind::Case { .. } => return self.decided(expr, None),
            _ => {}
        }
        let is_calculated = matches!(
            expr.kind,
            ExprKind::Arithmetic { .. } | ExprKind::Abs(_) | ExprKind::Cast(_) | ExprKind::Convert(_) | ExprKind::Compare { .. } | ExprKind::Extreme { .. } | ExprKind::In { .. } | ExprKind::IsNull(_)
        );
        let before = expr.parts();
        let parts: Vec<Expr> = before.iter().map(|part| if is_calculated { self.number(part) } else { self.expression(part) }).collect();
        let needs_more = self.needs_more(expr);
        if !needs_more && parts.iter().eq(before.iter().copied()) {
            return expr.clone();
        }
        self.changes(needs_more);
        match &expr.kind {
            ExprKind::Parsed { value, .. } if needs_more && let Some(text) = value.unparsed() => return Expr::text_to_large(self.if_needed(text.clone()), expr.ty, false),
            ExprKind::Convert(_) if needs_more => return Expr::float_to_large(self.if_needed(parts[0].clone()).convert_to_double(), expr.ty, false),
            _ if let Some((value, divisor)) = expr.as_rounded() => {
                let value = self.number(value);
                if value.ty.is_large() {
                    return self.if_needed(value).large_rounded(divisor, expr.ty.scale());
                }
            }
            _ => {}
        }
        let is_new = |part: &Expr, before: &Expr| part.ty.is_large() && !before.ty.is_large();
        let has_new = parts.iter().zip(&before).any(|(part, before)| is_new(part, before));
        let is_number = matches!(expr.ty, Type::Int32 | Type::Int64 | Type::Decimal { .. });
        let becomes_made = (has_new || needs_more) && !matches!(expr.kind, ExprKind::IsNull(_) | ExprKind::Parsed { .. });
        let parts: Vec<Expr> = if becomes_made { parts.into_iter().map(|part| self.if_needed(part)).collect() } else { parts };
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
        let size = self.sizes.of(expr);
        let needs_more = deciding.all || is_too_large(size.value);
        deciding.changes_rows.set(deciding.changes_rows.get() || needs_more && size.is_of_row);
        needs_more
    }
}
