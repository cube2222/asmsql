//! A statement as several queries, where later ones read the results of others.
//!
//! ```text
//! SELECT k, n FROM (SELECT k, count(*) AS n FROM t GROUP BY k LIMIT 10) WHERE n > (SELECT avg(x) FROM u)
//!
//! first:   SELECT avg(x) FROM u                          its value becomes a constant
//! query 0: SELECT k, count(*) FROM t GROUP BY k LIMIT 10
//! query 1: SELECT k, n FROM <query 0> WHERE n > 5.5      the result of the statement
//! ```
//!
//! The front end makes a query for each subquery that can't be merged into the one around it. This finds out which of them can do
//! without storing their result, and which columns nobody needs.

use crate::{Aggregate, Expr, ExprKind, JoinInput, KeySet, Plan, Schema, Type, WindowFunction, plan::{columns_of_keys, with_sorted_texts}};
use std::{
    collections::{BTreeSet, HashMap, HashSet},
    ops::Range,
    sync::Arc,
};

/// What tells subqueries apart: where they are in the statement, as a line and a column.
pub type SubqueryId = (usize, usize);

#[derive(Debug, PartialEq)]
pub struct Program {
    /// Each of them only reads the results of others before it.
    pub queries: Vec<Query>,
    /// The number of the one whose result is the statement's.
    pub root: usize,
    /// What has to run before the root can be compiled. Once their results are known, there's a new program.
    pub first: Vec<First>,
}

#[derive(Debug, PartialEq)]
pub struct Query {
    pub plan: Plan,
    /// The names of its columns, also of those that nobody needs.
    pub names: Vec<String>,
    /// Which of these its plan really makes.
    pub outputs: Vec<usize>,
    /// How many others read its result.
    pub uses: usize,
    /// If its result can be needed by a later program as well.
    pub shared: Option<SubqueryId>,
    /// If only some rows of each group are needed.
    pub first_of_each: Option<FirstOfEach>,
    /// Whether the last column isn't a part of the result, but says how many times each row comes.
    pub is_repeated: bool,
    /// If it calculates more than what's needed, so that it may fail for no reason. Then the subquery has to run in another way, see
    /// [`Known::failed`].
    pub can_fail_without_reason: Option<SubqueryId>,
}

/// A limit for all rows that have the same values in the last columns of the result. They come after each other.
#[derive(Clone, Copy, Debug, PartialEq)]
pub struct FirstOfEach {
    /// How many columns that are.
    pub columns: usize,
    pub offset: usize,
    pub rows: Option<usize>,
}

/// Where the rows of a table come from.
#[derive(Clone, Debug, PartialEq)]
pub enum Origin {
    /// By its number in the statement.
    Table(usize),
    /// The result of another query in the program, by its number.
    Query(usize),
    /// The rows of several queries, one after the other. All of them have the same types.
    Union { queries: Vec<usize>, compared: Option<Compared> },
    /// The result of a plan that nothing else needs. It runs first, and its rows are stored.
    Plan(Box<Plan>),
    /// A result from an earlier program.
    Known(SubqueryId),
    /// Rows that are a part of the statement.
    Constants(Arc<Constants>),
    /// The rows that a join returns, for what comes after it. They only exist while it runs.
    Joined,
}

/// Which rows of two queries make a difference, for `INTERSECT` and `EXCEPT`. Going by all of their columns but the first one, which only says
/// which query a row is from.
#[derive(Clone, Copy, Debug, PartialEq)]
pub enum Compared {
    /// Those of the second query only do if the first one has the same.
    WithFirst,
    /// That goes for both.
    WithEachOther,
}

/// The rows of `VALUES`. A query without a table has a single one without columns.
#[derive(Debug, PartialEq)]
pub struct Constants {
    pub rows: usize,
    /// For each of them, the values of all rows. They are constants or null.
    pub columns: Vec<Vec<Expr>>,
}

impl Constants {
    /// A single row without columns, and what that's like as a table.
    pub fn row() -> (Origin, Schema) {
        let schema = Schema { most_rows: 1, estimated_rows: 1, columns: vec![], unsupported: vec![] };
        (Origin::Constants(Arc::new(Constants { rows: 1, columns: vec![] })), schema)
    }
}

/// A query that has to run first.
#[derive(Debug, PartialEq)]
pub struct First {
    pub query: usize,
    pub subquery: SubqueryId,
    pub wanted: Wanted,
    /// Whether it doesn't need the value of another one.
    pub is_ready: bool,
}

/// What a query is needed for.
#[derive(Clone, Copy, Debug, PartialEq)]
pub enum Wanted {
    /// The value of its only row, or null without any. Fails if there are more.
    Value,
    /// Whether there's a row.
    Exists,
}

/// What's known about subqueries that ran already.
#[derive(Debug, Default)]
pub struct Known {
    /// Their values as constants.
    pub values: HashMap<SubqueryId, Expr>,
    /// Results that are still there, with the columns that these have.
    pub results: HashMap<SubqueryId, Schema>,
    /// Those that failed when they ran for all of their keys. They only run for the ones that outer rows have then.
    pub failed: HashSet<SubqueryId>,
    /// Whether all of them should do that. For tests.
    pub all_failed: bool,
    /// Tables of the statement for which it's faster to store some rows than to read them again, by their number.
    pub slow_tables: HashSet<usize>,
}

impl Origin {
    /// The numbers of the queries that have to run before this can be read.
    pub fn queries(&self) -> &[usize] {
        match self {
            Origin::Query(number) => std::slice::from_ref(number),
            Origin::Union { queries, .. } => queries,
            _ => &[],
        }
    }
}

impl Query {
    pub fn new(plan: Plan, names: Vec<String>) -> Self {
        Query { plan, outputs: (0..names.len()).collect(), names, uses: 0, shared: None, first_of_each: None, is_repeated: false, can_fail_without_reason: None }
    }

    /// What its plan returns.
    pub fn columns(&self) -> &[Expr] {
        let Plan::Project { columns, .. } = &self.plan else { unreachable!("the front end picks columns at the end") };
        columns
    }

    /// Returns something else for each row.
    pub fn set_columns(&mut self, new: Vec<Expr>, names: Vec<String>) {
        let Plan::Project { columns, .. } = &mut self.plan else { unreachable!("the front end picks columns at the end") };
        *columns = new;
        self.outputs = (0..names.len()).collect();
        self.names = names;
    }

    /// Of the columns that its plan makes.
    pub fn types(&self) -> Vec<Type> {
        self.columns().iter().map(|column| column.ty).collect()
    }

    /// Whether everything is known that it needs, apart from the results of other queries.
    fn is_complete(&self) -> bool {
        let is_known = |expr: &Expr| expr.find(|part| part.kind == ExprKind::Unknown).is_empty();
        let are_known = |(origin, _): &(&Origin, &Schema)| if let Origin::Constants(rows) = origin { rows.columns.iter().flatten().all(is_known) } else { true };
        self.plan.exprs().into_iter().all(is_known) && self.plan.tables().iter().all(are_known)
    }
}

impl Program {
    /// `queries` can have some that aren't needed.
    pub fn new(mut queries: Vec<Query>, root: usize, first: Vec<First>) -> Self {
        let mut uses = vec![0; queries.len()];
        for (origin, _) in queries.iter().flat_map(|query| query.plan.tables()) {
            origin.queries().iter().for_each(|number| uses[*number] += 1);
        }
        for number in 0..queries.len() {
            let Plan::Scan { origin: Origin::Query(inner), .. } = *queries[number].plan.source() else { continue };
            // What several ones read is only calculated once.
            if uses[inner] == 1
                && queries[inner].shared.is_none()
                && queries[inner].first_of_each.is_none()
                && !queries[inner].is_repeated
                && let Some(plan) = queries[number].plan.over(&queries[inner].plan)
            {
                queries[number].plan = plan;
            }
        }
        let mut program = Program { queries, root, first };
        program.remove_unused();
        for number in 0..program.first.len() {
            program.first[number].is_ready = program.can_run(program.first[number].query);
        }
        program
    }

    /// Goes backwards from what's needed in the end.
    fn remove_unused(&mut self) {
        let mut used: Vec<Option<BTreeSet<usize>>> = vec![None; self.queries.len()];
        let mut uses = vec![0; self.queries.len()];
        for number in self.first.iter().map(|first| first.query).chain([self.root]) {
            used[number] = Some((0..self.queries[number].names.len()).collect());
        }
        for number in (0..self.queries.len()).rev() {
            let query = &mut self.queries[number];
            // Nothing asks for the others.
            let Some(mut outputs) = used[number].take() else { continue };
            if let Some(FirstOfEach { columns, .. }) = query.first_of_each {
                outputs.extend(query.names.len() - columns..query.names.len());
            }
            if query.is_repeated {
                outputs.insert(query.names.len() - 1);
            }
            let columns = query.plan.keep_columns(&outputs);
            query.outputs = outputs.into_iter().collect();
            query.uses = uses[number];
            for (number, range) in query.plan.queries() {
                uses[number] += 1;
                used[number].get_or_insert_default().extend(columns.range(range.clone()).map(|column| column - range.start));
            }
        }
    }

    /// Whether everything is known for a query, and for all others that it needs.
    fn can_run(&self, number: usize) -> bool {
        let query = &self.queries[number];
        let needed = |origin: &Origin| origin.queries().iter().all(|number| self.can_run(*number));
        query.is_complete() && query.plan.tables().into_iter().all(|(origin, _)| needed(origin))
    }
}

impl Plan {
    /// The queries whose results it reads, each with the numbers of its columns.
    fn queries(&self) -> Vec<(usize, Range<usize>)> {
        let widths: Vec<usize> = match self.source() {
            Plan::Join { inputs, .. } => inputs.iter().map(|input| input.width()).collect(),
            _ => self.tables().iter().map(|(_, schema)| schema.columns.len()).collect(),
        };
        let starts = widths.iter().scan(0, |next, width| Some(std::mem::replace(next, *next + width)));
        let ranges: Vec<Range<usize>> = starts.zip(&widths).map(|(start, width)| start..start + width).collect();
        let origin = |number: usize| match self.source() {
            Plan::Scan { origin, .. } => Some(origin),
            Plan::Join { inputs, .. } if let JoinInput::Table { origin, .. } = &inputs[number] => Some(origin),
            _ => None,
        };
        let queries = |number: usize| origin(number).map_or(&[][..], |origin| origin.queries());
        ranges.into_iter().enumerate().flat_map(|(number, range)| queries(number).iter().map(move |query| (*query, range.clone()))).collect()
    }

    /// What's below an operator that isn't the start.
    fn into_input(self) -> Plan {
        match self {
            Plan::Scan { .. } | Plan::Join { .. } => unreachable!("nothing is below a table"),
            Plan::Filter { input, .. } | Plan::Aggregate { input, .. } | Plan::Window { input, .. } | Plan::Sort { input, .. } | Plan::Limit { input, .. } | Plan::Project { input, .. } => *input,
        }
    }

    /// The same rows, but only those for which some conditions are true. They are about these of its columns. If that's not possible
    /// before a limit, it stays the same.
    pub fn with_conditions(&self, conditions: &[Expr]) -> Plan {
        let Plan::Project { input, .. } = self else { unreachable!("the front end picks columns at the end") };
        match conditions.iter().cloned().reduce(Expr::and) {
            Some(condition) if !matches!(**input, Plan::Limit { .. }) => self.clone().with_condition(condition),
            _ => self.clone(),
        }
    }

    /// The same query, but instead of reading the result of another one, both of them together. `None` if that has to be stored in
    /// between.
    ///
    /// A plan has the form `[Filter] [Aggregate [Filter]]... [Window [Filter] | Sort] [Limit] Project` over its tables, and so does the result.
    fn over(&self, inner: &Plan) -> Option<Plan> {
        let Plan::Project { input, columns } = inner else { unreachable!("the front end picks columns at the end") };
        let of_inner = |expr: &Expr| expr.with_columns(&|number| columns[number].clone());
        let mut below = (**input).clone();
        let mut above = operators(self);
        let only_picks = |operator: &Plan| matches!(operator, Plan::Limit { .. } | Plan::Project { .. });
        let (mut limit, mut sort) = (None, None);
        if let Plan::Limit { offset, rows, .. } = below {
            // Which rows these are is decided before anything else.
            if !above.iter().all(|operator| only_picks(operator)) {
                return None;
            }
            limit = Some((offset, rows));
            below = below.into_input();
        }
        if let Plan::Sort { ref keys, .. } = below {
            let keeps_order = above.iter().all(|operator| only_picks(operator) || matches!(operator, Plan::Filter { .. }));
            sort = (keeps_order || limit.is_some()).then(|| keys.clone());
            below = below.into_input();
        }
        if operators(&below).iter().any(|operator| matches!(operator, Plan::Window { .. })) {
            return if limit.is_none() { below.window_with(&above, columns) } else { None };
        }
        // Values that are sorted have to come from a table.
        let sorts_values = |operator: &&Plan| matches!(operator, Plan::Aggregate { aggregates, sets, .. } if with_sorted_texts(aggregates, sets).iter().any(Aggregate::sorts_values));
        if above.iter().any(sorts_values) && operators(&below).iter().any(|operator| matches!(operator, Plan::Aggregate { .. })) {
            return None;
        }
        let mut plan = below;
        if let Some(Plan::Filter { predicate, .. }) = above.first() {
            plan = plan.with_condition(of_inner(predicate));
            above.remove(0);
        }
        if let Some(keys) = sort {
            plan = Plan::Sort { input: Box::new(plan), keys, first_of_each: None };
        }
        if let Some((mut offset, mut rows)) = limit {
            if let Some(Plan::Limit { offset: skipped, rows: most, .. }) = above.first() {
                rows = rows.map(|rows| rows.saturating_sub(*skipped)).into_iter().chain(*most).min();
                offset = offset.saturating_add(*skipped);
                above.remove(0);
            }
            plan = Plan::Limit { input: Box::new(plan), offset, rows };
        }
        // Up to the first one that has columns of its own.
        let mut is_inner = true;
        for operator in above {
            plan = if is_inner { operator.again(plan, &of_inner) } else { operator.again(plan, &Expr::clone) };
            is_inner &= !operator.has_own_columns();
        }
        Some(plan)
    }

    /// Window functions, which may have a filter, together with what comes after them. `columns` are the ones of the query that they are in.
    fn window_with(self, above: &[&Plan], columns: &[Expr]) -> Option<Plan> {
        let of_window = |expr: &Expr| expr.with_columns(&|number| columns[number].clone());
        let (plan, above) = match above {
            [Plan::Filter { predicate, .. }, above @ ..] => (self.with_condition(of_window(predicate)), above),
            above => (self, above),
        };
        let (limit, outputs) = match above {
            [Plan::Project { columns, .. }] => (None, columns),
            [limit @ Plan::Limit { .. }, Plan::Project { columns, .. }] => (Some(limit), columns),
            _ => return None,
        };
        let mut outputs: Vec<Expr> = outputs.iter().map(of_window).collect();
        let (mut condition, window) = match plan {
            Plan::Filter { input, predicate } => (Some(predicate), *input),
            window => (None, window),
        };
        let Plan::Window { input, kept, keys, functions } = window else { unreachable!("it's a window, maybe with a filter") };
        // Whatever isn't about the functions is calculated from their input, because some functions of text need batches of a table for that.
        let mut others: Vec<Expr> = vec![];
        for expr in outputs.iter().chain(&condition) {
            for part in expr.find(|part| part.column_numbers().iter().all(|number| *number < kept.len())) {
                if !part.columns().is_empty() && !others.contains(part) {
                    others.push(part.clone());
                }
            }
        }
        let separate = |expr: &Expr| expr.replaced(&|part| match others.iter().position(|other| other == part) {
            Some(number) => Some(Expr::column(number, part.ty)),
            None => if let ExprKind::Column(number) = part.kind { Some(Expr::column(others.len() + number - kept.len(), part.ty)) } else { None },
        });
        for expr in outputs.iter_mut().chain(&mut condition) {
            *expr = separate(expr);
            if expr.needs_table() {
                return None;
            }
        }
        let kept = others.iter().map(|expr| expr.with_columns(&|number| kept[number].clone())).collect();
        let window = Plan::Window { input, kept, keys, functions }.filtered(condition);
        let input = match limit {
            Some(limit) => limit.again(window, &Expr::clone),
            None => window,
        };
        Some(Plan::Project { input: Box::new(input), columns: outputs })
    }

    /// The same operator over another input, and with other expressions.
    pub(crate) fn again(&self, input: Plan, change: &dyn Fn(&Expr) -> Expr) -> Plan {
        let input = Box::new(input);
        let all = |exprs: &[Expr]| exprs.iter().map(change).collect();
        match self {
            Plan::Scan { .. } | Plan::Join { .. } => unreachable!("they don't have an input"),
            Plan::Filter { predicate, .. } => Plan::Filter { input, predicate: change(predicate) },
            Plan::Aggregate { keys, sets, aggregates, .. } => {
                Plan::Aggregate { input, keys: all(keys), sets: sets.clone(), aggregates: aggregates.iter().map(|aggregate| aggregate.map(change)).collect() }
            }
            Plan::Window { kept, keys, functions, .. } => {
                let functions = functions.iter().map(|function| function.map(change)).collect();
                Plan::Window { input, kept: all(kept), keys: keys.iter().map(|key| key.map(change)).collect(), functions }
            }
            Plan::Sort { keys, first_of_each, .. } => Plan::Sort { input, keys: keys.iter().map(|key| key.map(change)).collect(), first_of_each: *first_of_each },
            Plan::Limit { offset, rows, .. } => Plan::Limit { input, offset: *offset, rows: *rows },
            Plan::Project { columns, .. } => Plan::Project { input, columns: all(columns) },
        }
    }

    /// The same where the columns of the table have numbers that are larger by this.
    pub(crate) fn moved(&self, by: usize) -> Plan {
        let moved = |expr: &Expr| expr.map_columns(&|number| number + by);
        let (mut plan, mut is_about_table) = (self.source().clone(), true);
        for operator in operators(self) {
            plan = if is_about_table { operator.again(plan, &moved) } else { operator.again(plan, &Expr::clone) };
            is_about_table &= !operator.has_own_columns();
        }
        plan
    }

    /// Only the rows for which this is true as well. It's for the columns of the plan, which has no limit. What it says about the keys
    /// of groups is checked before grouping.
    fn with_condition(self, condition: Expr) -> Plan {
        match self {
            Plan::Limit { .. } => unreachable!("a limit comes first"),
            Plan::Sort { input, keys, first_of_each } => Plan::Sort { input: Box::new(input.with_condition(condition)), keys, first_of_each },
            Plan::Project { input, columns } => {
                let condition = condition.with_columns(&|number| columns[number].clone());
                Plan::Project { input: Box::new(input.with_condition(condition)), columns }
            }
            Plan::Filter { input, predicate } if input.has_own_columns() => input.with_condition(predicate.and(condition)),
            Plan::Filter { input, predicate } => input.filtered(Some(predicate.and(condition))),
            Plan::Aggregate { input, keys, sets, aggregates } => {
                let sets = sets_that_pass(sets, keys.len(), &condition);
                // Without keys, there's a group even if there are no rows.
                let is_in_all_sets = |number: &usize| *number < keys.len() && sets.iter().all(|set| set.contains(number));
                let is_about_keys = |part: &&Expr| !keys.is_empty() && !part.is_fallible() && part.column_numbers().iter().all(is_in_all_sets);
                let (before, after): (Vec<&Expr>, Vec<&Expr>) = condition.conjuncts().into_iter().partition(is_about_keys);
                let before = before.into_iter().map(|part| part.with_columns(&|number| keys[number].clone())).reduce(Expr::and);
                let after = after.into_iter().cloned().reduce(Expr::and);
                let input = match before {
                    Some(before) => input.with_condition(before),
                    None => *input,
                };
                Plan::Aggregate { input: Box::new(input), keys, sets, aggregates }.filtered(after)
            }
            Plan::Window { .. } => {
                // Whole partitions can go away before.
                let (before, after): (Vec<Option<Expr>>, Vec<Expr>) = condition.conjuncts().into_iter().map(|part| (self.about_partitions(part).filter(|_| !part.is_fallible()), part.clone())).unzip();
                let after = after.into_iter().zip(&before).filter(|(_, before)| before.is_none()).map(|(part, _)| part).reduce(Expr::and);
                let Plan::Window { input, kept, keys, functions } = self else { unreachable!("it's a window") };
                let input = match before.into_iter().flatten().reduce(Expr::and) {
                    Some(before) => Box::new(input.with_condition(before)),
                    None => input,
                };
                Plan::Window { input, kept, keys, functions }.filtered(after)
            }
            Plan::Scan { .. } | Plan::Join { .. } => self.filtered(Some(condition)),
        }
    }

    /// An expression about the columns of window functions, in terms of their input. `None` unless it has the same value in all rows of each
    /// partition.
    pub(crate) fn about_partitions(&self, expr: &Expr) -> Option<Expr> {
        let Plan::Window { kept, keys, functions, .. } = self else { unreachable!("it's a window") };
        let partition = functions.iter().map(|function| function.partition).min().unwrap_or(0);
        let partition: Vec<Expr> = keys[..partition].iter().map(|key| key.expr.clone()).collect();
        let expr = expr.column_numbers().iter().all(|number| *number < kept.len()).then(|| expr.with_columns(&|number| kept[number].clone()))?;
        (!expr.columns().is_empty() && expr.in_terms_of(&partition).is_some()).then_some(expr)
    }

    /// Removes the columns of the result that aren't among these, and all aggregates that aren't needed anymore. Returns which columns
    /// of the tables still are.
    pub(crate) fn keep_columns(&mut self, outputs: &BTreeSet<usize>) -> BTreeSet<usize> {
        let Plan::Project { input, columns } = self else { unreachable!("the front end picks columns at the end") };
        let mut number = 0;
        columns.retain(|_| {
            number += 1;
            outputs.contains(&(number - 1))
        });
        let numbers = |exprs: &[Expr]| exprs.iter().flat_map(|expr| expr.column_numbers()).collect();
        let (renumbered, needed) = input.keep_needed(numbers(columns));
        columns.iter_mut().for_each(|column| *column = renumbered(column));
        if columns.is_empty() {
            // Then only the number of rows matters, but a row can't be empty.
            columns.push(Expr::constant(1, Type::Int32));
        }
        needed
    }

    /// The same for an operator below that, given the columns that the ones above it need. Also returns how to change their
    /// expressions, because the columns can have other numbers now.
    #[allow(clippy::type_complexity)]
    fn keep_needed(&mut self, mut needed: BTreeSet<usize>) -> (Box<dyn Fn(&Expr) -> Expr>, BTreeSet<usize>) {
        match self {
            Plan::Scan { .. } => (Box::new(Expr::clone), needed),
            Plan::Join { tree, .. } => {
                needed.extend(tree.exprs().iter().flat_map(|expr| expr.column_numbers()));
                (Box::new(Expr::clone), needed)
            }
            Plan::Limit { input, .. } => input.keep_needed(needed),
            Plan::Filter { input, predicate } => {
                needed.extend(predicate.column_numbers());
                let (renumbered, needed) = input.keep_needed(needed);
                *predicate = renumbered(predicate);
                (renumbered, needed)
            }
            Plan::Sort { input, keys, .. } => {
                needed.extend(keys.iter().flat_map(|key| key.expr.column_numbers()));
                let (renumbered, needed) = input.keep_needed(needed);
                keys.iter_mut().for_each(|key| key.expr = renumbered(&key.expr));
                (renumbered, needed)
            }
            Plan::Aggregate { input, keys, sets, aggregates } => {
                let first = columns_of_keys(keys, sets);
                let kept: Vec<usize> = (0..first + aggregates.len()).filter(|number| *number < first || needed.contains(number)).collect();
                *aggregates = kept[first..].iter().map(|number| aggregates[number - first].clone()).collect();
                let of_input = keys.iter().chain(aggregates.iter().flat_map(Aggregate::exprs)).flat_map(|expr| expr.column_numbers()).collect();
                let (renumbered, needed) = input.keep_needed(of_input);
                keys.iter_mut().for_each(|key| *key = renumbered(key));
                aggregates.iter_mut().for_each(|aggregate| *aggregate = aggregate.map(&*renumbered));
                let number = move |before: usize| kept.binary_search(&before).expect("it's needed");
                (Box::new(move |expr| expr.map_columns(&number)), needed)
            }
            Plan::Window { input, kept, .. } if needed.range(kept.len()..).next().is_none() => {
                // Without any function, nothing has to be sorted.
                let (kept, input) = (kept.clone(), (**input).clone());
                *self = input;
                let (renumbered, needed) = self.keep_needed(needed.iter().flat_map(|number| kept[*number].column_numbers()).collect());
                (Box::new(move |expr| renumbered(&expr.with_columns(&|number| kept[number].clone()))), needed)
            }
            Plan::Window { input, kept, keys, functions } => {
                let count = kept.len();
                let left: Vec<usize> = needed.into_iter().collect();
                let (of_input, of_functions) = left.split_at(left.partition_point(|number| *number < count));
                *kept = of_input.iter().map(|number| kept[*number].clone()).collect();
                *functions = of_functions.iter().map(|number| functions[number - count].clone()).collect();
                let exprs = kept.iter().chain(keys.iter().map(|key| &key.expr)).chain(functions.iter().flat_map(WindowFunction::exprs));
                let (renumbered, needed) = input.keep_needed(exprs.flat_map(|expr| expr.column_numbers()).collect());
                kept.iter_mut().for_each(|expr| *expr = renumbered(expr));
                keys.iter_mut().for_each(|key| key.expr = renumbered(&key.expr));
                functions.iter_mut().for_each(|function| *function = function.map(&*renumbered));
                let number = move |before: usize| left.binary_search(&before).expect("it's needed");
                (Box::new(move |expr| expr.map_columns(&number)), needed)
            }
            Plan::Project { .. } => unreachable!("it's at the end"),
        }
    }
}

/// Those that can have a group for which a condition is true. For the others, it's not true because a key is null that they don't have. One of
/// them always stays.
fn sets_that_pass(sets: Vec<KeySet>, keys: usize, condition: &Expr) -> Vec<KeySet> {
    let passes = |set: &&KeySet| !condition.needs(&|column| column < keys && !set.contains(&column), &|_| false);
    let passing: Vec<KeySet> = sets.iter().filter(passes).cloned().collect();
    if passing.is_empty() { sets.into_iter().take(1).collect() } else { passing }
}

impl Plan {
    /// The same with a limit, if all that matters is how many rows there are, up to this many.
    pub fn with_at_most(self, most: usize) -> Plan {
        let Plan::Project { input, columns } = self else { unreachable!("the front end picks columns at the end") };
        let input = match *input {
            Plan::Limit { input, offset, rows } => Plan::Limit { input, offset, rows: Some(rows.map_or(most, |rows| rows.min(most))) },
            // The order makes no difference.
            Plan::Sort { input, .. } => Plan::Limit { input, offset: 0, rows: Some(most) },
            input => Plan::Limit { input: Box::new(input), offset: 0, rows: Some(most) },
        };
        Plan::Project { input: Box::new(input), columns }
    }
}

/// All operators but the tables, starting with the one next to them.
pub(crate) fn operators(plan: &Plan) -> Vec<&Plan> {
    let mut all = match plan {
        Plan::Scan { .. } | Plan::Join { .. } => return vec![],
        Plan::Filter { input, .. } | Plan::Aggregate { input, .. } | Plan::Window { input, .. } | Plan::Sort { input, .. } | Plan::Limit { input, .. } | Plan::Project { input, .. } => operators(input),
    };
    all.push(plan);
    all
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::{Column, Statement};

    /// All tables have the numbers `k` and `x`.
    fn program(sql: &str) -> Program {
        let statement = Statement::new(sql).unwrap();
        let columns = ["k", "x"].map(|name| Column::new(name, Type::Int64, true)).to_vec();
        let schemas = vec![Schema { most_rows: 100, estimated_rows: 100, columns, unsupported: vec![] }; statement.tables().len()];
        statement.program(&schemas, &Known::default()).unwrap()
    }

    /// The operators of a query, from its tables on. `Query` is the result of another one.
    fn shape(program: &Program, number: usize) -> String {
        let plan = &program.queries[number].plan;
        let start = match plan.source() {
            Plan::Scan { origin: Origin::Query(_), .. } => "Query",
            Plan::Scan { .. } => "Scan",
            _ => "Join",
        };
        let name = |operator: &&Plan| format!("{operator:?}").split(' ').next().unwrap().to_string();
        [start.to_string()].into_iter().chain(operators(plan).iter().map(name)).collect::<Vec<_>>().join(" ")
    }

    #[test]
    fn queries_are_merged() {
        let root = |sql: &str| {
            let program = program(sql);
            shape(&program, program.root)
        };
        assert_eq!(root("SELECT max(n) FROM (SELECT count(*) AS n FROM a GROUP BY k) AS t"), "Scan Aggregate Aggregate Project");
        assert_eq!(root("SELECT n FROM (SELECT count(*) AS n FROM a GROUP BY k) AS t WHERE n > 5"), "Scan Aggregate Filter Project");
        assert_eq!(root("SELECT x FROM (SELECT x FROM a ORDER BY k LIMIT 10) AS t LIMIT 5"), "Scan Sort Limit Project");
        // Which rows the limit leaves is decided before the filter.
        assert_eq!(root("SELECT x FROM (SELECT x FROM a ORDER BY k LIMIT 10) AS t WHERE x > 5"), "Query Filter Project");
        assert_eq!(root("SELECT max(x) FROM (SELECT x FROM a LIMIT 10) AS t"), "Query Aggregate Project");
        // Both read the same result.
        assert_eq!(root("WITH t AS (SELECT k, count(*) AS n FROM a GROUP BY k) SELECT p.k FROM t AS p JOIN t AS q USING (k)"), "Join Project");
    }

    #[test]
    fn unused_columns_are_removed() {
        let program = program("SELECT n FROM (SELECT k, count(*) AS n, max(x) AS most FROM a GROUP BY k LIMIT 5) AS t WHERE n > 5");
        let query = program.queries.iter().find(|query| query.uses == 1).unwrap();
        assert_eq!(query.outputs, [1]);
        let Some(Plan::Aggregate { aggregates, .. }) = operators(&query.plan).into_iter().find(|operator| matches!(operator, Plan::Aggregate { .. })) else { panic!("{query:?}") };
        assert_eq!(aggregates.len(), 1);
    }

    #[test]
    fn conditions_go_below_groups() {
        let shape = |sql: &str, column: usize| {
            let mut program = program(sql);
            let condition = Expr::compare(crate::Comparison::Gt, Expr::column(column, Type::Int64), Expr::constant(5, Type::Int64));
            let root = &mut program.queries[program.root];
            root.plan = root.plan.with_conditions(&[condition]);
            self::shape(&program, program.root)
        };
        assert_eq!(shape("SELECT k, max(x) FROM a GROUP BY k", 0), "Scan Filter Aggregate Project");
        assert_eq!(shape("SELECT k, max(x) FROM a GROUP BY k", 1), "Scan Aggregate Filter Project");
        assert_eq!(shape("SELECT max(x) FROM a", 0), "Scan Aggregate Filter Project");
        // It isn't possible after a limit, so the query around it checks it.
        assert_eq!(shape("SELECT k FROM a LIMIT 5", 0), "Scan Limit Project");
        assert_eq!(shape("SELECT k, max(x) FROM a GROUP BY ROLLUP (k)", 0), "Scan Filter Aggregate Project");
        assert_eq!(shape("SELECT coalesce(k, 7), max(x) FROM a GROUP BY ROLLUP (k)", 0), "Scan Aggregate Filter Project");
    }

    #[test]
    fn sets_that_no_condition_allows() {
        let sets = |condition: &str| {
            let program = program(&format!("SELECT * FROM (SELECT k, x, count(*) AS n FROM a GROUP BY CUBE (k, x)) AS t WHERE {condition}"));
            let plan = &program.queries[program.root].plan;
            let Some(Plan::Aggregate { sets, .. }) = operators(plan).into_iter().find(|operator| matches!(operator, Plan::Aggregate { .. })) else { panic!("{plan:?}") };
            (shape(&program, program.root), sets.iter().map(|set| set.iter().map(|key| ["k", "x"][*key]).collect::<String>()).collect::<Vec<_>>().join(" "))
        };
        let before = |sets: &str| ("Scan Filter Aggregate Project".to_string(), sets.to_string());
        let after = |sets: &str| ("Scan Aggregate Filter Project".to_string(), sets.to_string());
        assert_eq!(sets("k > 5"), before("kx k"));
        assert_eq!(sets("k > 5 AND x < 5"), before("kx"));
        assert_eq!(sets("k IS NOT NULL"), before("kx k"));
        assert_eq!(sets("k IS NULL"), after("kx k x "));
        assert_eq!(sets("k > 5 OR x < 5"), after("kx k x"));
        assert_eq!(sets("k IS NULL AND x > 5"), ("Scan Filter Aggregate Filter Project".into(), "kx x".into()));
        assert_eq!(sets("n > 5"), after("kx k x "));
    }
}
