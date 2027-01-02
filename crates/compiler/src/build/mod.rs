//! Makes pipelines from a plan.

mod across;
mod best;
mod early;
pub(crate) mod filter;
mod first;
mod groups;
mod joins;
mod keys;
mod links;
mod one_side;
mod made;
mod order;
mod output;
mod series;
mod sets;
mod sides;
mod states;
mod steps;
mod totals;
mod unnest;
mod windows;

use crate::{Aggregate, BestRow, Bounds, Column, ColumnType, Comparison, Condition, Error, Expr, ExprKind, Facts, FirstOfKeys, Input, JoinedColumn, JsonFunction, JsonRecord, KeyCondition, NullCondition, KeySet, Kind, Layout, Lookup, Loop, Origin, OverTable, Pipeline, PipelineColumn, Pipelines, Plan, Result, Scan, SortKey, Step, TextCondition, TextKeyCondition, TextFunction, Ties, Value, json_values::MOST_TOGETHER, Hashing, plan::are_in_table_order};
pub use early::EarlyStage;
pub use joins::{Fetching, LastStage, MarkingStage, RunningStage, SampledTable, StoredStage};
pub(crate) use links::{End, without_offset};
pub use states::{LARGEST_KNOWN, size_for};
pub use links::{CopiedLink, StoredEnd, StoredOrder};
pub use one_side::{SideColumn, SideScan, facts_of_sides};
pub use output::MOST_WORDS_TO_MOVE;
pub use series::Series;
pub use unnest::{JsonRows, JsonWay, UnnestColumn, UnnestScan};
use best::BestOf;
use groups::EarlyStates;
use sides::OfQuery;
use std::collections::{BTreeMap, BTreeSet};
use steps::Steps;
use windows::{BestRows, MOST_BEST_ROWS, WindowPlan};

/// In 64-bit numbers. That's as far from a pointer as instructions can load from.
const LARGEST_ROW: usize = 4095;

/// All of them have to fit into a stack frame.
pub const MOST_SORT_KEYS: usize = 1000;

impl Pipelines {
    /// Only the bits in `hashing` are used of each hash. Anything but all of them is for tests.
    pub fn new(plan: &Plan, hashing: Hashing) -> Result<Pipelines> {
        Pipelines::with_running(plan, hashing, None)
    }

    /// The same if the rows really come from a table, so that their columns can have codes, see [`ByCode`](crate::ByCode).
    pub fn of_table(plan: &Plan, hashing: Hashing) -> Result<Pipelines> {
        let Plan::Scan { facts, .. } = plan.source() else { unreachable!("the front end starts with a table") };
        let parts = Parts { can_have_codes: true, ..Parts::of(plan)? };
        let table = parts.table(facts);
        parts.build(table, hashing, None, None)
    }

    /// The same if each group that's made from the table also needs everything in those before it.
    pub(crate) fn with_running(plan: &Plan, hashing: Hashing, running: Option<RunningKey>) -> Result<Pipelines> {
        let Plan::Scan { facts, .. } = plan.source() else { unreachable!("the front end starts with a table") };
        let parts = Parts::of(plan)?;
        let table = parts.table(facts);
        parts.build(table, hashing, running, None)
    }
}

/// What a plan does with the rows of its table.
struct Parts<'a> {
    filter: Option<&'a Expr>,
    /// The first one is about the table, and each of the others about the groups of the one before.
    queries: Vec<Query>,
    ending: Ending<'a>,
    can_have_codes: bool,
    /// Whether its rows come in the order of a table.
    has_order: bool,
}

impl<'a> Parts<'a> {
    fn of(plan: &'a Plan) -> Result<Self> {
        let Plan::Project { input, columns: outputs } = plan else { unreachable!("the front end picks columns at the end") };
        let (offset, limit, input) = match &**input {
            Plan::Limit { input, offset, rows } => (*offset, *rows, &**input),
            input => (0, None, input),
        };
        let (sort, first_of_each, input) = match input {
            Plan::Sort { input, keys, first_of_each } => (&keys[..], *first_of_each, &**input),
            input => (&[][..], None, input),
        };
        let (sort, windows, input) = match below_filter(input) {
            (filter, Plan::Window { input, kept, keys, functions }) => (&keys[..], Some(WindowPlan { kept, functions, filter }), &**input),
            _ => (sort, None, input),
        };
        if sort.len() > MOST_SORT_KEYS {
            return Err(Error::Unsupported(format!("sorting by more than {MOST_SORT_KEYS} keys")));
        }
        let ending = Ending { sort, first_of_each, offset, limit, windows, outputs, text: None };
        // Below that, there are groupings, each with a filter for its groups, and the filter of the table.
        let (mut last_filter, mut input) = below_filter(input);
        let mut queries = vec![];
        while let Plan::Aggregate { input: rows, keys, sets, aggregates } = input {
            queries.push(Query { keys: keys.clone(), sets: sets.clone(), aggregates: aggregates.clone(), having: last_filter.cloned() });
            (last_filter, input) = below_filter(rows);
        }
        queries.reverse();
        // Joined rows have no order, and groups don't either.
        let has_order = queries.is_empty() && matches!(input, Plan::Scan { origin, .. } if *origin != Origin::Joined);
        Ok(Parts { filter: last_filter, queries, ending, can_have_codes: false, has_order })
    }

    /// If only the different values of the whole table matter, rows without one don't, unless the filter fails for them.
    fn present(&self, filter_can_fail: bool) -> Option<Expr> {
        self.queries.first().and_then(Query::only_value).filter(|_| !filter_can_fail).map(|value| value.clone().is_null().negated())
    }

    /// The table that all of it is about, with these rows.
    fn table<'t>(&self, facts: &'t Facts) -> Table<'t> {
        let can_fail = self.filter.is_some_and(|filter| filter.can_fail(&|number| facts.of(number)));
        let filter = self.filter.cloned().into_iter().chain(self.present(can_fail)).reduce(Expr::and);
        Table::new(facts, filter.as_ref())
    }

    /// Whether it adds up all rows without grouping any.
    fn is_total(&self) -> bool {
        matches!(&self.queries[..], [query] if query.keys.is_empty() && query.sets.is_empty() && !query.has_values_of_its_own())
    }

    fn build(self, mut table: Table, hashing: Hashing, running: Option<RunningKey>, early: Option<&EarlyStates>) -> Result<Pipelines> {
        let is_total = self.is_total();
        let Parts { queries, ending, can_have_codes, has_order, .. } = self;
        let limit = ending.limit;
        let is_place = |aggregate: &Aggregate| aggregate.value().is_some_and(|value| value.kind == ExprKind::Place);
        let finds_places = queries.iter().flat_map(|query| &query.aggregates).any(is_place) || ending.outputs.iter().any(|output| output.kind == ExprKind::Place);
        let mut kind = match &queries[..] {
            [] => Kind::Rows(Box::new(output::of_rows(&ending, &mut table))),
            [query] if is_total => Kind::Totals(Box::new(totals::build(query, &ending, &mut table))),
            _ => Kind::Groups(Box::new(groups::build(queries, &ending, &mut table, hashing, running, early, can_have_codes)?)),
        };
        if let (Kind::Rows(select), Some(plan)) = (&mut kind, &ending.windows)
            && has_order
            && let Some(windows) = select.output.order.as_mut().and_then(|order| order.windows.as_mut())
        {
            windows.are_in_table_order = are_in_table_order(plan.functions, ending.sort.len());
        }
        let output = kind.output();
        if output.width.max(output.order.as_ref().map_or(0, |order| order.words)) > LARGEST_ROW {
            return Err(Error::Unsupported(format!("results with rows of more than {LARGEST_ROW} numbers")));
        }
        let enough = match &kind {
            Kind::Rows(_) if table.filter.is_empty() && output.order.is_none() => limit.map(|limit| limit.saturating_add(ending.offset)),
            _ => None,
        };
        Ok(Pipelines { scan: Scan { enough, can_end_early: kind.can_end_early(), best_first: kind.best_first(), finds_places, ..table.scan() }, kind })
    }
}

fn below_filter(plan: &Plan) -> (Option<&Expr>, &Plan) {
    match plan {
        Plan::Filter { input, predicate } => (Some(predicate), input),
        plan => (None, plan),
    }
}

/// The key with the numbers of the groups, by its position, and whether those with a larger number come before a group. See
/// [`RunningGroups`](crate::RunningGroups).
#[derive(Clone, Copy)]
pub(crate) struct RunningKey {
    pub key: usize,
    pub descending: bool,
}

/// A part of a query that's about groups. Without keys, all rows are one group.
#[derive(Clone)]
struct Query {
    /// Of the table or the groups before, like the inputs of the aggregates.
    keys: Vec<Expr>,
    /// See [`Plan::Aggregate`].
    sets: Vec<KeySet>,
    aggregates: Vec<Aggregate>,
    /// Of the keys and aggregates, which are numbered in this order.
    having: Option<Expr>,
}

/// What happens to the rows or groups that pass all filters.
struct Ending<'a> {
    sort: &'a [SortKey],
    first_of_each: Option<FirstOfKeys>,
    offset: usize,
    limit: Option<usize>,
    /// If there are any, the rows are sorted for these, and the outputs are about their columns.
    windows: Option<WindowPlan<'a>>,
    outputs: &'a [Expr],
    /// One more output, whose text is ready before the rows are sorted. It's never null. Only for rows that are sorted.
    text: Option<&'a Expr>,
}

impl Ending<'_> {
    /// What it needs of the rows or groups.
    fn exprs(&self) -> Vec<&Expr> {
        let results = self.windows.as_ref().map_or_else(|| self.outputs.iter().collect(), WindowPlan::exprs);
        self.sort.iter().map(|key| &key.expr).chain(results).chain(self.text).collect()
    }

    /// What it needs of each row after sorting. The facts are about the rows before that.
    fn needed(&self, facts: &Facts) -> Vec<Expr> {
        self.windows.as_ref().map_or_else(|| self.outputs.to_vec(), |windows| windows.needed(facts))
    }

    /// If only a few of the first texts of each group are needed, threads only keep these. A row that comes first in the table is better than others that are the same.
    fn best_for_text(&self) -> Option<BestRows> {
        let FirstOfKeys { keys, rows } = self.first_of_each.filter(|first| self.text.is_some() && first.rows <= MOST_BEST_ROWS as usize)?;
        Some(BestRows { partition: keys, order: self.sort.len(), rows, ties: Ties::InOrder })
    }
}

/// The columns that are needed for expressions, by number.
fn columns<'a>(exprs: impl IntoIterator<Item = &'a Expr>, bounds: &dyn Fn(usize) -> Bounds) -> BTreeSet<usize> {
    exprs.into_iter().flat_map(|expr| expr.simplified(bounds).column_numbers()).collect()
}

/// The number that stands for a value, or both of them if it's text.
fn numbers(value: Expr) -> Vec<Expr> {
    if value.ty.is_text() { vec![value.clone(), value.rest()] } else { vec![value] }
}

impl Query {
    /// Whether a group can have no values at all.
    fn can_be_empty(&self, expr: &Expr, facts: &Facts) -> bool {
        self.keys.is_empty() || expr.bounds_in(facts).nullable
    }

    /// Whether a group can have no row that counts.
    fn can_have_no_best(&self, best: &BestRow, facts: &Facts) -> bool {
        self.keys.is_empty() || BestOf::new(best, facts).when.is_some()
    }

    /// Whether some values have to be sorted or grouped before, or if it needs groups for another reason.
    fn has_values_of_its_own(&self) -> bool {
        self.aggregates.iter().any(Aggregate::needs_groups)
    }

    /// The value that all aggregates are about, if it only counts once for each of them, and if there are no keys. Lists also have a null, so they need more than that.
    fn only_value(&self) -> Option<&Expr> {
        let value = self.aggregates.first()?.distinct_value()?;
        let is_about = |aggregate: &Aggregate| aggregate.distinct_value() == Some(value) && aggregate.value() == Some(value);
        let is_only = self.keys.is_empty() && self.sets.is_empty() && self.aggregates.iter().all(is_about);
        is_only.then_some(value)
    }
}

/// What all loops over the table have in common.
struct Table<'a> {
    /// What's known about all of its rows, before the filter.
    all: &'a Facts,
    /// All of these have to be true.
    filter: Vec<Expr>,
    conditions: Vec<Condition>,
    text_conditions: Vec<TextCondition>,
    about_texts: Vec<(usize, Expr)>,
    key_conditions: Vec<KeyCondition>,
    text_key_conditions: Vec<TextKeyCondition>,
    null_conditions: Vec<NullCondition>,
    /// What's known about each column in the rows that pass the filter.
    bounds: Vec<Bounds>,
    /// The ones that were needed so far.
    columns: Vec<PipelineColumn>,
    /// See [`Scan::filters`], [`Scan::any_order`], [`Scan::with_bound`] and [`Scan::lookups`].
    filters: Vec<Pipeline>,
    any_order: usize,
    with_bound: Vec<usize>,
    lookups: Vec<Lookup>,
    /// See [`Scan::joined`].
    joined: Vec<JoinedColumn>,
    /// If the query is about several tables, what its columns are in this one.
    of_query: Option<OfQuery<'a>>,
    /// Whether the loops that are made now only get the rows that are left after these.
    after_filters: bool,
}

impl Table<'_> {
    fn new<'a>(facts: &'a Facts, filter: Option<&Expr>) -> Table<'a> {
        let (mut table, [safe, others]) = Table::known(facts, filter);
        table.make_filters(safe, others);
        table
    }

    /// Without any pipelines, but with everything that the scan has to know. Also returns the filter in two parts, see
    /// [`filter::conjuncts`].
    fn known<'a>(facts: &'a Facts, filter: Option<&Expr>) -> (Table<'a>, [Vec<Expr>; 2]) {
        let before = |number: usize| facts.of(number);
        let [safe, others] = filter.map_or_else(Default::default, |filter| filter::conjuncts(filter, &before));
        let filter = [&safe[..], &others].concat();
        let (conditions, text_conditions) = (filter::conditions(&filter, &before), filter::text_conditions(&filter, &before));
        let (key_conditions, about_texts) = (filter::key_conditions(&filter, &before), filter::about_texts(&filter, facts));
        let (text_key_conditions, null_conditions) = (filter::text_key_conditions(&filter, &before), filter::null_conditions(&filter, &before));
        let bounds = filter::narrow(&filter, facts.all_bounds());
        let table = Table {
            all: facts,
            filter,
            conditions,
            text_conditions,
            about_texts,
            key_conditions,
            text_key_conditions,
            null_conditions,
            bounds,
            columns: vec![],
            filters: vec![],
            any_order: 0,
            with_bound: vec![],
            lookups: vec![],
            joined: vec![],
            of_query: None,
            after_filters: false,
        };
        (table, [safe, others])
    }

    /// Makes one pipeline for all conditions on numbers, one for each that needs text, and a last one for those that can
    /// fail. That one is protected by all others, which don't rely on each other, so that they can run in any order.
    fn make_filters(&mut self, safe: Vec<Expr>, others: Vec<Expr>) {
        self.filter_in_any_order(&safe);
        let known = filter::narrow(&safe, self.all.all_bounds());
        // Some columns are made before a filter runs, so whatever comes before it has to rule out rows on its own.
        if others.iter().any(Expr::has_made) {
            others.iter().for_each(|expr| self.make_filter(std::slice::from_ref(expr), &|number| known[number]));
        } else {
            self.make_filter(&others, &|number| known[number]);
        }
    }

    fn filter_in_any_order(&mut self, conditions: &[Expr]) {
        let is_text = |expr: &Expr| expr.inputs().iter().any(|input| matches!(input.kind, ExprKind::OfText { .. }) || input.is_made() || input.compares_texts());
        let (texts, numbers): (Vec<Expr>, Vec<Expr>) = conditions.iter().cloned().partition(is_text);
        let all = self.all;
        for predicates in [numbers].into_iter().chain(texts.into_iter().map(|expr| vec![expr])) {
            self.make_filter(&predicates, &|number| all.of(number));
        }
        self.any_order = self.filters.len();
    }

    /// Adds conditions that can fail, but don't have to wait for all others. The scan doesn't skip anything because of them.
    fn filter_more(&mut self, conditions: &[Expr]) {
        let all = self.all;
        let conditions: Vec<Expr> = conditions.iter().map(|condition| condition.simplified(&|number| all.of(number))).collect();
        self.filter_in_any_order(&conditions);
        self.bounds = filter::narrow(&conditions, std::mem::take(&mut self.bounds));
        self.filter.extend(conditions);
    }

    fn make_filter(&mut self, predicates: &[Expr], known: &dyn Fn(usize) -> Bounds) {
        if predicates.is_empty() {
            return;
        }
        let mut steps = Steps::default();
        for predicate in predicates {
            steps.keep(predicate, &mut |steps, input| self.input(steps, input, input.bounds(known)));
        }
        self.add_filter(steps, Input::Batch);
    }

    /// Adds a filter with these steps, which gets all rows of a batch, one or several at a time.
    fn add_filter(&mut self, mut steps: Steps, input: Input) {
        steps.push(Step::Buffer { hash: None });
        self.filters.push(Pipeline { columns: self.columns.clone(), loops: vec![steps.build(input)], ..Pipeline::default() });
    }

    /// The same for one that only does something once there's a bound. It comes after all others so far, or it's another one that can run in any order. Then it
    /// also gets rows that others rule out, for which it can do anything. That's safe, because nulls are 0 or an empty string.
    fn add_filter_with_bound(&mut self, steps: Steps, in_any_order: bool) {
        self.add_filter(steps, Input::Batch);
        let number = if in_any_order { self.any_order } else { self.filters.len() - 1 };
        self.filters[number..].rotate_right(1);
        self.any_order += in_any_order as usize;
        self.with_bound.push(number);
    }

    /// What has to be read, once all pipelines are there.
    fn scan(self) -> Scan {
        let Table { columns, conditions, text_conditions, about_texts, key_conditions, text_key_conditions, null_conditions, filters, any_order, with_bound, lookups, joined, .. } = self;
        // The pipelines can also have one that only keeps the best rows.
        let is_filtered = !self.filter.is_empty() || !lookups.is_empty();
        // Filters over several tables rely on the number of columns.
        let columns = if joined.is_empty() { share_json(columns, filters.iter().chain(lookups.iter().map(|lookup| &lookup.key.pipeline))) } else { columns };
        Scan { columns, conditions, text_conditions, about_texts, key_conditions, text_key_conditions, null_conditions, is_filtered, filters, any_order, with_bound, lookups, joined, enough: None, can_end_early: false, per_row: 1, best_first: None, only_if_few: false, finds_places: false }
    }

    /// Whether making a column can fail, which happens before any pipeline that needs it.
    fn can_fail(&self) -> bool {
        self.columns.iter().filter_map(|column| column.made.as_ref()).any(|made| made.can_fail())
    }

    /// Whether loops have to skip rows that don't pass the filter.
    fn is_filtered(&self) -> bool {
        !self.filter.is_empty() && !self.after_filters
    }

    /// Makes the loops for both versions of a pipeline.
    fn over_table(&mut self, layout: &Layout, mut loops: impl FnMut(&mut Self) -> Vec<Loop>) -> OverTable {
        let mut pipeline = |after_filters| {
            self.after_filters = after_filters;
            let loops = loops(self);
            Pipeline { columns: self.columns.clone(), layout: layout.clone(), loops, ..Pipeline::default() }
        };
        let (left, all) = (pipeline(true), pipeline(false));
        OverTable { all, left }
    }

    /// Adds the steps for an expression of the query, in rows that pass the filter.
    fn expression(&mut self, steps: &mut Steps, expr: &Expr) -> Value {
        let known = |number: usize| self.bounds[number];
        let own = self.of_query.as_ref().map_or_else(|| expr.simplified(&known), |query| query.own(expr).simplified(&known));
        let value = steps.expression(&own, &mut |steps, input| self.input(steps, input, input.bounds(&|number| self.bounds[number])));
        // Whatever comes after this is the same for all tables, so it has to work for the values of all of them.
        match self.of_query.as_ref().map(|query| expr.bounds_in(&query.facts)) {
            Some(bounds) if steps.bounds(value) != bounds => steps.add_bounded(bounds, |out| Step::Assume { out, value }),
            _ => value,
        }
    }

    /// The same for a column of the query, or a function of one.
    fn passing_input(&mut self, steps: &mut Steps, input: &Expr) -> Value {
        if self.of_query.is_some() { self.expression(steps, input) } else { self.input(steps, input, self.own_bounds(input)) }
    }

    fn input(&mut self, steps: &mut Steps, input: &Expr, bounds: Bounds) -> Value {
        let (column, rest) = match &input.kind {
            ExprKind::Place => return steps.add_bounded(bounds, |out| Step::Place { out, is_left: self.after_filters }),
            ExprKind::Rest(text) => (self.column(text), true),
            ExprKind::Compare { op, left, right } => (self.comparison(*op, left, right), false),
            _ => (self.column(input), false),
        };
        steps.add_bounded(bounds, |out| Step::Column { out, column, rest })
    }

    /// The position of a column, or of a function of one.
    fn column(&mut self, column: &Expr) -> usize {
        if column.is_made() {
            return self.made(column);
        }
        if let ExprKind::OfText { function, value } = &column.kind {
            // Another function is calculated first, and has a position of its own.
            let of = (!matches!(value.kind, ExprKind::Column(_))).then(|| self.column(value));
            let number = of.map_or_else(|| value.column_number(), |of| self.columns[of].number);
            let nullable = of.map_or_else(|| self.all.of(number).nullable, |of| self.columns[of].nullable);
            return self.find_or_add(PipelineColumn { number, function: Some(function.clone()), of, comparison: None, made: None, codes_of: None, ty: function.stored(), nullable });
        }
        let number = column.column_number();
        let column = &self.all.columns[number];
        self.find_or_add(PipelineColumn { number, function: None, of: None, comparison: None, made: None, codes_of: None, ty: column.ty.stored(), nullable: column.bounds.nullable })
    }

    /// The same for comparing two columns with text.
    fn comparison(&mut self, op: Comparison, left: &Expr, right: &Expr) -> usize {
        let sides = [left, right].map(|side| self.column(side));
        let nullable = sides.iter().any(|side| self.columns[*side].nullable);
        let number = self.columns[sides[0]].number;
        self.find_or_add(PipelineColumn { number, function: None, of: None, comparison: Some((op, sides)), made: None, codes_of: None, ty: ColumnType::Int32, nullable })
    }

    fn find_or_add(&mut self, column: PipelineColumn) -> usize {
        self.columns.iter().position(|other| *other == column).unwrap_or_else(|| {
            self.columns.push(column);
            self.columns.len() - 1
        })
    }

    /// Adds the steps that skip rows.
    fn filter(&mut self, steps: &mut Steps) {
        if self.after_filters {
            return;
        }
        let all = self.all;
        for predicate in self.filter.clone() {
            steps.keep(&predicate, &mut |steps, input| self.input(steps, input, input.bounds(&|number| all.of(number))));
        }
        steps.assume(&|number| self.bounds[number]);
    }

    /// Of the value that [`Self::expression`] calculates.
    fn bounds(&self, expr: &Expr) -> Bounds {
        self.of_query.as_ref().map_or_else(|| self.own_bounds(expr), |query| expr.bounds_in(&query.facts))
    }

    /// Of something about the columns of this table, in rows that pass the filter.
    fn own_bounds(&self, expr: &Expr) -> Bounds {
        let known = |number: usize| self.bounds[number];
        expr.simplified_with_bounds(&known).1
    }

    /// About the columns of the query.
    fn facts(&self) -> Facts {
        let column = |(column, bounds): (&Column, &Bounds)| Column { bounds: *bounds, ..*column };
        let own = || Facts { columns: self.all.columns.iter().zip(&self.bounds).map(column).collect(), ..*self.all };
        self.of_query.as_ref().map_or_else(own, |query| query.facts.clone())
    }

    /// Whether the query has a filter for any of its tables.
    fn has_filter(&self) -> bool {
        self.of_query.as_ref().map_or(!self.filter.is_empty(), |query| query.has_filter)
    }

    /// Whether one of them can fail.
    fn filter_can_fail(&self) -> bool {
        let own = || self.filter.iter().any(|expr| expr.can_fail(&|number| self.all.of(number)));
        self.of_query.as_ref().map_or_else(own, |query| query.filter_can_fail)
    }
}

/// The columns that each of some filters needs, also those that others are made from.
fn needed_by<'a>(filters: impl Iterator<Item = &'a Pipeline>, columns: &[PipelineColumn]) -> Vec<BTreeSet<usize>> {
    let needed = |filter: &Pipeline| {
        let (mut all, mut next) = (BTreeSet::new(), filter.reads().into_iter().collect::<Vec<_>>());
        while let Some(column) = next.pop() {
            if all.insert(column) {
                next.extend(columns[column].sources(columns).into_iter().chain(columns[column].of));
            }
        }
        all
    };
    filters.map(needed).collect()
}

/// Paths into the same JSON only take one kernel if they are needed at the same time: by the same filter, or by nothing before all filters
/// have run. Then a new column has the values at all of them, and each of the others only takes its own from there.
fn share_json<'a>(mut columns: Vec<PipelineColumn>, filters: impl Iterator<Item = &'a Pipeline>) -> Vec<PipelineColumn> {
    let needed = needed_by(filters, &columns);
    // By the stored column, the function of it that they are about, and the first filter that needs them.
    let mut groups: BTreeMap<_, Vec<(usize, JsonFunction)>> = BTreeMap::new();
    for (i, column) in columns.iter().enumerate() {
        // One that makes a list has a kernel of its own.
        if let Some(TextFunction::Json(function)) = &column.function && !function.is_alone() {
            let first = needed.iter().position(|needed| needed.contains(&i));
            groups.entry((column.number, column.of, first)).or_default().push((i, function.clone()));
        }
    }
    for group in groups.values().flat_map(|group| group.chunks(MOST_TOGETHER)).filter(|group| group.len() > 1) {
        let record = columns.len();
        let functions = group.iter().map(|(_, function)| function.clone()).collect();
        columns.push(PipelineColumn { function: Some(TextFunction::JsonRecord(JsonRecord { functions })), ..columns[group[0].0].clone() });
        for (entry, (i, _)) in group.iter().enumerate() {
            (columns[*i].function, columns[*i].of) = (Some(TextFunction::JsonEntry(entry)), Some(record));
        }
    }
    columns
}
