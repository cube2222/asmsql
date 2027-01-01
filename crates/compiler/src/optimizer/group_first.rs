//! Groups some tables before they are joined with others, if each of their rows would come many times otherwise:
//!
//! ```text
//! SELECT s.nation, sum(s.x), avg(c.y), count(*) FROM suppliers AS s JOIN customers AS c ON c.nation = s.nation GROUP BY s.nation
//!
//! before: each supplier with all customers of its nation  →  the groups
//! after:  SELECT nation, count(*) AS n, sum(y) AS y, count(y) AS ys FROM customers GROUP BY nation
//!         SELECT s.nation, sum(s.x * n), sum(c.y) / sum(c.ys), sum(n) FROM suppliers AS s JOIN (that) AS c ON c.nation = s.nation GROUP BY s.nation
//! ```
//!
//! All that the others can see of a group are its keys: everything about these tables that a condition, a key or an aggregate needs. So its rows would all have the same
//! matches. What's calculated for each pair of rows is then known from the group alone:
//!
//! - **Counts and sums are multiplied** with how many rows a group stands for. For an average, that's a sum divided by a count.
//! - **A product is taken apart** if some of its factors are about the group, and some about the others: `sum(a.x * b.y)` is `sum(sum(a.x) * b.y)`. And `sum(a.x + b.y)` is one sum
//!   for each of both.
//! - **For everything else, it makes no difference how often a row comes,** as for `min`, `max` and `count(DISTINCT x)`. Or it does, and then nothing is changed. The same goes if the order
//!   of the rows decides, as for `string_agg(DISTINCT x, ', ')`.
//!
//! These can be several tables with joins of their own, on any side of an outer join. After the group has run, the same is tried again with what's left, and it's known exactly
//! how many rows there are by then. So this also goes for three tables with the same key, or for several `LEFT JOIN`s next to each other.
//!
//! **How many pairs there are can only be estimated,** and not at all if nobody knows how many different values a key has, such as with texts. So the join itself counts them. If
//! it notices early on that there will be far too many, it stops, and says how many different keys the stored tables have. Then the same decision is made again. How many groups
//! there are can also be unknown. Then making them is an attempt, which is over once there are too many.
//!
//! **Nothing may fail because of that.** But it's possible if a group is about rows that have no match, or if a product needs more than 64 bits although others would make the
//! total smaller again. So the plan from before is still there, and if a value fails, the query runs like that.

use super::{Planner, duplicates::Groups, joins::{equal_sides, flat}, outer_first::PART, pairs::Sizes};
use crate::{
    Aggregate, Arithmetic, Bounds, Column, Comparison, Expr, ExprKind, Facts, JoinInput, JoinKind, JoinTree, Origin, Plan, Query, TextOfRows, Type,
    front_end::types,
    plan::{Kept, Numbering, collected, columns_of_keys, conditions_of},
};
use std::{cell::{Cell, RefCell}, collections::BTreeSet};

/// Whether tables are [grouped before they are joined](super::Optimization::GroupingFirst).
#[derive(Clone, Copy, Debug, Default, PartialEq)]
pub enum GroupingTables {
    /// If that saves far more work than it takes.
    #[default]
    Adaptive,
    /// As long as there's any table for which it's possible, in an order that depends on this number. For tests.
    Always(u64),
}

/// About how many nanoseconds of a thread it takes to make a pair of rows and add it to a group, and to group a row before that.
const PAIR: f64 = 3.0;
const ROW: f64 = 15.0;

/// It has to save this many times as much as it costs, because the number of rows is only an estimate. The same if the number of groups is only a guess.
const FAR_BETTER: f64 = 2.0;
const FAR_BETTER_BY_GUESS: f64 = 10.0;

/// How many different values something has if nobody knows. That's only a guess.
const VALUES: f64 = 100.0;

/// If a column could have this many times as many values as it has rows, that says nothing about how many it has.
const FAR_MORE: f64 = 4.0;

/// If groups are a guess, there may be at most one for this many rows.
const ROWS_PER_GROUP: f64 = 2.0;

/// Tables with a filter are read before anything is grouped if they have at most one in this many of the rows.
const FAR_SMALLER: usize = 8;

/// How often tables are grouped for a query, also by those that group some of them for it. If it's more, something undoes that each time, and planning would never end.
const MOST_GROUPED: usize = 100;

/// Stands for the tables that are grouped, in the tree of the others.
const GROUPED: usize = usize::MAX;

/// What a join found out before it stopped.
#[derive(Clone, Debug, PartialEq)]
pub struct ManyPairs {
    /// About how many pairs it would have made.
    pub all: f64,
    /// About the tables that were stored by then.
    pub counted: Vec<KeyCount>,
}

/// What's known about the rows of a table with the same key, once they are stored.
#[derive(Clone, Debug, PartialEq)]
pub struct KeyCount {
    /// By its number in [`Joins::tables`](crate::Joins::tables), and the numbers of the keys that it's stored by.
    pub table: usize,
    pub keys: BTreeSet<usize>,
    pub rows: usize,
    pub different: usize,
    /// Otherwise, only some of the rows were counted, because others are on disk. Then there can be far more keys than this.
    pub is_exact: bool,
}

/// What a query was before some of its tables were grouped, in case a value fails.
#[derive(Clone)]
pub(super) struct Before {
    plan: Plan,
    outputs: Vec<usize>,
    /// What its joins found out, so that they don't have to do that again.
    pairs: Option<ManyPairs>,
}

impl Before {
    pub(super) fn new(plan: Plan, outputs: Vec<usize>) -> Before {
        Before { plan, outputs, pairs: None }
    }

    /// The stored results that it reads.
    pub(super) fn results(&self) -> Vec<usize> {
        self.plan.tables().into_iter().flat_map(|(origin, _)| origin.stored()).collect()
    }
}

impl Planner<'_> {
    /// For a query that would run next. Returns whether some of its tables get a query of their own.
    pub(super) fn group_first(&mut self, number: usize) -> bool {
        let state = &self.states[number];
        if self.options.without.contains(&super::Optimization::GroupingFirst) || state.has_failed_groups {
            return false;
        }
        let Some(chosen) = self.tables_to_group(number) else {
            // Then it's in vain to count them.
            let state = &mut self.states[number];
            state.has_many_pairs = state.pairs.take().is_some() || state.has_many_pairs;
            return false;
        };
        if let Some(table) = self.table_to_read_first(number, &chosen.tables) {
            self.states[number].reads_first = Some(table);
            return true;
        }
        let Chosen { groups, plan, tables, most } = chosen;
        let reader = self.in_the_end(number);
        self.states[reader].grouped += 1;
        if self.states[reader].grouped > self.options.most_grouped.unwrap_or(MOST_GROUPED) {
            debug_assert!(self.options.most_grouped.is_some(), "grouping tables doesn't come to an end: {}", self.describe(&plan));
            self.note(|_| format!("the tables of query {reader} were grouped too often before they are joined, so it runs without that"));
            return self.join_without_groups(reader);
        }
        let names = (0..Query::new(groups.clone(), vec![]).columns().len()).map(|number| number.to_string()).collect();
        let groups = self.add(Query::new(groups, names));
        debug_assert!(plan.queries().contains(&groups), "it reads the one that comes next");
        let (query, state) = (&mut self.program.queries[number], &mut self.states[number]);
        let before = Before { plan: std::mem::replace(&mut query.plan, plan), outputs: query.outputs.clone(), pairs: state.pairs.take() };
        state.connections = None;
        (self.states[groups].groups_for, self.states[groups].most) = (Some((number, before.clone(), tables)), most);
        let state = &mut self.states[number];
        // If there's one already, that has none of the groups.
        state.before_groups.get_or_insert(before);
        self.note(|planner| format!("query {groups} groups some tables of query {number} before they are joined: {}", planner.describe(&planner.program.queries[number].plan)));
        true
    }

    /// The query for which one groups tables, or for which the query groups that this one is for, and so on.
    fn in_the_end(&self, mut number: usize) -> usize {
        while let Some((reader, ..)) = &self.states[number].groups_for {
            number = *reader;
        }
        number
    }

    /// The best tables to group.
    fn tables_to_group(&self, number: usize) -> Option<Chosen> {
        let (plan, state) = (&self.program.queries[number].plan, &self.states[number]);
        let (Plan::Join { inputs, tree }, Some(connections)) = (plan.source(), &state.connections) else { return None };
        if !plan.can_be_grouped_first() {
            return None;
        }
        let numbering = Numbering::new(inputs);
        let is_adaptive = self.options.grouping == GroupingTables::Adaptive;
        let sizes = Sizes::new(plan, connections, tree);
        // Nobody knows how many pairs pass a condition like `a.x < b.x`, and often it's hardly any.
        let is_estimate = !tree.compares_pairs(&sizes.copied, &numbering);
        let (sizes, pairs) = match &state.pairs {
            // It's more than what was counted, because threads were still busy with some of the rows.
            Some(ManyPairs { all, counted }) => {
                let sizes = sizes.counted(counted);
                let pairs = if is_estimate { all.max(sizes.pairs()) } else { *all };
                (sizes, pairs)
            }
            None if is_adaptive && !is_estimate => return None,
            None => {
                let pairs = sizes.pairs();
                (sizes, pairs)
            }
        };
        // That's the case for nearly all queries.
        if is_adaptive && pairs * PAIR < FAR_BETTER * PART as f64 {
            return None;
        }
        let known = plan.known_columns();
        // If this query groups tables for another one, some results may have joined these since then, just to filter their rows. Grouping all the others would be the same query once more, which
        // gets the same filters again, and so on forever. So each of them has to have fewer tables than the one that it's for.
        let is_filter = |input: &JoinInput| matches!(input, JoinInput::Table { origin: Origin::Stored(part), .. } if state.narrowed_by.contains(part));
        let to_group: BTreeSet<usize> = (0..inputs.len()).filter(|input| matches!(inputs[*input], JoinInput::Table { .. }) && !is_filter(&inputs[*input])).collect();
        let mut all = vec![];
        for tables in tree.to_group(&numbering) {
            let own = tables.part.tables();
            // Without any others that have matches of their own, nothing comes more often.
            if state.failed_groups.contains(&own) || sizes.copied.iter().all(|table| own.contains(table)) {
                continue;
            }
            if state.groups_for.is_some() && to_group.iter().all(|table| own.contains(table)) {
                continue;
            }
            let Some(grouped) = Grouped::new(plan, inputs, &numbering, &known, tables) else { continue };
            if let [only] = own[..] && self.is_different(only, &inputs[only], &grouped) {
                continue;
            }
            let copied: BTreeSet<usize> = own.iter().copied().filter(|table| sizes.copied.contains(table)).collect();
            let rows = sizes.joined(&copied, &sizes.rows, &BTreeSet::new());
            // For tables that were stored, it's certain by now how many rows are left.
            let most_rows = if state.pairs.is_some() { rows } else { sizes.joined(&copied, &sizes.all_rows, &BTreeSet::new()) };
            let values: Vec<Values> = grouped.keys().iter().map(|key| Values::of(key, &known, &sizes, &numbering)).collect();
            let saved = |groups: f64, far_better: f64| pairs * (1.0 - groups.min(rows) / rows) * PAIR - far_better * (rows * ROW + PART as f64);
            let certain = saved(values.iter().map(|values| values.most).product(), FAR_BETTER);
            // Keys can belong together, such as an order and its customer. So there may only be as many groups as one of them has values.
            let by_guess = saved(values.iter().map(|values| values.likely).fold(1.0, f64::max), FAR_BETTER_BY_GUESS);
            let is_certain = certain > 0.0 && state.pairs.iter().flat_map(|pairs| &pairs.counted).all(|counted| counted.is_exact);
            let most = (is_adaptive && !is_certain).then_some((most_rows / ROWS_PER_GROUP) as usize + 1);
            all.push((certain.max(by_guess), most, own, grouped));
        }
        let (_, most, tables, grouped) = match self.options.grouping {
            GroupingTables::Adaptive => all.into_iter().filter(|(saved, ..)| *saved > 0.0).max_by(|(a, ..), (b, ..)| a.total_cmp(b)),
            GroupingTables::Always(seed) => {
                let count = all.len() as u64;
                all.into_iter().nth((seed.wrapping_add(self.program.queries.len() as u64).wrapping_mul(0x9e37_79b9_7f4a_7c15) >> 32).checked_rem(count)? as usize)
            }
        }?;
        let (groups, plan) = grouped.plans(plan, self.program.queries.len());
        Some(Chosen { groups, plan, tables, most })
    }

    /// A far smaller table with a filter, of which nobody knows yet how many rows are left. Often, there are none, and then nothing has to be grouped at all. `grouped` has the inputs
    /// that would be. The table is one of [`Connections::tables`](super::Connections::tables).
    fn table_to_read_first(&self, number: usize, grouped: &[usize]) -> Option<usize> {
        let (plan, connections) = (&self.program.queries[number].plan, self.states[number].connections.as_ref()?);
        let (tables, inputs) = (plan.tables(), plan.numbers_of_tables());
        let rows = |table: usize| tables[table].1.estimated_rows.0;
        let most = (0..tables.len()).filter(|table| grouped.contains(&inputs[*table])).map(rows).max()? / FAR_SMALLER;
        let is_unknown = |table: &usize| matches!(tables[*table].0, Origin::Table(_)) && !connections.tables[*table].filter.is_empty();
        let mut others = (0..tables.len()).filter(|table| self.options.grouping == GroupingTables::Adaptive && !grouped.contains(&inputs[*table]));
        others.find(|table| is_unknown(table) && rows(*table) <= most)
    }

    /// Whether the joins of a query should count their pairs, because it could still be better to group some tables.
    pub(super) fn counts_pairs(&self, number: usize) -> bool {
        let state = &self.states[number];
        let is_off = self.options.without.contains(&super::Optimization::GroupingFirst) || state.has_failed_groups || state.has_many_pairs;
        !is_off && self.program.queries[number].plan.can_be_grouped_first()
    }

    /// Whether all rows of a table are different in what its groups would have as keys. Then each of them is a group already.
    fn is_different(&self, number: usize, input: &JoinInput, grouped: &Grouped) -> bool {
        let JoinInput::Table { origin, facts, .. } = input else { unreachable!("it's a table") };
        let first = grouped.numbering.columns_of(number).start;
        let keys: BTreeSet<usize> = grouped.keys().iter().filter_map(|key| if let ExprKind::Column(column) = key.kind { column.checked_sub(first) } else { None }).collect();
        self.unique_of(origin, facts).iter().any(|unique| unique.is_subset(&keys))
    }

    /// If a query has finished that groups tables for another one.
    pub(super) fn has_groups(&mut self, groups: usize) {
        if let Some((number, ..)) = self.states[groups].groups_for.take() {
            // The inputs of that one have other numbers now.
            self.states[number].failed_groups.clear();
        }
    }

    /// If a query has too many groups: its tables are joined with the others as before, and something else may be grouped.
    pub(super) fn join_as_before(&mut self, groups: usize) {
        let (number, Before { plan, outputs, pairs }, tables) = self.states[groups].groups_for.take().expect("it's about groups");
        let (query, state) = (&mut self.program.queries[number], &mut self.states[number]);
        (query.plan, query.outputs) = (plan, outputs);
        (state.connections, state.pairs) = (None, pairs);
        state.failed_groups.push(tables);
    }

    /// Whether a query, or one that groups tables for it, can also run without groups like these.
    pub(super) fn with_groups(&self, number: usize) -> Option<usize> {
        let reader = self.states[number].groups_for.as_ref().map_or(number, |(reader, ..)| *reader);
        self.states[reader].before_groups.is_some().then_some(reader)
    }

    /// If a value failed in a query with groups like these, or in the groups themselves: goes back to how the query was before. Returns whether that's possible.
    pub(super) fn join_without_groups(&mut self, number: usize) -> bool {
        let Some(number) = self.with_groups(number) else { return false };
        let Before { plan, outputs, .. } = self.states[number].before_groups.take().expect("it's there");
        let query = &mut self.program.queries[number];
        (query.plan, query.outputs) = (plan, outputs);
        (self.states[number].connections, self.states[number].has_failed_groups) = (None, true);
        true
    }
}

/// What was decided.
struct Chosen {
    /// The query for the groups, and the one that reads them.
    groups: Plan,
    plan: Plan,
    /// The inputs that are grouped, and how many groups are too many.
    tables: Vec<usize>,
    most: Option<usize>,
}

/// About how many different values something has: how many there are at most, and a guess.
#[derive(Clone, Copy)]
struct Values {
    most: f64,
    likely: f64,
}

impl Values {
    fn of(expr: &Expr, known: &[Column], sizes: &Sizes, numbering: &Numbering) -> Values {
        let bounds = |expr: &Expr| if expr.ty.is_text() { f64::INFINITY } else {
            let Bounds { min, max, .. } = expr.bounds(&|column| known[column].bounds);
            max as f64 - min as f64 + 2.0
        };
        let of_column = |column: &Expr| {
            let rows = sizes.all_rows.get(&numbering.owner(column.column_number())).copied().unwrap_or(2.0);
            let values = sizes.values_of(column.column_number(), numbering).unwrap_or(bounds(column));
            Values { most: values.min(rows), likely: if values > FAR_MORE * rows { VALUES.min(rows) } else { values.min(rows) } }
        };
        let all = expr.columns().into_iter().map(of_column).fold(Values { most: 1.0, likely: 1.0 }, |all, values| Values { most: all.most * values.most, likely: all.likely * values.likely });
        let most = bounds(expr);
        Values { most: all.most.min(most), likely: all.likely.min(most) }
    }
}

impl Plan {
    /// Whether that's worth a look: it groups what comes out of a join, and calculates nothing that's only possible with all of the rows.
    fn can_be_grouped_first(&self) -> bool {
        let Plan::Join { inputs, .. } = self.source() else { return false };
        let [Plan::Aggregate { aggregates, .. }, ..] = self.operators()[..] else { return false };
        // An order can't be kept, and the last round of a recursion can't be read by another query.
        let is_possible = |input: &JoinInput| !matches!(input, JoinInput::Table { keeps_order: true, .. } | JoinInput::Table { origin: Origin::LastRound(_) | Origin::Query(_) | Origin::Recursion(_), .. });
        let can_be_multiplied = |aggregate: &Aggregate| !aggregate.counts_rows() || matches!(aggregate, Aggregate::CountRows | Aggregate::Count(_) | Aggregate::Sum(_) | Aggregate::Average(_));
        inputs.iter().all(is_possible) && aggregates.iter().all(can_be_multiplied)
    }
}

impl Aggregate {
    /// Whether the order of the rows can decide about the result. For texts that each count once, that's where they first come, or which one is first if their own order says that they
    /// are the same. Subqueries about a single table promise that, and can be a join here, but a join in the query itself doesn't.
    pub(super) fn depends_on_order(&self) -> bool {
        let is_sorted = |of: &TextOfRows| of.order.iter().any(|key| key.expr == of.text || key.expr == *collected(&of.text).0);
        match self {
            Aggregate::Concat(of) if of.is_distinct => !of.is_of_join && !is_sorted(of),
            _ => self.needs_order_of_table(),
        }
    }
}

/// Tables of a join that can be grouped before the others are joined with them.
struct Tables {
    /// Their own joins, and those of all others with [`GROUPED`] in the place of these.
    part: JoinTree,
    others: JoinTree,
    /// Whether an outer join can combine others with nothing in place of these.
    can_be_missing: bool,
}

/// Something that the others need of the groups.
#[derive(Clone, PartialEq)]
enum Needed {
    Key(Expr),
    Aggregate(Aggregate),
}

/// How a query changes if some tables are grouped first.
struct Grouped<'a> {
    tables: Tables,
    inputs: &'a [JoinInput],
    numbering: &'a Numbering,
    known: &'a [Column],
    /// The columns of these tables, and those of them that only say whether there's a row.
    own: BTreeSet<usize>,
    present: BTreeSet<usize>,
    others: Kept,
    /// The columns of the groups, which come after those of all other tables.
    needed: RefCell<Vec<Needed>>,
    first: usize,
    /// Whether something isn't possible.
    failed: Cell<bool>,
    /// What's calculated from all pairs then, and what each aggregate becomes.
    aggregates: RefCell<Vec<Aggregate>>,
    results: Vec<Expr>,
    /// How many columns come before the aggregates.
    keys: usize,
}

impl<'a> Grouped<'a> {
    /// `None` if that's not possible.
    fn new(plan: &Plan, inputs: &'a [JoinInput], numbering: &'a Numbering, known: &'a [Column], tables: Tables) -> Option<Self> {
        let [Plan::Aggregate { keys, sets, aggregates, .. }, ..] = plan.operators()[..] else { unreachable!("it has groups") };
        let own_inputs = tables.part.needed(inputs, numbering);
        let own = own_inputs.iter().flat_map(|input| numbering.columns_of(*input)).collect();
        let present = own_inputs.iter().filter(|input| matches!(inputs[**input], JoinInput::Present(_))).map(|input| numbering.columns_of(*input).start).collect();
        let others = Kept::new(inputs, numbering.clone(), |input| !own_inputs.contains(&input));
        let first = Numbering::new(&others.inputs).end().1;
        let mut grouped = Grouped { tables, inputs, numbering, known, own, present, others, needed: RefCell::default(), first, failed: Cell::new(false), aggregates: RefCell::default(), results: vec![], keys: columns_of_keys(keys, sets) };
        // What they need is found by changing them.
        grouped.tables.others.exprs().into_iter().chain(keys).for_each(|expr| _ = grouped.moved(expr));
        let can_be_empty = keys.is_empty() || !sets.is_empty();
        grouped.results = aggregates.iter().map(|aggregate| grouped.aggregate(aggregate, can_be_empty)).collect::<Option<_>>()?;
        if grouped.failed.get() {
            return None;
        }
        if grouped.keys().is_empty() {
            // Without any rows, there mustn't be a group either.
            grouped.needed.borrow_mut().push(Needed::Key(Expr::constant(1, Type::Int32)));
        }
        Some(grouped)
    }

    fn keys(&self) -> Vec<Expr> {
        self.needed.borrow().iter().filter_map(|needed| if let Needed::Key(key) = needed { Some(key.clone()) } else { None }).collect()
    }

    /// The query for the groups, which gets this number, and the one that reads them.
    fn plans(&self, plan: &Plan, number: usize) -> (Plan, Plan) {
        let own_inputs = self.tables.part.needed(self.inputs, self.numbering);
        let within = Kept::new(self.inputs, self.numbering.clone(), |input| own_inputs.contains(&input));
        let column = |number: usize| within.column(number).expect("it's from one of these");
        let part = self.tables.part.renumbered(&|input| within.input(input).expect("it's one of these"), &column);
        let needed = self.needed.borrow().clone();
        let (mut keys, mut aggregates) = (vec![], vec![]);
        for needed in needed.iter() {
            match needed {
                Needed::Key(key) => keys.push(key.map_columns(&column)),
                Needed::Aggregate(aggregate) => aggregates.push(aggregate.map(&|expr| expr.map_columns(&column))),
            }
        }
        let (mut next_key, mut next_aggregate) = (0, keys.len());
        let columns: Vec<Expr> = needed.iter().map(|needed| {
            let (ty, next) = match needed {
                Needed::Key(key) => (key.ty, &mut next_key),
                Needed::Aggregate(aggregate) => (aggregate.ty(), &mut next_aggregate),
            };
            *next += 1;
            Expr::column(*next - 1, ty)
        }).collect();
        let facts = Facts::unknown(columns.iter().map(|column| column.ty));
        let groups = Plan::Aggregate { input: Box::new(Plan::joined(within.inputs, part)), keys, sets: vec![], aggregates };
        let groups = Plan::Project { input: Box::new(groups), columns };

        let mut inputs = self.others.inputs.clone();
        inputs.push(JoinInput::Table { origin: Origin::Query(number), facts, keeps_order: false });
        let input = |input: usize| if input == GROUPED { inputs.len() - 1 } else { self.others.input(input).expect("it's one of the others") };
        let tree = self.tables.others.changed(&input, &|expr| self.moved(expr));
        let above = plan.operators();
        let [Plan::Aggregate { keys, sets, .. }, above @ ..] = &above[..] else { unreachable!("it has groups") };
        let joined = Plan::Join { inputs: inputs.clone(), tree };
        let after = Plan::Aggregate { input: Box::new(joined), keys: keys.iter().map(|key| self.moved(key)).collect(), sets: sets.clone(), aggregates: self.aggregates.borrow().clone() };
        let result = |expr: &Expr| expr.with_columns(&|column| match column.checked_sub(self.keys) {
            Some(number) => self.results[number].clone(),
            None => Expr::column(column, if column < keys.len() { keys[column].ty } else { crate::plan::type_of_missing_keys(keys.len()) }),
        });
        (groups, after.then(above, &result))
    }

    /// A column of the groups.
    fn column(&self, needed: Needed) -> Expr {
        let ty = match &needed {
            Needed::Key(key) => key.ty,
            Needed::Aggregate(aggregate) => aggregate.ty(),
        };
        let mut all = self.needed.borrow_mut();
        let position = all.iter().position(|other| *other == needed).unwrap_or(all.len());
        if position == all.len() {
            all.push(needed);
        }
        Expr::column(self.first + position, ty)
    }

    fn partial(&self, aggregate: Aggregate) -> Expr {
        self.column(Needed::Aggregate(aggregate))
    }

    fn is_own(&self, expr: &Expr) -> bool {
        let columns = expr.column_numbers();
        !columns.is_empty() && columns.is_subset(&self.own)
    }

    /// Whether something about these tables can be calculated before the join. If they can be missing, it has to be null then.
    fn is_before_join(&self, expr: &Expr) -> bool {
        let is_null_without = || expr.is_strict() && expr.column_numbers().is_disjoint(&self.present);
        self.is_own(expr) && (!self.tables.can_be_missing || is_null_without())
    }

    /// An expression about all tables, after these are grouped.
    fn moved(&self, expr: &Expr) -> Expr {
        // Two of these can be the same although they look different. That only matters if something else is calculated from them.
        self.moved_within(expr, true)
    }

    fn moved_within(&self, expr: &Expr, is_only_compared: bool) -> Expr {
        if expr.column_numbers().is_disjoint(&self.own) {
            self.failed.set(self.failed.get() || !expr.find(|part| part.kind == ExprKind::Place).is_empty());
            return expr.map_columns(&|column| self.others.column(column).expect("it's from one of the others"));
        }
        let has_one_form = !expr.ty.is_float() && !matches!(expr.ty, Type::Interval(_) | Type::List(_));
        // The second number of a text is an address, and a number in some form is only a part of a text. Neither of them can be stored on its own.
        let is_value = !expr.is_composite() && !matches!(expr.ty, Type::Struct(_) | Type::Map(_)) && !matches!(expr.kind, ExprKind::Rest(_) | ExprKind::InForm { .. });
        let can_be_key = is_value && (has_one_form || is_only_compared);
        if can_be_key && self.is_before_join(expr) {
            return self.column(Needed::Key(expr.clone()));
        }
        match &expr.kind {
            ExprKind::Column(_) if !can_be_key => {
                self.failed.set(true);
                expr.clone()
            }
            ExprKind::Column(column) => {
                debug_assert!(self.present.contains(column), "all others are null if there's no row");
                let own = self.column(Needed::Key(expr.clone()));
                Expr::case(own.clone().is_null(), Expr::constant(0, Type::Boolean), own)
            }
            // An error is an address as well, so it's only made after the join.
            ExprKind::Parsed { value, error } => {
                let (value, error) = (self.moved_within(value, false), self.with_moved_columns(error));
                Expr { ty: expr.ty, kind: ExprKind::Parsed { value: Box::new(value), error: Box::new(error) } }
            }
            ExprKind::Rest(_) => self.with_moved_columns(expr),
            kind => {
                let is_comparison = matches!(kind, ExprKind::Compare { .. } | ExprKind::IsNull(_));
                expr.map_parts(|part| self.moved_within(part, is_comparison))
            }
        }
    }

    /// The same expression, calculated after the join from the columns that it needs.
    fn with_moved_columns(&self, expr: &Expr) -> Expr {
        expr.with_columns(&|column| self.moved_within(&Expr::column(column, self.numbering.type_of(column)), false))
    }

    // ---- Aggregates ----

    /// What an aggregate becomes, calculated from the new ones. `can_be_empty` says whether there can be a group without any rows.
    fn aggregate(&self, aggregate: &Aggregate, can_be_empty: bool) -> Option<Expr> {
        // It's also null if all rows are ones without a match.
        let or_zero = |sum: Expr| if can_be_empty || self.tables.can_be_missing { Expr::case(sum.clone().is_null(), Expr::constant(0, Type::Int64), sum) } else { sum };
        Some(match aggregate {
            Aggregate::CountRows => or_zero(self.total(Aggregate::Sum(self.times()))),
            Aggregate::Count(value) => or_zero(self.total(Aggregate::Sum(self.count(value)?))),
            Aggregate::Sum(value) => self.sum(value, &Expr::clone)?,
            Aggregate::Average(value) => {
                // The sum may need more than 64 bits, and decimals can get 128.
                let as_decimal = |value: &Expr| if let Type::Int32 | Type::Int64 = value.ty { value.clone().cast(Type::Decimal { digits: types::MAX_DIGITS, scale: 0 }) } else { value.clone() };
                let (sum, count) = (self.sum(value, &as_decimal)?, self.total(Aggregate::Sum(self.count(value)?)));
                average(sum, count)
            }
            Aggregate::Min(value) | Aggregate::Max(value) | Aggregate::Bits { of: value, is_xor: false } if self.is_own(value) => {
                let partial = self.of_groups(aggregate.clone(), value, self.without_row(value))?;
                self.total(aggregate.map(&|_| partial.clone()))
            }
            // Groups come in any order, but the rows of a table don't.
            aggregate if aggregate.depends_on_order() && aggregate.exprs().into_iter().any(|expr| !expr.column_numbers().is_disjoint(&self.own)) => return None,
            // How often a row comes makes no difference for these.
            aggregate if !aggregate.counts_rows() => self.total(aggregate.map(&|expr| self.moved(expr))),
            _ => return None,
        })
    }

    /// A column of the groups after the join.
    fn total(&self, aggregate: Aggregate) -> Expr {
        let ty = aggregate.ty();
        let mut all = self.aggregates.borrow_mut();
        let position = all.iter().position(|other| *other == aggregate).unwrap_or(all.len());
        if position == all.len() {
            all.push(aggregate);
        }
        Expr::column(self.keys + position, ty)
    }

    /// How many rows a group stands for. If there's none, that's a row of the others without a match.
    fn times(&self) -> Expr {
        let rows = self.partial(Aggregate::CountRows);
        if self.tables.can_be_missing { Expr::case(rows.clone().is_null(), Expr::constant(1, Type::Int64), rows) } else { rows }
    }

    /// Something about these tables where an outer join has no row of them.
    fn without_row(&self, value: &Expr) -> Expr {
        let nothing = |column: usize| if self.present.contains(&column) { Expr::constant(0, Type::Boolean) } else { Expr::null(self.numbering.type_of(column)) };
        value.with_columns(&nothing).simplified(&|_| Bounds::UNKNOWN)
    }

    /// An aggregate of a value of these tables, for each group. `alone` is what a row of the others has if there's no group for it, as in `sum(coalesce(b.x, 5))`.
    fn of_groups(&self, aggregate: Aggregate, value: &Expr, alone: Expr) -> Option<Expr> {
        let partial = self.partial(aggregate);
        if !self.tables.can_be_missing || self.is_before_join(value) {
            return Some(partial);
        }
        let alone = types::cast(alone, partial.ty).ok()?;
        Some(Expr::case(self.partial(Aggregate::CountRows).is_null(), alone, partial))
    }

    fn sum_of_groups(&self, value: &Expr, typed: &dyn Fn(&Expr) -> Expr) -> Option<Expr> {
        self.of_groups(Aggregate::Sum(typed(value)), value, typed(&self.without_row(value)))
    }

    /// 1 if something isn't null.
    fn presence(value: Expr, otherwise: Expr) -> Expr {
        Expr::case(value.is_null(), otherwise, Expr::constant(1, Type::Int64))
    }

    /// For how many of these rows something isn't null.
    fn count(&self, value: &Expr) -> Option<Expr> {
        let zero = || Expr::constant(0, Type::Int64);
        // Neither a sum nor a product is null if none of its parts is.
        let mut parts = vec![];
        parts_of(value, &mut parts);
        let parts: Vec<&Expr> = parts.into_iter().filter(|part| self.can_be_null(part)).collect();
        let (own, others): (Vec<&Expr>, Vec<&Expr>) = parts.into_iter().partition(|part| self.is_own(part));
        let own = match own[..] {
            [] => None,
            [own] => Some(own.clone()),
            _ => own.into_iter().map(|part| Grouped::presence(part.clone(), Expr::null(Type::Int64))).reduce(|a, b| Expr::arithmetic(Arithmetic::Multiply, a, b, Type::Int64)),
        };
        let count = match own {
            Some(own) => self.of_groups(Aggregate::Count(own.clone()), &own, Grouped::presence(self.without_row(&own), zero()))?,
            None => self.times(),
        };
        Some(others.into_iter().fold(count, |count, other| Expr::arithmetic(Arithmetic::Multiply, count, Grouped::presence(self.moved(other), zero()), Type::Int64)))
    }

    /// Whether something can be null in a pair of rows.
    fn can_be_null(&self, value: &Expr) -> bool {
        let can_miss = |column: &usize| {
            let owner = self.numbering.owner(*column);
            self.own.contains(column) && self.tables.can_be_missing || self.tables.part.can_miss(owner) || self.tables.others.can_miss(owner)
        };
        value.bounds(&|column| self.known[column].bounds).nullable || value.column_numbers().iter().any(can_miss)
    }

    /// The sum of something. Each part of what's added up can get another type first. `None` if that's not possible.
    fn sum(&self, value: &Expr, typed: &dyn Fn(&Expr) -> Expr) -> Option<Expr> {
        match value.ty {
            Type::Int32 | Type::Int64 | Type::Decimal { .. } | Type::Float64 => {}
            // These can only be added up.
            Type::Interval(_) if self.is_before_join(value) => {}
            _ => return None,
        }
        let mut terms = vec![];
        terms_of(value, false, &mut terms);
        if terms.len() == 1 || self.is_own(value) || value.column_numbers().is_disjoint(&self.own) {
            return Some(self.total(Aggregate::Sum(self.to_add(value, typed)?)));
        }
        // `sum(a + b)` is `sum(a) + sum(b)`, where only rows count that have both.
        let mut all = None;
        for (number, (is_negative, term)) in terms.iter().enumerate() {
            let others = terms.iter().enumerate().filter(|(other, (_, term))| *other != number && self.can_be_null(term));
            let of_term = others.map(|(_, (_, other))| Grouped::presence((*other).clone(), Expr::null(Type::Int64))).try_fold((*term).clone(), product)?;
            let total = self.total(Aggregate::Sum(self.to_add(&of_term, typed)?));
            all = Some(match all {
                None if *is_negative => types::negative(total).ok()?,
                None => total,
                Some(before) => types::arithmetic(if *is_negative { Arithmetic::Subtract } else { Arithmetic::Add }, before, total).ok()?,
            });
        }
        all
    }

    /// What has to be added up for each pair of a row and a group.
    fn to_add(&self, value: &Expr, typed: &dyn Fn(&Expr) -> Expr) -> Option<Expr> {
        match Factors::of(value, self) {
            Some(Factors { own: Some(own), others: None }) => self.sum_of_groups(&own, typed),
            Some(Factors { own: Some(own), others: Some(others) }) => {
                let others = self.moved(&others);
                let sum = product(self.sum_of_groups(&own, typed)?, others.clone())?;
                if !value.ty.is_float() {
                    return Some(sum);
                }
                // Infinity times 0 is NaN, and so are infinities with both signs. That gets lost if these values are added up first.
                let zero = types::float(0.0, Type::Float64);
                let [least, largest] = [Aggregate::Min(own.clone()), Aggregate::Max(own)].map(|aggregate| self.partial(aggregate));
                let has_both = types::compare(Comparison::Le, least, zero.clone()).ok()?.and(types::compare(Comparison::Ge, largest, zero).ok()?);
                Some(Expr::case(has_both.and(types::is_finite(others).negated()), types::float(f64::NAN, Type::Float64), sum))
            }
            // Of a float, it's about its value, so it makes no difference how it looks.
            _ => product(typed(&self.moved(value)), self.times()),
        }
    }
}

/// The average of some values, given their sum and how many they are.
pub(super) fn average(sum: Expr, count: Expr) -> Expr {
    let float = |number: Expr| if number.ty.is_float() { number } else { number.convert(Type::Float64) };
    // As for any average, the point of a decimal is only put in at the end.
    let (scale, sum) = match sum.ty {
        Type::Decimal { scale, .. } => (scale, float(sum.cast(Type::Int64))),
        Type::LargeDecimal { digits, scale } => (scale, sum.as_text(Type::LargeDecimal { digits, scale: 0 }).large_to_float()),
        _ => return Expr::float_arithmetic(Arithmetic::Divide, float(sum), float(count)),
    };
    let unit = types::float(10f64.powi(scale as i32), Type::Float64);
    let units = if scale == 0 { float(count) } else { Expr::float_arithmetic(Arithmetic::Multiply, float(count), unit) };
    Expr::float_arithmetic(Arithmetic::Divide, sum, units)
}

/// What's added up in a sum of exact numbers, and whether it's subtracted. Floats would lose digits if it's done in another order.
fn terms_of<'e>(value: &'e Expr, is_negative: bool, all: &mut Vec<(bool, &'e Expr)>) {
    match &value.kind {
        ExprKind::Arithmetic { op: op @ (Arithmetic::Add | Arithmetic::Subtract), left, right } if [value, left, right].iter().all(|part| matches!(part.ty, Type::Int32 | Type::Int64 | Type::Decimal { .. })) => {
            terms_of(left, is_negative, all);
            terms_of(right, is_negative != (*op == Arithmetic::Subtract), all);
        }
        _ => all.push((is_negative, value)),
    }
}

/// What a sum or a product is made of, which is null exactly if one of these is.
fn parts_of<'e>(value: &'e Expr, all: &mut Vec<&'e Expr>) {
    match &value.kind {
        ExprKind::Arithmetic { op: Arithmetic::Add | Arithmetic::Subtract | Arithmetic::Multiply, left, right } | ExprKind::FloatArithmetic { op: Arithmetic::Add | Arithmetic::Subtract | Arithmetic::Multiply, left, right } => {
            parts_of(left, all);
            parts_of(right, all);
        }
        _ => all.push(value),
    }
}

/// A value as a product of something about the tables that are grouped, and something about all others.
struct Factors {
    own: Option<Expr>,
    others: Option<Expr>,
}

impl Factors {
    /// `None` if a part of it is about both.
    fn of(value: &Expr, grouped: &Grouped) -> Option<Factors> {
        if grouped.is_own(value) {
            return Some(Factors { own: Some(value.clone()), others: None });
        }
        if value.column_numbers().is_disjoint(&grouped.own) {
            return Some(Factors { own: None, others: Some(value.clone()) });
        }
        let (ExprKind::Arithmetic { op: Arithmetic::Multiply, left, right } | ExprKind::FloatArithmetic { op: Arithmetic::Multiply, left, right }) = &value.kind else { return None };
        let [left, right] = [left, right].map(|side| Factors::of(side, grouped));
        let (left, right) = (left?, right?);
        let both = |left: Option<Expr>, right: Option<Expr>| match (left, right) {
            (Some(left), Some(right)) => product(left, right).map(Some),
            (left, right) => Some(left.or(right)),
        };
        Some(Factors { own: both(left.own, right.own)?, others: both(left.others, right.others)? })
    }
}

/// The product of two numbers, if it can be calculated.
fn product(left: Expr, right: Expr) -> Option<Expr> {
    types::arithmetic(Arithmetic::Multiply, left, right).ok()
}

impl JoinTree {
    /// Whether some of these tables are connected by anything else than what has to be the same in both.
    fn compares_pairs(&self, tables: &BTreeSet<usize>, numbering: &Numbering) -> bool {
        let of = |expr: &Expr| expr.column_numbers().into_iter().map(|column| numbering.owner(column)).filter(|input| tables.contains(input)).collect::<BTreeSet<usize>>();
        let is_key = |condition: &Expr| matches!(&equal_sides(condition)[..], [sides] if sides.iter().all(|side| of(side).len() == 1));
        self.exprs().into_iter().flat_map(Expr::conjuncts).any(|condition| of(condition).len() > 1 && !is_key(condition))
    }

    /// All tables that could be grouped, together with those that only connect them with nothing else.
    fn to_group(&self, numbering: &Numbering) -> Vec<Tables> {
        match self {
            JoinTree::Table(_) => vec![],
            // A filter above something else.
            JoinTree::Inner { parts, on } if parts.len() == 1 => {
                let around = |others: JoinTree| JoinTree::Inner { parts: vec![others], on: on.clone() };
                parts[0].to_group(numbering).into_iter().map(|tables| Tables { others: around(tables.others), ..tables }).collect()
            }
            JoinTree::Inner { parts, .. } if parts.iter().any(|part| matches!(part, JoinTree::Inner { .. })) => {
                let JoinTree::Inner { on, .. } = self else { unreachable!("it's one of these") };
                flat(parts.clone(), conditions_of(on)).to_group(numbering)
            }
            JoinTree::Inner { parts, on } => {
                let mut all: Vec<Tables> = parts.iter().enumerate().flat_map(|(number, part)| {
                    let around = move |others: JoinTree| {
                        let mut parts = parts.clone();
                        parts[number] = others;
                        JoinTree::Inner { parts, on: on.clone() }
                    };
                    part.to_group(numbering).into_iter().map(move |tables| Tables { others: around(tables.others), ..tables })
                }).collect();
                all.extend(parts_to_group(parts, on, numbering).into_iter().map(|group| {
                    let (tree, _) = JoinTree::with_some_first(parts, on, numbering, &|part| group.contains(&part));
                    let JoinTree::Inner { mut parts, on } = tree else { unreachable!("it's still an inner join") };
                    let part = std::mem::replace(&mut parts[0], JoinTree::Table(GROUPED));
                    Tables { part, others: JoinTree::Inner { parts, on }, can_be_missing: false }
                }));
                all
            }
            JoinTree::Other { kind, left, right, on } => {
                let with = |left: JoinTree, right: JoinTree, on: Option<Expr>| JoinTree::Other { kind: kind.clone(), left: Box::new(left), right: Box::new(right), on };
                let is_missing = kind.keeps_right();
                let mut all: Vec<Tables> = left.to_group(numbering);
                all.push(Tables { part: (**left).clone(), others: JoinTree::Table(GROUPED), can_be_missing: false });
                all.iter_mut().for_each(|tables| {
                    let others = std::mem::take(&mut tables.others);
                    (tables.others, tables.can_be_missing) = (with(others, (**right).clone(), on.clone()), tables.can_be_missing || is_missing);
                });
                // For all others, only one match counts, or none.
                if let JoinKind::Left | JoinKind::Full = kind {
                    let inner = right.to_group(numbering).into_iter();
                    all.extend(inner.map(|tables| Tables { others: with((**left).clone(), tables.others, on.clone()), can_be_missing: true, ..tables }));
                    // What's only about the right side decides which of its rows are there.
                    let columns: BTreeSet<usize> = right.tables().into_iter().flat_map(|input| numbering.columns_of(input)).collect();
                    let is_own = |condition: &Expr| *kind == JoinKind::Left && !condition.is_fallible() && !condition.columns().is_empty() && condition.column_numbers().is_subset(&columns);
                    let (own, on): (Vec<Expr>, Vec<Expr>) = conditions_of(on).into_iter().partition(is_own);
                    let part = own.into_iter().fold((**right).clone(), JoinTree::filtered);
                    all.push(Tables { part, others: with((**left).clone(), JoinTree::Table(GROUPED), on.into_iter().reduce(Expr::and)), can_be_missing: true });
                }
                all
            }
        }
    }
}

/// Which parts of an inner join could be grouped: each single one, and all that are only connected with the others by something that has to be the same in this one.
fn parts_to_group(parts: &[JoinTree], on: &Option<Expr>, numbering: &Numbering) -> BTreeSet<BTreeSet<usize>> {
    let columns = JoinTree::columns_of_parts(parts, numbering);
    let parts_of = |expr: &Expr| -> BTreeSet<usize> { (0..parts.len()).filter(|part| !columns[*part].is_disjoint(&expr.column_numbers())).collect() };
    // What has to be the same in several of them, and everything else that connects some.
    let (mut same, mut connecting): (Vec<(Vec<Expr>, BTreeSet<usize>)>, Vec<BTreeSet<usize>>) = (vec![], vec![]);
    for condition in conditions_of(on) {
        let of = parts_of(&condition);
        match &equal_sides(&condition)[..] {
            [sides] if of.len() == 2 && sides.iter().all(|side| parts_of(side).len() == 1) => {
                let (with, without): (Vec<_>, Vec<_>) = same.into_iter().partition(|(values, _)| sides.iter().any(|side| values.contains(side)));
                let (mut values, mut tables) = (sides.to_vec(), of);
                for (more, of_more) in with {
                    values.extend(more);
                    tables.extend(of_more);
                }
                same = without;
                same.push((values, tables));
            }
            _ => connecting.push(of),
        }
    }
    let mut all: BTreeSet<BTreeSet<usize>> = (0..parts.len()).map(|part| BTreeSet::from([part])).collect();
    for (number, (_, tables)) in same.iter().enumerate() {
        let mut without = Groups::new(parts.len());
        same.iter().enumerate().filter(|(other, _)| *other != number).map(|(_, (_, tables))| tables).chain(&connecting).for_each(|of| without.connect(of.iter().copied()));
        for part in tables {
            let group: BTreeSet<usize> = (0..parts.len()).filter(|other| without.of(*other) == without.of(*part)).collect();
            if tables.intersection(&group).count() == 1 {
                all.insert(group);
            }
        }
    }
    all.retain(|group| group.len() < parts.len());
    all
}
