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

use crate::{Expr, ExprKind, Plan, Schema, SortKey};
use std::{
    collections::{BTreeSet, HashMap},
    sync::Arc,
};

/// What tells subqueries apart: the address of one in the parsed statement, which doesn't move.
pub type SubqueryId = usize;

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
    /// Where the rows of its tables come from.
    pub sources: Vec<Source>,
    /// The names of its columns, also of those that nobody needs.
    pub names: Vec<String>,
    /// Which of these its plan really makes.
    pub outputs: Vec<usize>,
    /// If others can read its result as well, now or in a later program.
    pub shared: Option<SubqueryId>,
}

#[derive(Clone, Debug, PartialEq)]
pub enum Source {
    /// By its number in the statement.
    Table(usize),
    /// The result of another query, by its number.
    Query(usize),
    /// One from an earlier program.
    Known(SubqueryId),
    /// Rows that are a part of the statement.
    Constants(Arc<Constants>),
}

/// The rows of `VALUES`. A query without a table has a single one without columns.
#[derive(Debug, PartialEq)]
pub struct Constants {
    pub rows: usize,
    /// For each of them, the values of all rows. They are constants or null.
    pub columns: Vec<Vec<Expr>>,
}

/// A query that has to run first.
#[derive(Debug, PartialEq)]
pub struct First {
    pub query: usize,
    pub subquery: SubqueryId,
    pub wanted: Wanted,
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
}

impl Query {
    pub fn new(plan: Plan, sources: Vec<Source>, names: Vec<String>) -> Self {
        Query { plan, sources, outputs: (0..names.len()).collect(), names, shared: None }
    }

    /// Whether everything is known that it needs, apart from the results of other queries.
    fn is_complete(&self) -> bool {
        self.plan.exprs().iter().all(|expr| expr.find(|part| part.kind == ExprKind::Unknown).is_empty())
    }
}

impl Program {
    /// `queries` can have some that aren't needed.
    pub fn new(mut queries: Vec<Query>, root: usize, first: Vec<First>) -> Self {
        let uses = |queries: &[Query]| {
            let mut uses = vec![0; queries.len()];
            queries.iter().flat_map(|query| &query.sources).for_each(|source| if let Source::Query(number) = source { uses[*number] += 1 });
            uses
        };
        let counts = uses(&queries);
        for number in 0..queries.len() {
            let [Source::Query(inner)] = queries[number].sources[..] else { continue };
            // What several ones read is only calculated once.
            if counts[inner] == 1
                && queries[inner].shared.is_none()
                && let Some(plan) = queries[number].plan.over(&queries[inner].plan)
            {
                queries[number].plan = plan;
                queries[number].sources = queries[inner].sources.clone();
            }
        }
        let mut program = Program { queries, root, first };
        program.remove_unused();
        program
    }

    /// Goes backwards from what's needed in the end.
    fn remove_unused(&mut self) {
        let mut used: Vec<Option<BTreeSet<usize>>> = vec![None; self.queries.len()];
        for number in self.first.iter().map(|first| first.query).chain([self.root]) {
            used[number] = Some((0..self.queries[number].names.len()).collect());
        }
        for number in (0..self.queries.len()).rev() {
            let query = &mut self.queries[number];
            let Some(outputs) = used[number].take() else {
                // It's never asked for.
                query.sources.clear();
                continue;
            };
            let columns = query.plan.keep_columns(&outputs);
            query.outputs = outputs.into_iter().collect();
            let mut first = 0;
            for (source, schema) in query.sources.iter().zip(query.plan.schemas()) {
                let range = first..first + schema.columns.len();
                first = range.end;
                if let Source::Query(number) = source {
                    used[*number].get_or_insert_default().extend(columns.range(range.clone()).map(|column| column - range.start));
                }
            }
        }
    }

    /// Whether a query can run, together with all others that it needs.
    pub fn can_run(&self, number: usize) -> bool {
        let query = &self.queries[number];
        let needed = |source: &Source| if let Source::Query(number) = source { self.can_run(*number) } else { true };
        query.is_complete() && query.sources.iter().all(needed)
    }
}

impl Plan {
    /// The tables that it reads.
    pub fn schemas(&self) -> &[Schema] {
        match self.source() {
            Plan::Scan { schema } => std::slice::from_ref(schema),
            Plan::Join { tables } => tables,
            _ => unreachable!("it starts with tables"),
        }
    }

    pub fn schemas_mut(&mut self) -> &mut [Schema] {
        match self.source_mut() {
            Plan::Scan { schema } => std::slice::from_mut(schema),
            Plan::Join { tables } => tables,
            _ => unreachable!("it starts with tables"),
        }
    }

    /// What's below an operator that isn't the start.
    fn into_input(self) -> Plan {
        match self {
            Plan::Scan { .. } | Plan::Join { .. } => unreachable!("nothing is below a table"),
            Plan::Filter { input, .. } | Plan::Aggregate { input, .. } | Plan::Sort { input, .. } | Plan::Limit { input, .. } | Plan::Project { input, .. } => *input,
        }
    }

    /// The same query, but instead of reading the result of another one, both of them together. `None` if that has to be stored in
    /// between.
    ///
    /// A plan has the form `[Filter] [Aggregate [Filter]]... [Sort] [Limit] Project` over its tables, and so does the result.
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
            let is_kept = above.iter().all(|operator| only_picks(operator) || matches!(operator, Plan::Filter { .. }));
            sort = (is_kept || limit.is_some()).then(|| keys.clone());
            below = below.into_input();
        }
        let mut plan = below;
        if let Some(Plan::Filter { predicate, .. }) = above.first() {
            plan = plan.with_condition(of_inner(predicate));
            above.remove(0);
        }
        if let Some(keys) = sort {
            plan = Plan::Sort { input: Box::new(plan), keys };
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
            is_inner &= !matches!(operator, Plan::Aggregate { .. } | Plan::Project { .. });
        }
        Some(plan)
    }

    /// The same operator over another input, and with other expressions.
    fn again(&self, input: Plan, change: &dyn Fn(&Expr) -> Expr) -> Plan {
        let input = Box::new(input);
        let all = |exprs: &[Expr]| exprs.iter().map(change).collect();
        match self {
            Plan::Scan { .. } | Plan::Join { .. } => unreachable!("they don't have an input"),
            Plan::Filter { predicate, .. } => Plan::Filter { input, predicate: change(predicate) },
            Plan::Aggregate { keys, aggregates, .. } => {
                Plan::Aggregate { input, keys: all(keys), aggregates: aggregates.iter().map(|aggregate| aggregate.map(change)).collect() }
            }
            Plan::Sort { keys, .. } => Plan::Sort { input, keys: keys.iter().map(|key| SortKey { expr: change(&key.expr), ..key.clone() }).collect() },
            Plan::Limit { offset, rows, .. } => Plan::Limit { input, offset: *offset, rows: *rows },
            Plan::Project { columns, .. } => Plan::Project { input, columns: all(columns) },
        }
    }

    /// Only the rows for which this is true as well. It's for the columns of the plan, which has no limit. What it says about the keys
    /// of groups is checked before grouping.
    fn with_condition(self, condition: Expr) -> Plan {
        match self {
            Plan::Limit { .. } => unreachable!("a limit comes first"),
            Plan::Sort { input, keys } => Plan::Sort { input: Box::new(input.with_condition(condition)), keys },
            Plan::Project { input, columns } => {
                let condition = condition.with_columns(&|number| columns[number].clone());
                Plan::Project { input: Box::new(input.with_condition(condition)), columns }
            }
            Plan::Filter { input, predicate } if matches!(*input, Plan::Aggregate { .. }) => input.with_condition(predicate.and(condition)),
            Plan::Filter { input, predicate } => input.filtered(Some(predicate.and(condition))),
            Plan::Aggregate { input, keys, aggregates } => {
                // Without keys, there's a group even if there are no rows.
                let is_about_keys = |part: &&Expr| !keys.is_empty() && !part.is_fallible() && part.column_numbers().iter().all(|number| *number < keys.len());
                let (before, after): (Vec<&Expr>, Vec<&Expr>) = condition.conjuncts().into_iter().partition(is_about_keys);
                let before = before.into_iter().map(|part| part.with_columns(&|number| keys[number].clone())).reduce(Expr::and);
                let after = after.into_iter().cloned().reduce(Expr::and);
                let input = match before {
                    Some(before) => input.with_condition(before),
                    None => *input,
                };
                Plan::Aggregate { input: Box::new(input), keys, aggregates }.filtered(after)
            }
            Plan::Scan { .. } | Plan::Join { .. } => self.filtered(Some(condition)),
        }
    }

    /// Removes the columns of the result that aren't among these, and all aggregates that aren't needed anymore. Returns which columns
    /// of the tables still are.
    fn keep_columns(&mut self, outputs: &BTreeSet<usize>) -> BTreeSet<usize> {
        let Plan::Project { input, columns } = self else { unreachable!("the front end picks columns at the end") };
        let mut number = 0;
        columns.retain(|_| {
            number += 1;
            outputs.contains(&(number - 1))
        });
        let numbers = |exprs: &[Expr]| exprs.iter().flat_map(|expr| expr.column_numbers()).collect();
        let (renumbered, needed) = input.keep_needed(numbers(columns));
        columns.iter_mut().for_each(|column| *column = renumbered(column));
        needed
    }

    /// The same for an operator below that, given the columns that the ones above it need. Also returns how to change their
    /// expressions, because the columns can have other numbers now.
    #[allow(clippy::type_complexity)]
    fn keep_needed(&mut self, mut needed: BTreeSet<usize>) -> (Box<dyn Fn(&Expr) -> Expr>, BTreeSet<usize>) {
        match self {
            Plan::Scan { .. } | Plan::Join { .. } => (Box::new(Expr::clone), needed),
            Plan::Limit { input, .. } => input.keep_needed(needed),
            Plan::Filter { input, predicate } => {
                needed.extend(predicate.column_numbers());
                let (renumbered, needed) = input.keep_needed(needed);
                *predicate = renumbered(predicate);
                (renumbered, needed)
            }
            Plan::Sort { input, keys } => {
                needed.extend(keys.iter().flat_map(|key| key.expr.column_numbers()));
                let (renumbered, needed) = input.keep_needed(needed);
                keys.iter_mut().for_each(|key| key.expr = renumbered(&key.expr));
                (renumbered, needed)
            }
            Plan::Aggregate { input, keys, aggregates } => {
                let first = keys.len();
                let kept: Vec<usize> = (0..first + aggregates.len()).filter(|number| *number < first || needed.contains(number)).collect();
                *aggregates = kept[first..].iter().map(|number| aggregates[number - first].clone()).collect();
                let of_input = keys.iter().chain(aggregates.iter().filter_map(|aggregate| aggregate.value())).flat_map(|expr| expr.column_numbers()).collect();
                let (renumbered, needed) = input.keep_needed(of_input);
                keys.iter_mut().for_each(|key| *key = renumbered(key));
                aggregates.iter_mut().for_each(|aggregate| *aggregate = aggregate.map(&*renumbered));
                let number = move |before: usize| kept.binary_search(&before).expect("it's needed");
                (Box::new(move |expr| expr.map_columns(&number)), needed)
            }
            Plan::Project { .. } => unreachable!("it's at the end"),
        }
    }
}

/// All operators but the tables, starting with the one next to them.
fn operators(plan: &Plan) -> Vec<&Plan> {
    let mut all = match plan {
        Plan::Scan { .. } | Plan::Join { .. } => return vec![],
        Plan::Filter { input, .. } | Plan::Aggregate { input, .. } | Plan::Sort { input, .. } | Plan::Limit { input, .. } | Plan::Project { input, .. } => operators(input),
    };
    all.push(plan);
    all
}
